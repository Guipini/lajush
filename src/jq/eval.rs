//! Runs a filter: a term hands each of its values to the step behind it, in the order jq's backtracking gives them.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::functions::{self, Special};
use super::parse::{Format, Kind, Pattern, Patterns, Program, Term};
use super::single::One;
use super::stack::roomy;
use super::time;
use super::value::{List, Map, Op, Val, apply, compare, delete_paths, equal, fault, get, get_path, items, object, set, set_path};

/// Why a term stops early.
pub(super) enum Stop {
    /// An error, with the value it carries.
    Raise(Val),
    /// An error of the step behind, which the `try` that it passes has put aside.
    Passed,
    /// The function that asked for the values has enough of them.
    Enough,
    /// A term that was asked for its one value has none.
    Nothing,
    /// Its outputs are no longer taken.
    Closed,
    /// `halt` with its exit status, or `halt_error` with its value too.
    Halt(Box<(i32, Option<Val>)>),
}

impl From<Val> for Stop {
    /// @param value: what was raised.
    fn from(value: Val) -> Self {
        Stop::Raise(value)
    }
}

pub(super) type Flow<T = ()> = Result<T, Stop>;

/// What a filter reaches outside of its values.
pub(super) trait Host {
    /// The next value of the input or the message of a parse error, if anything is left.
    fn next(&mut self) -> Option<Result<Val, String>>;
    /// The file that is read, if one is, and the line it is at.
    fn place(&mut self) -> (Option<String>, usize);
    /// @param debug: whether `debug` was called, not `stderr`. @param value: what it was called on.
    fn note(&mut self, debug: bool, value: &Val);
    /// The environment as an object.
    fn environment(&mut self) -> Val;
    /// The local time zone.
    fn zone(&mut self) -> jiff::tz::TimeZone;
    /// The folders that modules are looked for in.
    fn folders(&mut self) -> Val;
    /// @param name: a module. @returns what it says of itself, or why it cannot be found.
    fn module(&mut self, name: &str) -> Result<Val, String>;
}

/// What a name stands for.
enum Slot<'p> {
    Value(Val),
    /// An argument, where it was written, and whether it gives at most one value there.
    Closure(&'p Term, Scope<'p>, bool),
    Label(usize),
}

/// One binding and those around it.
pub(super) struct Frame<'p> {
    slot: Slot<'p>,
    up: Scope<'p>,
}

type Scope<'p> = Option<Rc<Frame<'p>>>;

impl Drop for Frame<'_> {
    fn drop(&mut self) {
        /// @param frame: one that was let go. @param left: where to put what it held.
        fn part<'p>(frame: &mut Frame<'p>, left: &mut Vec<Rc<Frame<'p>>>) {
            left.extend(frame.up.take());
            if let Slot::Closure(_, scope, _) = &mut frame.slot {
                left.extend(scope.take());
            }
        }
        let mut left = Vec::new();
        part(self, &mut left);
        while let Some(frame) = left.pop() {
            if let Some(mut frame) = Rc::into_inner(frame) {
                part(&mut frame, &mut left);
            }
        }
    }
}

/// How a value was reached from the one before.
enum Step {
    Root,
    Key(Val),
    Path(Rc<List>),
}

/// Where in the input of `path` a value stands, and which value that is.
pub(super) struct Spot {
    up: At,
    step: Step,
    value: Val,
}

/// `None` where no path is asked for.
type At = Option<Rc<Spot>>;

impl Drop for Spot {
    fn drop(&mut self) {
        let mut up = self.up.take();
        while let Some(spot) = up {
            up = Rc::into_inner(spot).and_then(|mut spot| spot.up.take());
        }
    }
}

/// @param at: where the value before stands. @param step: how to go on. @param value: what is found there.
fn reached(at: At, step: Step, value: &Val) -> At {
    at.is_some().then(|| Rc::new(Spot { up: at, step, value: value.clone() }))
}

/// @param value: a value. @param at: where it should stand. @returns whether it does, or no path is asked for.
fn intact(value: &Val, at: &At) -> bool {
    at.as_ref().is_none_or(|spot| spot.value.identical(value))
}

/// @param at: a place. @returns the keys that lead there.
fn keys(at: &At) -> Vec<Val> {
    let mut keys = Vec::new();
    let mut at = at;
    while let Some(spot) = at {
        match &spot.step {
            Step::Root => break,
            Step::Key(key) => keys.push(key.clone()),
            Step::Path(path) => keys.extend(path.iter().rev().cloned()),
        }
        at = &spot.up;
    }
    keys.reverse();
    keys
}

/// Takes the values of a term, each with where it stands.
type Out<'x> = dyn FnMut(Val, At) -> Flow + 'x;

/// How far a change went in a value. jq makes a new one only when it sets or deletes something, and only the same one still leads to its path.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Reach {
    /// No path leads there.
    None,
    /// One does, to something below `null` to delete.
    Null,
    /// Something was set or deleted there or below.
    Set,
}

/// What stands at a place after a change, if anything; and how far that went.
type Changed = (Option<Val>, Reach);

type Change<'x> = dyn FnMut(Val) -> Flow<Changed> + 'x;

/// @param scope: the bindings. @param up: how far up to go. @returns the bindings there.
fn above<'a, 'p>(mut scope: &'a Scope<'p>, up: usize) -> &'a Scope<'p> {
    if up == usize::MAX {
        return &None;
    }
    for _ in 0..up {
        let Some(frame) = scope else { break };
        scope = &frame.up;
    }
    scope
}

/// @param scope: the bindings. @param slot: what the new one stands for.
fn bound<'p>(scope: Scope<'p>, slot: Slot<'p>) -> Scope<'p> {
    Some(Rc::new(Frame { slot, up: scope }))
}

/// @param result: what a lookup gave. @param optional: whether a `?` stands behind it.
fn looked(result: Result<Val, Val>, optional: bool) -> Flow<Val> {
    result.map_err(|error| if optional { Stop::Nothing } else { Stop::Raise(error) })
}

/// @param result: whether a term gave its one value. @returns no error if it merely had none.
fn quiet(result: Flow) -> Flow {
    match result {
        Err(Stop::Nothing) => Ok(()),
        result => result,
    }
}

/// @param from: start of a slice. @param to: its end. @returns the key jq looks it up by.
fn slice_key(from: Val, to: Val) -> Val {
    object([("start", from), ("end", to)])
}

/// @param key: object key. @param map: object to add to. @param value: what to add.
fn insert(map: &mut Map, key: &Val, value: Val) -> Flow {
    let Val::Str(key) = key else { return Err(Stop::Raise(Val::from(format!("Cannot use {} as object key", key.named())))) };
    map.insert(key.clone(), value);
    Ok(())
}

/// @param id: a label. @returns what `break` raises for it.
fn broken(id: usize) -> Val {
    object([("__jq", Val::from(id))])
}

/// A filter that is running.
pub(super) struct Machine<'p> {
    pub(super) program: &'p Program,
    pub(super) host: RefCell<&'p mut dyn Host>,
    pub(super) labels: Cell<usize>,
    pub(super) patterns: functions::Patterns,
}

impl<'p> Machine<'p> {
    /// @param program: a filter. @param host: what it reaches outside.
    pub(super) fn new(program: &'p Program, host: &'p mut dyn Host) -> Self {
        Machine { program, host: RefCell::new(host), labels: Cell::new(0), patterns: functions::Patterns::default() }
    }

    /// @param input: the value the filter runs on. @param out: takes each output.
    pub(super) fn run(&self, input: Val, out: &mut dyn FnMut(Val) -> Flow) -> Flow {
        self.labels.set(0);
        self.eval(&self.program.definitions[0].body, &None, input, None, &mut |value, _| out(value))
    }

    /// @param step: a step that may come back here. @returns its result, or an error if there is no room for it.
    #[inline(always)]
    fn room<T>(&self, step: impl FnOnce() -> Flow<T>) -> Flow<T> {
        roomy(step).unwrap_or_else(|| Err(Stop::Raise(Val::from("Too deeply nested"))))
    }

    fn label(&self) -> usize {
        self.labels.replace(self.labels.get() + 1)
    }

    /// @param term: a term. @param scope: the bindings there. @returns whether it gives at most one value here.
    #[inline(always)]
    fn single(&self, term: &Term, scope: &Scope<'p>) -> bool {
        match &term.one {
            One::Yes => true,
            One::No => false,
            One::If(parameters) => parameters.iter().all(|up| match above(scope, *up) {
                Some(frame) => !matches!(frame.slot, Slot::Closure(_, _, false)),
                None => false,
            }),
        }
    }

    /// @param term: a filter. @param scope: its bindings. @param input: its input. @param at: where that stands. @param out: takes the values.
    fn eval(&self, term: &'p Term, scope: &Scope<'p>, input: Val, at: At, out: &mut Out<'_>) -> Flow {
        if at.is_none() && self.single(term, scope) {
            return match self.one(term, scope, input) {
                Ok(value) => out(value, None),
                stop => quiet(stop.map(drop)),
            };
        }
        self.room(|| self.many(term, scope.clone(), input, at, out))
    }

    /// Like [`Machine::eval`], for any term; what stands last in it runs without using more stack.
    /// @param term: what to run. @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for. @param out: takes each value, with its path.
    fn many(&self, mut term: &'p Term, mut scope: Scope<'p>, mut input: Val, at: At, out: &mut Out<'_>) -> Flow {
        loop {
            match &term.kind {
                Kind::Input => return out(input, at),
                Kind::Const(value) => return out(value.clone(), at),
                Kind::Variable(up) => return out(self.variable(&scope, *up), at),
                Kind::Index(of, key, optional) => return self.index(of, key, *optional, &scope, input, at, out),
                Kind::Slice(..) => return self.slice(term, &scope, input, at, out),
                Kind::Each(of, optional) => {
                    return self.eval(of, &scope, input, at, &mut |value, at| self.each(value, at, *optional, out));
                }
                Kind::Array(inner) => {
                    let list = self.collect(inner, &scope, input, at.clone())?;
                    return out(Val::from(list), at);
                }
                Kind::Object(pairs) => {
                    return self.object(pairs, &scope, &input, Map::default(), &mut |map| out(Val::from(map), at.clone()));
                }
                Kind::Text(format, parts) => {
                    return self.texts(format, parts, &scope, &input, &mut Vec::new(), &mut |text| out(text, at.clone()));
                }
                Kind::Format(format) => return out(functions::format(format, input)?, at),
                Kind::Negate(of) => return self.eval(of, &scope, input, at, &mut |value, at| out(functions::negate(value)?, at)),
                Kind::Binary(op, left, right) => {
                    return self.eval(right, &scope, input.clone(), None, &mut |other, _| {
                        self.eval(left, &scope, input.clone(), None, &mut |one, _| out(apply(*op, one, other.clone())?, at.clone()))
                    });
                }
                Kind::And(left, right) => return self.logic(false, left, right, &scope, input, at, out),
                Kind::Or(left, right) => return self.logic(true, left, right, &scope, input, at, out),
                Kind::Otherwise(left, right) => {
                    let mut found = false;
                    self.eval(left, &scope, input.clone(), at.clone(), &mut |value, at| {
                        if !value.truthy() {
                            return Ok(());
                        }
                        found = true;
                        out(value, at)
                    })?;
                    if found {
                        return Ok(());
                    }
                    term = right;
                }
                Kind::Pipe(left, right) => {
                    if at.is_some() || !self.single(left, &scope) {
                        return self.pipe(left, right, &scope, input, at, out);
                    }
                    input = match self.one(left, &scope, input) {
                        Ok(value) => value,
                        stop => return quiet(stop.map(drop)),
                    };
                    term = right;
                }
                Kind::Comma(left, right) => {
                    self.eval(left, &scope, input.clone(), at.clone(), out)?;
                    term = right;
                }
                Kind::Assign(..) | Kind::Update(..) | Kind::UpdateWith(..) | Kind::UpdateOtherwise(..) => {
                    return self.update(term, &scope, input, at, out);
                }
                Kind::If(condition, then, otherwise) => {
                    if !self.single(condition, &scope) {
                        return self.eval(condition, &scope, input.clone(), None, &mut |value, _| match (value.truthy(), otherwise) {
                            (true, _) => self.eval(then, &scope, input.clone(), at.clone(), out),
                            (false, Some(otherwise)) => self.eval(otherwise, &scope, input.clone(), at.clone(), out),
                            (false, None) => out(input.clone(), at.clone()),
                        });
                    }
                    term = match (self.test(condition, &scope, &input), otherwise) {
                        (Ok(true), _) => then,
                        (Ok(false), Some(otherwise)) => otherwise,
                        (Ok(false), None) => return out(input, at),
                        (stop, _) => return quiet(stop.map(drop)),
                    };
                }
                Kind::Try(body, handler) => match self.attempt(body, &scope, input, at.clone(), out)? {
                    Some(error) => {
                        let Some(handler) = handler else { return Ok(()) };
                        term = handler;
                        input = error;
                    }
                    None => return Ok(()),
                },
                Kind::Reduce(source, patterns, start, body) => {
                    // jq hands its input over to the first start value; the source sees null for any later one.
                    let mut of = input.clone();
                    return self.eval(start, &scope, input, at, &mut |state, at| {
                        let state = self.fold(source, patterns, body, &scope, std::mem::take(&mut of), at.clone(), state)?;
                        out(state, at)
                    });
                }
                Kind::Foreach(..) => return self.foreach(term, &scope, input, at, out),
                Kind::Bind(source, patterns, body) => {
                    let single = self.single(source, &scope);
                    let [Pattern::Variable(_)] = &patterns.list[..] else {
                        return self.eval(source, &scope, input.clone(), None, &mut |value, _| {
                            self.bind(patterns, &scope, value, at.clone(), &mut |scope, at| self.eval(body, scope, input.clone(), at, out))
                        });
                    };
                    if !single {
                        return self.eval(source, &scope, input.clone(), None, &mut |value, _| {
                            self.eval(body, &bound(scope.clone(), Slot::Value(value)), input.clone(), at.clone(), out)
                        });
                    }
                    let value = match self.one(source, &scope, input.clone()) {
                        Ok(value) => value,
                        stop => return quiet(stop.map(drop)),
                    };
                    scope = bound(scope, Slot::Value(value));
                    term = body;
                }
                Kind::Label(body) => {
                    let id = self.label();
                    return match self.eval(body, &bound(scope, Slot::Label(id)), input, at, out) {
                        Err(Stop::Raise(error)) if equal(&error, &broken(id)) => Ok(()),
                        ended => ended,
                    };
                }
                Kind::Break(up) => return Err(Stop::Raise(self.break_from(&scope, *up))),
                Kind::Parameter(up) => {
                    let Some(frame) = above(&scope, *up) else { return Ok(()) };
                    let Slot::Closure(argument, around, _) = &frame.slot else { return Ok(()) };
                    term = argument;
                    scope = around.clone();
                }
                Kind::Call(id, up, arguments) => {
                    let definition = &self.program.definitions[*id];
                    let count = definition.parameters.iter().filter(|variable| **variable).count();
                    let inside = self.frame(above(&scope, *up).clone(), &scope, arguments);
                    if count > 0
                        && !arguments
                            .iter()
                            .zip(&definition.parameters)
                            .all(|(argument, variable)| !variable || self.single(argument, &scope))
                    {
                        return self.values(&definition.parameters, arguments, &scope, &input, inside, &mut |inside| {
                            self.eval(&definition.body, &inside, input.clone(), at.clone(), out)
                        });
                    }
                    scope = match self.value_frame(&definition.parameters, arguments, &scope, &input, inside) {
                        Ok(inside) => inside,
                        stop => return quiet(stop.map(drop)),
                    };
                    term = &definition.body;
                }
                Kind::Function(function, arguments) => {
                    return self.arguments(arguments, &scope, &input, &mut Vec::new(), &mut |values| {
                        out(function.call(input.clone(), values)?, at.clone())
                    });
                }
                Kind::Special(special, arguments) => return self.special(*special, arguments, &scope, input, at, out),
            }
            if at.is_none() && self.single(term, &scope) {
                return match self.one(term, &scope, input) {
                    Ok(value) => out(value, None),
                    stop => quiet(stop.map(drop)),
                };
            }
        }
    }

    /// @param term: a term that gives at most one value. @param scope: the bindings there. @param input: what `.` is. @returns that value, or [`Stop::Nothing`].
    fn one(&self, term: &'p Term, scope: &Scope<'p>, input: Val) -> Flow<Val> {
        match &term.kind {
            Kind::Input => Ok(input),
            Kind::Const(value) => Ok(value.clone()),
            Kind::Variable(up) => Ok(self.variable(scope, *up)),
            Kind::Index(of, key, optional) => {
                if let Some(found) = self.reach(term, scope, &input) {
                    return Ok(found.clone());
                }
                let key = self.one(key, scope, input.clone())?;
                let of = self.one(of, scope, input)?;
                looked(get(&of, &key), *optional)
            }
            Kind::Binary(op, left, right) => {
                if let (Some(one), Some(other)) = (self.reach(left, scope, &input), self.reach(right, scope, &input)) {
                    return self.operate(*op, one, other);
                }
                let other = self.one_of(right, scope, &input)?;
                Ok(apply(*op, self.room(|| self.one(left, scope, input))?, other)?)
            }
            Kind::Function(function, arguments) => match &arguments[..] {
                [] => Ok(function.call(input, &mut [])?),
                [argument] => {
                    let argument = self.one_of(argument, scope, &input)?;
                    Ok(function.call(input, &mut [argument])?)
                }
                _ => self.steps(term, scope, input),
            },
            _ => self.room(|| self.steps(term, scope, input)),
        }
    }

    /// Like [`Machine::one`], for an input that is needed further.
    /// @param term: a term that gives at most one value. @param scope: the bindings there. @param input: what `.` is.
    #[inline(always)]
    fn one_of(&self, term: &'p Term, scope: &Scope<'p>, input: &Val) -> Flow<Val> {
        match &term.kind {
            Kind::Const(value) => Ok(value.clone()),
            _ => self.one(term, scope, input.clone()),
        }
    }

    /// Like [`Machine::one`], for what is made of further terms; what stands last runs without using more stack.
    /// @param term: what to run. @param scope: the bindings there. @param input: what `.` is.
    fn steps(&self, mut term: &'p Term, scope: &Scope<'p>, mut input: Val) -> Flow<Val> {
        let mut scope = scope.clone();
        loop {
            match &term.kind {
                Kind::Pipe(left, right) => {
                    input = self.one(left, &scope, input)?;
                    term = right;
                }
                Kind::Array(inner) => return Ok(Val::from(self.collect(inner, &scope, input, None)?)),
                Kind::Object(pairs) => {
                    let mut map = Map::default();
                    for (key, value) in pairs {
                        let key = self.one_of(key, &scope, &input)?;
                        let value = match value {
                            Some(value) => self.one_of(value, &scope, &input)?,
                            None => get(&input, &key)?,
                        };
                        insert(&mut map, &key, value)?;
                    }
                    return Ok(Val::from(map));
                }
                Kind::Format(format) => return Ok(functions::format(format, input)?),
                Kind::Negate(of) => return Ok(functions::negate(self.one(of, &scope, input)?)?),
                Kind::And(..) | Kind::Or(..) => return Ok(Val::Bool(self.test(term, &scope, &input)?)),
                Kind::Otherwise(left, right) => {
                    match self.one(left, &scope, input.clone()) {
                        Ok(value) if value.truthy() => return Ok(value),
                        Ok(_) | Err(Stop::Nothing) => {}
                        stop => return stop,
                    }
                    term = right;
                }
                Kind::If(condition, then, otherwise) => {
                    term = match (self.test(condition, &scope, &input)?, otherwise) {
                        (true, _) => then,
                        (false, Some(otherwise)) => otherwise,
                        (false, None) => return Ok(input),
                    };
                }
                Kind::Try(body, handler) => {
                    let error = match self.one(body, &scope, input) {
                        Err(Stop::Raise(error)) => error,
                        ended => return ended,
                    };
                    let Some(handler) = handler else { return Err(Stop::Nothing) };
                    term = handler;
                    input = error;
                }
                Kind::Reduce(source, patterns, start, body) => {
                    let start = self.one_of(start, &scope, &input)?;
                    return self.fold(source, patterns, body, &scope, input, None, start);
                }
                Kind::Bind(source, patterns, body) if matches!(patterns.list[..], [Pattern::Variable(_)]) => {
                    let value = self.one_of(source, &scope, &input)?;
                    scope = bound(scope, Slot::Value(value));
                    term = body;
                }
                Kind::Label(body) => {
                    let id = self.label();
                    return match self.one(body, &bound(scope, Slot::Label(id)), input) {
                        Err(Stop::Raise(error)) if equal(&error, &broken(id)) => Err(Stop::Nothing),
                        ended => ended,
                    };
                }
                Kind::Parameter(up) => {
                    let Some(frame) = above(&scope, *up) else { return Err(Stop::Nothing) };
                    let Slot::Closure(argument, around, _) = &frame.slot else { return Err(Stop::Nothing) };
                    term = argument;
                    scope = around.clone();
                }
                Kind::Call(id, up, arguments) => {
                    let definition = &self.program.definitions[*id];
                    let inside = self.frame(above(&scope, *up).clone(), &scope, arguments);
                    scope = self.value_frame(&definition.parameters, arguments, &scope, &input, inside)?;
                    term = &definition.body;
                }
                Kind::Input | Kind::Const(_) | Kind::Variable(_) | Kind::Index(..) | Kind::Binary(..) => {
                    return self.one(term, &scope, input);
                }
                Kind::Break(up) => return Err(Stop::Raise(self.break_from(&scope, *up))),
                _ => {
                    let mut found = None;
                    self.many(term, scope, input, None, &mut |value, _| {
                        found = Some(value);
                        Ok(())
                    })?;
                    return found.ok_or(Stop::Nothing);
                }
            }
        }
    }

    /// @param term: a lookup by plain keys, or a value at hand. @param scope: the bindings there. @param input: what `.` is. @returns what it gives, without copying it.
    #[inline]
    fn reach<'v>(&self, term: &'v Term, scope: &'v Scope<'p>, input: &'v Val) -> Option<&'v Val> {
        match &term.kind {
            Kind::Input => Some(input),
            Kind::Const(value) => Some(value),
            Kind::Variable(up) => match above(scope, *up) {
                Some(frame) => match &frame.slot {
                    Slot::Value(value) => Some(value),
                    _ => None,
                },
                None => None,
            },
            Kind::Index(of, key, _) => {
                let Kind::Const(key) = &key.kind else { return None };
                match (self.reach(of, scope, input)?, key) {
                    (Val::Obj(map), Val::Str(key)) => Some(map.get(key).unwrap_or(&Val::Null)),
                    (Val::Null, Val::Str(_) | Val::Num(_)) => Some(&Val::Null),
                    (Val::Arr(items), Val::Num(index)) if *index >= 0.0 => Some(items.get(*index as usize).unwrap_or(&Val::Null)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// @param op: operator. @param one: left value. @param other: right value.
    fn operate(&self, op: Op, one: &Val, other: &Val) -> Flow<Val> {
        Ok(match op {
            Op::Equal => Val::Bool(equal(one, other)),
            Op::Unequal => Val::Bool(!equal(one, other)),
            Op::Less => Val::Bool(compare(one, other).is_lt()),
            Op::LessEqual => Val::Bool(compare(one, other).is_le()),
            Op::Greater => Val::Bool(compare(one, other).is_gt()),
            Op::GreaterEqual => Val::Bool(compare(one, other).is_ge()),
            _ => apply(op, one.clone(), other.clone())?,
        })
    }

    /// @param condition: a term that gives at most one value. @param scope: the bindings there. @param input: what `.` is. @returns whether that is neither `false` nor `null`.
    fn test(&self, condition: &'p Term, scope: &Scope<'p>, input: &Val) -> Flow<bool> {
        match &condition.kind {
            Kind::And(left, right) => Ok(self.test(left, scope, input)? && self.test(right, scope, input)?),
            Kind::Or(left, right) => Ok(self.test(left, scope, input)? || self.test(right, scope, input)?),
            _ => match self.reach(condition, scope, input) {
                Some(value) => Ok(value.truthy()),
                None => Ok(self.one(condition, scope, input.clone())?.truthy()),
            },
        }
    }

    /// @param scope: the bindings here. @param up: how many bindings further out the variable stands.
    fn variable(&self, scope: &Scope<'p>, up: usize) -> Val {
        match above(scope, up) {
            Some(frame) => match &frame.slot {
                Slot::Value(value) => value.clone(),
                _ => Val::Null,
            },
            None => Val::Null,
        }
    }

    /// @param scope: the bindings here. @param up: how many bindings further out the label stands.
    fn break_from(&self, scope: &Scope<'p>, up: usize) -> Val {
        match above(scope, up) {
            Some(frame) => match &frame.slot {
                Slot::Label(id) => broken(*id),
                _ => Val::Null,
            },
            None => Val::Null,
        }
    }

    /// @param inner: a filter. @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for. @returns all of its values.
    fn collect(&self, inner: &'p Term, scope: &Scope<'p>, input: Val, at: At) -> Flow<Vec<Val>> {
        let mut list = Vec::new();
        self.eval(inner, scope, input, at, &mut |value, _| {
            list.push(value);
            Ok(())
        })?;
        Ok(list)
    }

    /// Runs `of[key]`. @param of: what to look in. @param key: gives the keys. @param optional: whether a `?` stands behind it.
    /// @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for. @param out: takes each value, with its path.
    #[expect(clippy::too_many_arguments, reason = "the parts of one term and where it runs")]
    fn index(&self, of: &'p Term, key: &'p Term, optional: bool, scope: &Scope<'p>, input: Val, at: At, out: &mut Out<'_>) -> Flow {
        // @param key: what to look up. @param value: where to look. @param at: where that stands.
        let mut look = |key: &Val, value: Val, at: At| {
            if !intact(&value, &at) {
                return Err(Stop::Raise(Val::from(format!(
                    "Invalid path expression near attempt to access element {} of {}",
                    key.brief(14),
                    value.brief(29)
                ))));
            }
            match looked(get(&value, key), optional) {
                Ok(found) => {
                    let at = reached(at, Step::Key(key.clone()), &found);
                    out(found, at)
                }
                stop => quiet(stop.map(drop)),
            }
        };
        if let Kind::Const(key) = &key.kind {
            return self.eval(of, scope, input, at, &mut |value, at| look(key, value, at));
        }
        self.eval(key, scope, input.clone(), None, &mut |key, _| {
            self.eval(of, scope, input.clone(), at.clone(), &mut |value, at| look(&key, value, at))
        })
    }

    /// Runs `of[from:to]`. @param term: that term. @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for. @param out: takes each value, with its path.
    fn slice(&self, term: &'p Term, scope: &Scope<'p>, input: Val, at: At, out: &mut Out<'_>) -> Flow {
        let Kind::Slice(of, from, to, optional) = &term.kind else { return Ok(()) };
        // @param bound: start or end, `null` where none is given. @param then: takes each value of it.
        let bounds = |bound: &'p Option<Box<Term>>, then: &mut dyn FnMut(Val) -> Flow| match bound {
            Some(bound) => self.eval(bound, scope, input.clone(), None, &mut |value, _| then(value)),
            None => then(Val::Null),
        };
        bounds(from, &mut |start| {
            bounds(to, &mut |end| {
                let key = slice_key(start.clone(), end);
                self.eval(of, scope, input.clone(), at.clone(), &mut |value, at| {
                    if !intact(&value, &at) {
                        return Err(Stop::Raise(Val::from(format!(
                            "Invalid path expression near attempt to access element {} of {}",
                            key.brief(14),
                            value.brief(29)
                        ))));
                    }
                    match looked(get(&value, &key), *optional) {
                        Ok(found) => {
                            let at = reached(at, Step::Key(key.clone()), &found);
                            out(found, at)
                        }
                        stop => quiet(stop.map(drop)),
                    }
                })
            })
        })
    }

    /// @param value: what to go through. @param at: its path, if asked for. @param optional: whether what has no items is passed over. @param out: takes each value, with its path.
    fn each(&self, value: Val, at: At, optional: bool, out: &mut Out<'_>) -> Flow {
        if !intact(&value, &at) {
            return Err(Stop::Raise(Val::from(format!("Invalid path expression near attempt to iterate through {}", value.brief(29)))));
        }
        match value {
            Val::Arr(list) if at.is_none() => {
                for item in items(list) {
                    out(item, None)?;
                }
            }
            Val::Arr(list) => {
                for (index, item) in list.iter().enumerate() {
                    out(item.clone(), reached(at.clone(), Step::Key(Val::from(index)), item))?;
                }
            }
            Val::Obj(map) => {
                for (key, item) in map.iter() {
                    out(item.clone(), reached(at.clone(), Step::Key(Val::Str(key.clone())), item))?;
                }
            }
            _ if optional => {}
            value => return Err(Stop::Raise(Val::from(format!("Cannot iterate over {}", value.named())))),
        }
        Ok(())
    }

    /// Runs `left | right`. @param left: what comes first. @param right: what takes its values.
    /// @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for. @param out: takes each value, with its path.
    fn pipe(&self, left: &'p Term, right: &'p Term, scope: &Scope<'p>, input: Val, at: At, out: &mut Out<'_>) -> Flow {
        if at.is_none()
            && let Kind::Each(of, optional) = &left.kind
            && self.single(of, scope)
        {
            let value = match self.one(of, scope, input) {
                Ok(value) => value,
                stop => return quiet(stop.map(drop)),
            };
            return self.each(value, None, *optional, &mut |value, _| self.eval(right, scope, value, None, out));
        }
        self.eval(left, scope, input, at, &mut |value, at| self.eval(right, scope, value, at, out))
    }

    /// @param pairs: those still to come. @param scope: the bindings there. @param input: what `.` is. @param map: the pairs so far. @param then: takes each finished object.
    fn object(
        &self,
        pairs: &'p [(Term, Option<Term>)],
        scope: &Scope<'p>,
        input: &Val,
        map: Map,
        then: &mut dyn FnMut(Map) -> Flow,
    ) -> Flow {
        let Some(((key, value), rest)) = pairs.split_first() else { return then(map) };
        self.eval(key, scope, input.clone(), None, &mut |key, _| {
            // @param value: what the key gets.
            let mut add = |value: Val| {
                let mut map = map.clone();
                insert(&mut map, &key, value)?;
                self.object(rest, scope, input, map, then)
            };
            match value {
                Some(value) => self.eval(value, scope, input.clone(), None, &mut |value, _| add(value)),
                None => add(get(input, &key)?),
            }
        })
    }

    /// @param format: how values are written. @param parts: text and terms by turns. @param scope: the bindings there. @param input: what `.` is.
    /// @param behind: the parts after those, last first. @param then: takes each finished text.
    fn texts(
        &self,
        format: &Format,
        parts: &'p [Term],
        scope: &Scope<'p>,
        input: &Val,
        behind: &mut Vec<Val>,
        then: &mut dyn FnMut(Val) -> Flow,
    ) -> Flow {
        let Some((last, rest)) = parts.split_last() else {
            let mut text = String::with_capacity(behind.iter().filter_map(Val::text).map(str::len).sum());
            for part in behind.iter().rev() {
                text.push_str(part.text().unwrap_or_default());
            }
            return then(Val::from(text));
        };
        let plain = parts.len() % 2 == 1;
        self.eval(last, scope, input.clone(), None, &mut |value, _| {
            behind.push(if plain { value } else { functions::format(format, value)? });
            let ended = self.texts(format, rest, scope, input, behind, then);
            behind.pop();
            ended
        })
    }

    /// Runs `and` and `or`. @param decides: the value of the left side that settles the result. @param left: that side. @param right: the other.
    /// @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for. @param out: takes each value, with its path.
    #[expect(clippy::too_many_arguments, reason = "the parts of one term and where it runs")]
    fn logic(&self, decides: bool, left: &'p Term, right: &'p Term, scope: &Scope<'p>, input: Val, at: At, out: &mut Out<'_>) -> Flow {
        self.eval(left, scope, input.clone(), at, &mut |value, at| {
            if value.truthy() == decides {
                return out(Val::Bool(decides), at);
            }
            self.eval(right, scope, input.clone(), at, &mut |value, at| out(Val::Bool(value.truthy()), at))
        })
    }

    /// @param body: what `try` runs. @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for. @param out: takes each value, with its path.
    /// @returns the error it ended with, if any; errors of the step behind pass.
    fn attempt(&self, body: &'p Term, scope: &Scope<'p>, input: Val, at: At, out: &mut Out<'_>) -> Flow<Option<Val>> {
        let mut passed = None;
        let ended = self.eval(body, scope, input, at, &mut |value, at| match out(value, at) {
            Err(stop @ (Stop::Raise(_) | Stop::Passed)) => {
                passed = Some(stop);
                Err(Stop::Passed)
            }
            ended => ended,
        });
        match ended {
            Ok(()) => Ok(None),
            Err(Stop::Raise(error)) => Ok(Some(error)),
            Err(Stop::Passed) => Err(passed.unwrap_or(Stop::Passed)),
            Err(stop) => Err(stop),
        }
    }

    /// @param around: the bindings where the function was made. @param scope: those where it is called. @param arguments: what it is called with.
    /// @returns the first with the arguments; one that only passes on another is that one.
    fn frame(&self, around: Scope<'p>, scope: &Scope<'p>, arguments: &'p [Term]) -> Scope<'p> {
        let mut inside = around;
        for argument in arguments {
            let slot = match &argument.kind {
                Kind::Parameter(up) => match above(scope, *up) {
                    Some(frame) => match &frame.slot {
                        Slot::Closure(term, around, single) => Slot::Closure(term, around.clone(), *single),
                        _ => Slot::Closure(argument, scope.clone(), false),
                    },
                    None => Slot::Closure(argument, scope.clone(), false),
                },
                _ => Slot::Closure(argument, scope.clone(), self.single(argument, scope)),
            };
            inside = bound(inside, slot);
        }
        inside
    }

    /// @param variables: which parameters are `$name`. @param arguments: what the function is called with. @param scope: the bindings there. @param input: what `.` is.
    /// @param inside: the bindings with the arguments. @returns them with the values of those too.
    fn value_frame(
        &self,
        variables: &[bool],
        arguments: &'p [Term],
        scope: &Scope<'p>,
        input: &Val,
        mut inside: Scope<'p>,
    ) -> Flow<Scope<'p>> {
        for (argument, variable) in arguments.iter().zip(variables) {
            if *variable {
                inside = bound(inside, Slot::Value(self.one_of(argument, scope, input)?));
            }
        }
        Ok(inside)
    }

    /// Like [`Machine::value_frame`], for any number of values; the first varies slowest. @param variables: which parameters are `$name`.
    /// @param arguments: what it is called with. @param scope: the bindings there. @param input: what `.` is. @param inside: the bindings with those. @param then: takes them with the values.
    fn values(
        &self,
        variables: &[bool],
        arguments: &'p [Term],
        scope: &Scope<'p>,
        input: &Val,
        inside: Scope<'p>,
        then: &mut dyn FnMut(Scope<'p>) -> Flow,
    ) -> Flow {
        let (Some((variable, variables)), Some((argument, arguments))) = (variables.split_first(), arguments.split_first()) else {
            return then(inside);
        };
        if !variable {
            return self.values(variables, arguments, scope, input, inside, then);
        }
        self.eval(argument, scope, input.clone(), None, &mut |value, _| {
            self.values(variables, arguments, scope, input, bound(inside.clone(), Slot::Value(value)), then)
        })
    }

    /// @param arguments: terms still to run, of which the last varies slowest. @param scope: the bindings there. @param input: what `.` is.
    /// @param behind: values of those after them, last first. @param then: takes the values of all.
    fn arguments(
        &self,
        arguments: &'p [Term],
        scope: &Scope<'p>,
        input: &Val,
        behind: &mut Vec<Val>,
        then: &mut dyn FnMut(&mut [Val]) -> Flow,
    ) -> Flow {
        let Some((last, rest)) = arguments.split_last() else {
            let mut values: Vec<Val> = behind.iter().rev().cloned().collect();
            return then(&mut values);
        };
        self.eval(last, scope, input.clone(), None, &mut |value, _| {
            behind.push(value);
            let ended = self.arguments(rest, scope, input, behind, then);
            behind.pop();
            ended
        })
    }

    /// @param source: what `reduce` goes through. @param patterns: what stands behind `as`. @param body: what makes the next state. @param scope: the bindings there.
    /// @param input: what `.` is. @param at: its path, if asked for. @param state: what it starts from. @returns what is left at the end.
    #[expect(clippy::too_many_arguments, reason = "the parts of one term and where it runs")]
    fn fold(
        &self,
        source: &'p Term,
        patterns: &'p Patterns,
        body: &'p Term,
        scope: &Scope<'p>,
        input: Val,
        at: At,
        state: Val,
    ) -> Flow<Val> {
        let mut state = state;
        // @param scope: the bindings for the body. @param at: where the source left off.
        let mut update = |scope: &Scope<'p>, at: At| {
            let old = std::mem::take(&mut state);
            if at.is_none() && self.single(body, scope) {
                state = match self.one(body, scope, old) {
                    Err(Stop::Nothing) => Val::Null,
                    ended => ended?,
                };
                return Ok(());
            }
            self.eval(body, scope, old, at, &mut |value, _| {
                state = value;
                Ok(())
            })
        };
        if !matches!(patterns.list[..], [Pattern::Variable(_)]) {
            self.eval(source, scope, input, at, &mut |value, at| self.bind(patterns, scope, value, at, &mut update))?;
            return Ok(state);
        }
        let mut inside = bound(scope.clone(), Slot::Value(Val::Null));
        self.eval(source, scope, input, at, &mut |value, at| {
            match inside.as_mut().and_then(Rc::get_mut) {
                Some(frame) => frame.slot = Slot::Value(value),
                None => inside = bound(scope.clone(), Slot::Value(value)),
            }
            update(&inside, at)
        })?;
        Ok(state)
    }

    /// Runs `foreach`. @param term: that term. @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for. @param out: takes each value, with its path.
    fn foreach(&self, term: &'p Term, scope: &Scope<'p>, input: Val, at: At, out: &mut Out<'_>) -> Flow {
        let Kind::Foreach(source, patterns, start, body, extract) = &term.kind else { return Ok(()) };
        self.eval(start, scope, input.clone(), at, &mut |state, at| {
            let mut state = state;
            self.eval(source, scope, input.clone(), at, &mut |value, at| {
                self.bind(patterns, scope, value, at, &mut |scope, at| {
                    let old = std::mem::take(&mut state);
                    self.eval(body, scope, old, at, &mut |value, at| {
                        state = value.clone();
                        match extract {
                            Some(extract) => self.eval(extract, scope, value, at, out),
                            None => out(value, at),
                        }
                    })
                })
            })
        })
    }

    /// @param patterns: what `as` takes a value apart with. @param scope: the bindings there. @param value: that value. @param at: its path, if asked for.
    /// @param then: runs with the variables bound.
    fn bind(&self, patterns: &'p Patterns, scope: &Scope<'p>, value: Val, at: At, then: &mut dyn FnMut(&Scope<'p>, At) -> Flow) -> Flow {
        for (number, pattern) in patterns.list.iter().enumerate() {
            let mut slots = vec![Val::Null; patterns.count];
            let ended = self.take_apart(vec![Part::Whole(pattern, value.clone())], &mut slots, scope, at.clone(), &mut |slots, at| {
                let mut inside = scope.clone();
                for value in slots {
                    inside = bound(inside, Slot::Value(value.clone()));
                }
                then(&inside, at)
            });
            match ended {
                Err(Stop::Raise(_) | Stop::Passed | Stop::Enough) if number + 1 < patterns.list.len() => {}
                ended => return ended,
            }
        }
        Ok(())
    }

    /// @param left: parts still to look at, the next one last. @param slots: the variables. @param scope: the bindings there. @param at: its path, if asked for.
    /// @param then: runs once all are set.
    fn take_apart(
        &self,
        mut left: Vec<Part<'p>>,
        slots: &mut Vec<Val>,
        scope: &Scope<'p>,
        mut at: At,
        then: &mut dyn FnMut(&[Val], At) -> Flow,
    ) -> Flow {
        // @param of: where to look. @param key: what to look up. @param at: where that stands, moved on to what is found.
        let look = |of: &Val, key: &Val, at: &mut At| -> Flow<Val> {
            if !intact(of, at) {
                let message = format!("Invalid path expression near attempt to access element {} of {}", key.brief(14), of.brief(29));
                return Err(Stop::Raise(Val::from(message)));
            }
            let found = get(of, key)?;
            *at = reached(at.take(), Step::Key(key.clone()), &found);
            Ok(found)
        };
        while let Some(part) = left.pop() {
            match part {
                Part::Whole(Pattern::Variable(slot), value) => slots[*slot] = value,
                Part::Whole(Pattern::Array(patterns), value) => {
                    left.extend(patterns.iter().enumerate().rev().map(|(index, pattern)| Part::Item(value.clone(), index, pattern)));
                }
                Part::Whole(Pattern::Object(pairs), value) => {
                    left.extend(pairs.iter().rev().map(|(key, whole, pattern)| Part::Pair(value.clone(), key, *whole, pattern.as_ref())));
                }
                Part::Item(of, index, pattern) => {
                    let found = look(&of, &Val::from(index), &mut at)?;
                    left.push(Part::Whole(pattern, found));
                }
                Part::Pair(of, key, whole, pattern) if self.single(key, scope) => {
                    let key = match self.one_of(key, scope, &of) {
                        Err(Stop::Nothing) => return Ok(()),
                        ended => ended?,
                    };
                    let found = look(&of, &key, &mut at)?;
                    if let Some(slot) = whole {
                        slots[slot] = found.clone();
                    }
                    left.extend(pattern.map(|pattern| Part::Whole(pattern, found)));
                }
                Part::Pair(of, key, whole, pattern) => {
                    return self.eval(key, scope, of.clone(), None, &mut |key, _| {
                        let mut at = at.clone();
                        let found = look(&of, &key, &mut at)?;
                        if let Some(slot) = whole {
                            slots[slot] = found.clone();
                        }
                        let mut left = left.clone();
                        left.extend(pattern.map(|pattern| Part::Whole(pattern, found)));
                        self.take_apart(left, slots, scope, at, then)
                    });
                }
            }
        }
        then(slots, at)
    }

    /// Runs `=`, `|=` and the like. @param term: that term. @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for. @param out: takes each value, with its path.
    fn update(&self, term: &'p Term, scope: &Scope<'p>, input: Val, at: At, out: &mut Out<'_>) -> Flow {
        match &term.kind {
            Kind::Assign(paths, value) => self.each_or_one(value, scope, input, None, &mut |value, input, _| {
                let changed = self.modify(paths, scope, input, false, &mut |_| Ok(Some(value.clone())))?;
                out(changed, at.clone())
            }),
            Kind::Update(paths, change) => {
                let changed = self.modify(paths, scope, input, at.is_some(), &mut |old| self.first(change, scope, old, at.clone()))?;
                out(changed, at)
            }
            Kind::UpdateWith(op, paths, value) => self.each_or_one(value, scope, input, at, &mut |value, input, at| {
                let changed = self.modify(paths, scope, input, at.is_some(), &mut |old| Ok(Some(apply(*op, old, value.clone())?)))?;
                out(changed, at)
            }),
            Kind::UpdateOtherwise(paths, value) => self.each_or_one(value, scope, input, at, &mut |value, input, at| {
                let mut otherwise = |old: Val| Ok(Some(if old.truthy() { old } else { value.clone() }));
                let changed = self.modify(paths, scope, input, at.is_some(), &mut otherwise)?;
                out(changed, at)
            }),
            _ => Ok(()),
        }
    }

    /// @param term: what to run. @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for.
    /// @param then: takes each value, and the input; that is handed over if there is only one value.
    fn each_or_one(&self, term: &'p Term, scope: &Scope<'p>, input: Val, at: At, then: &mut dyn FnMut(Val, Val, At) -> Flow) -> Flow {
        if at.is_none() && self.single(term, scope) {
            return match self.one_of(term, scope, &input) {
                Ok(value) => then(value, input, None),
                stop => quiet(stop.map(drop)),
            };
        }
        self.eval(term, scope, input.clone(), at, &mut |value, at| then(value, input.clone(), at))
    }

    /// Runs what `|=` changes a place with. @param term: that. @param scope: the bindings there. @param input: what stands at the place.
    /// @param at: the path of the whole, if one is asked for, which leads to no part of it. @returns its first value, if it has any.
    fn first(&self, term: &'p Term, scope: &Scope<'p>, input: Val, at: At) -> Flow<Option<Val>> {
        if at.is_none() && self.single(term, scope) {
            return match self.one(term, scope, input) {
                Ok(value) => Ok(Some(value)),
                Err(Stop::Nothing) => Ok(None),
                Err(stop) => Err(stop),
            };
        }
        let (mut found, ended) = stopped(|out| self.eval(term, scope, input, at, out));
        let first = found.next();
        ended?;
        // jq has given the value it changes away by then, and with it its list of paths.
        if found.next().is_some() {
            return Err(Stop::Raise(Val::from("Paths must be specified as an array")));
        }
        Ok(first.map(|(value, _)| value))
    }

    /// @param paths: which places to change, as they are in the input. @param scope: the bindings there. @param input: what `.` is.
    /// @param traced: whether a path is asked for, which no `|=` leads to: jq takes its result out of an array it made, and says so.
    /// @param change: gives what to put there, or `None` to take it out. @returns the changed value.
    fn modify(
        &self,
        paths: &'p Term,
        scope: &Scope<'p>,
        input: Val,
        traced: bool,
        change: &mut dyn FnMut(Val) -> Flow<Option<Val>>,
    ) -> Flow<Val> {
        if !traced && self.plain(paths, scope) {
            let changed = self.change(paths, scope, input, &mut |old| Ok((change(old)?, Reach::Set)))?;
            return Ok(changed.0.unwrap_or_default());
        }
        let mut state = input.clone();
        let mut gone = Vec::new();
        self.paths(paths, scope, input, &mut |path| {
            match change(get_path(&state, &path)?)? {
                Some(value) => state = set_path(std::mem::take(&mut state), &path, value)?,
                None => gone.push(Val::from(path)),
            }
            Ok(())
        })?;
        let gone = Val::from(gone);
        if traced {
            let made = Val::from(vec![state, gone]);
            return Err(Stop::Raise(Val::from(format!("Invalid path expression near attempt to access element 0 of {}", made.brief(29)))));
        }
        Ok(delete_paths(state, &gone)?)
    }

    /// @param term: what to run. @param scope: the bindings there. @param input: what `.` is. @param then: takes each path it gives.
    fn paths(&self, term: &'p Term, scope: &Scope<'p>, input: Val, then: &mut dyn FnMut(Vec<Val>) -> Flow) -> Flow {
        let root = Some(Rc::new(Spot { up: None, step: Step::Root, value: input.clone() }));
        self.eval(term, scope, input, root, &mut |value, at| {
            if !intact(&value, &at) {
                return Err(Stop::Raise(Val::from(format!("Invalid path expression with result {}", value.brief(29)))));
            }
            then(keys(&at))
        })
    }

    /// @param term: a term. @param scope: the bindings there.
    /// @returns whether each place it leads to is met once and lies in none of the others, so that it can be changed on the way.
    fn plain(&self, term: &'p Term, scope: &Scope<'p>) -> bool {
        match &term.kind {
            Kind::Input | Kind::Special(Special::Empty, _) => true,
            Kind::Index(of, key, _) => self.single(key, scope) && self.plain(of, scope),
            Kind::Each(of, _) => self.plain(of, scope),
            Kind::Pipe(left, right) => self.plain(left, scope) && self.plain(right, scope),
            Kind::If(condition, then, otherwise) => {
                self.single(condition, scope)
                    && self.plain(then, scope)
                    && otherwise.as_ref().is_none_or(|otherwise| self.plain(otherwise, scope))
            }
            Kind::Parameter(up) => match above(scope, *up) {
                Some(frame) => matches!(&frame.slot, Slot::Closure(argument, around, _) if self.plain(argument, around)),
                None => false,
            },
            _ => false,
        }
    }

    /// @param term: a term that is [`Machine::plain`]. @param scope: the bindings there. @param input: what `.` is.
    /// @param change: gives what stands at each place it leads to afterwards.
    fn change(&self, term: &'p Term, scope: &Scope<'p>, input: Val, change: &mut Change<'_>) -> Flow<Changed> {
        self.room(|| match &term.kind {
            Kind::Input => change(input),
            Kind::Index(of, key, optional) => {
                let key = match self.one_of(key, scope, &input) {
                    Err(Stop::Nothing) => return Ok((Some(input), Reach::None)),
                    ended => ended?,
                };
                self.change(of, scope, input, &mut |of| change_item(of, &key, *optional, change))
            }
            Kind::Each(of, optional) => self.change(of, scope, input, &mut |of| change_each(of, *optional, change)),
            Kind::Pipe(left, right) => self.change(left, scope, input, &mut |value| self.change(right, scope, value, change)),
            Kind::If(condition, then, otherwise) => match (self.test(condition, scope, &input), otherwise) {
                (Ok(true), _) => self.change(then, scope, input, change),
                (Ok(false), Some(otherwise)) => self.change(otherwise, scope, input, change),
                (Ok(false), None) => change(input),
                (Err(Stop::Nothing), _) => Ok((Some(input), Reach::None)),
                (Err(stop), _) => Err(stop),
            },
            Kind::Parameter(up) => match above(scope, *up) {
                Some(frame) => match &frame.slot {
                    Slot::Closure(argument, around, _) => self.change(argument, around, input, change),
                    _ => Ok((Some(input), Reach::None)),
                },
                None => Ok((Some(input), Reach::None)),
            },
            _ => Ok((Some(input), Reach::None)),
        })
    }

    /// @param value: where to go down from. @param at: its path, if asked for. @param out: takes each value in it, itself first.
    fn descend(&self, value: Val, at: At, out: &mut Out<'_>) -> Flow {
        self.room(|| {
            out(value.clone(), at.clone())?;
            self.each(value, at, true, &mut |value, at| self.descend(value, at, out))
        })
    }

    /// @param by: gives the keys; a single one compares as the array of it does. @param scope: the bindings there. @param input: what `.` is. @param what: jq's name for the function.
    /// @returns the items of an array, each with its key, or jq's error for that function.
    fn keyed(&self, by: &'p Term, scope: &Scope<'p>, input: Val, what: &str) -> Flow<Vec<(Val, Val)>> {
        let list = match input {
            Val::Arr(list) => items(list),
            input => {
                let mut keys = Vec::new();
                self.each(input.clone(), None, false, &mut |value, _| {
                    keys.push(Val::from(self.collect(by, scope, value, None)?));
                    Ok(())
                })?;
                return super::value::mismatch(&input, &Val::from(keys), what).map_err(Stop::Raise);
            }
        };
        let single = self.single(by, scope);
        let mut pairs = Vec::with_capacity(list.len());
        for item in list {
            let key = match if single { self.one(by, scope, item.clone()) } else { Err(Stop::Nothing) } {
                Ok(key) => Val::from(vec![key]),
                Err(Stop::Nothing) if single => Val::from(Vec::new()),
                Err(Stop::Nothing) => Val::from(self.collect(by, scope, item.clone(), None)?),
                Err(stop) => return Err(stop),
            };
            pairs.push((key, item));
        }
        Ok(pairs)
    }

    /// Runs what needs more than its input and the values of its arguments. @param special: which. @param arguments: what it is called with.
    /// @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for. @param out: takes each value, with its path.
    fn special(&self, special: Special, arguments: &'p [Term], scope: &Scope<'p>, input: Val, at: At, out: &mut Out<'_>) -> Flow {
        match (special, arguments) {
            (Special::Empty, _) => Ok(()),
            (Special::Recurse, _) => self.descend(input, at, out),
            (Special::First, [of]) => {
                self.label();
                let found = stopped(|out| self.eval(of, scope, input, at, out));
                settled(found, out).map(drop)
            }
            (Special::Last, [of]) => {
                let mut last = Val::Null;
                self.eval(of, scope, input, at.clone(), &mut |value, _| {
                    last = value;
                    Ok(())
                })?;
                out(last, at)
            }
            (Special::Limit, [count, of]) => self.eval(count, scope, input.clone(), None, &mut |count, _| {
                if !compare(&count, &Val::Num(0.0)).is_gt() {
                    return if equal(&count, &Val::Num(0.0)) { Ok(()) } else { self.eval(of, scope, input.clone(), at.clone(), out) };
                }
                self.label();
                self.counted(of, scope, input.clone(), at.clone(), count, &mut |value, at, _| out(value, at))
            }),
            (Special::Skip, [count, of]) => self.eval(count, scope, input.clone(), None, &mut |count, _| {
                if compare(&count, &Val::Num(0.0)).is_lt() {
                    return Err(Stop::Raise(Val::from("skip doesn't support negative count")));
                }
                if !compare(&count, &Val::Num(0.0)).is_gt() {
                    return self.eval(of, scope, input.clone(), at.clone(), out);
                }
                let mut left = count;
                self.eval(of, scope, input.clone(), at.clone(), &mut |value, at| {
                    left = apply(Op::Subtract, std::mem::take(&mut left), Val::Num(1.0))?;
                    if compare(&left, &Val::Num(0.0)).is_lt() { out(value, at) } else { Ok(()) }
                })
            }),
            (Special::Nth, [count, of]) => self.eval(count, scope, input.clone(), None, &mut |count, _| {
                if compare(&count, &Val::Num(0.0)).is_lt() {
                    return Err(Stop::Raise(Val::from("nth doesn't support negative indices")));
                }
                self.label();
                let count = apply(Op::Add, count, Val::Num(1.0))?;
                self.counted(of, scope, input.clone(), at.clone(), count, &mut |value, at, last| if last { out(value, at) } else { Ok(()) })
            }),
            (Special::IsEmpty, [of]) => {
                self.label();
                answered(stopped(|out| self.eval(of, scope, input, None, out)), false, &at, out)
            }
            (Special::Any | Special::All, [of, condition]) => {
                self.label();
                let sought = special == Special::Any;
                let found = stopped(|out| {
                    self.eval(of, scope, input, None, &mut |value, _| {
                        self.eval(condition, scope, value, None, &mut |value, _| {
                            if value.truthy() == sought { out(value, None) } else { Ok(()) }
                        })
                    })
                });
                answered(found, sought, &at, out)
            }
            (Special::Range, [to]) => self.eval(to, scope, input, None, &mut |to, _| range(&Val::Num(0.0), &to, &at, out)),
            (Special::Range, [from, to]) => self.eval(from, scope, input.clone(), None, &mut |from, _| {
                self.eval(to, scope, input.clone(), None, &mut |to, _| range(&from, &to, &at, out))
            }),
            (Special::Range, [from, to, by]) => self.eval(from, scope, input.clone(), None, &mut |from, _| {
                self.eval(to, scope, input.clone(), None, &mut |to, _| {
                    self.eval(by, scope, input.clone(), None, &mut |by, _| range_by(from.clone(), &to, &by, &at, out))
                })
            }),
            (Special::Path, [of]) => self.paths(of, scope, input, &mut |path| out(Val::from(path), at.clone())),
            (Special::GetPath, [path]) => self.eval(path, scope, input.clone(), None, &mut |path, _| {
                let Val::Arr(keys) = &path else {
                    return Err(Stop::Raise(Val::from("Path must be specified as an array")));
                };
                let found = get_path(&input, keys)?;
                if !intact(&input, &at) {
                    return Err(Stop::Raise(Val::from(format!("Invalid path expression with result {}", input.brief(29)))));
                }
                let at = reached(at.clone(), Step::Path(keys.clone()), &found);
                out(found, at)
            }),
            (Special::Delete, [paths]) => {
                if self.plain(paths, scope) {
                    let changed = self.change(paths, scope, input, &mut |_| Ok((None, Reach::Set)))?;
                    return out(changed.0.unwrap_or_default(), at);
                }
                let mut gone = Vec::new();
                self.paths(paths, scope, input.clone(), &mut |path| {
                    gone.push(Val::from(path));
                    Ok(())
                })?;
                out(delete_paths(input, &Val::from(gone))?, at)
            }
            (Special::SortBy, [by]) => {
                let mut pairs = self.keyed(by, scope, input, "cannot be sorted, as they are not both arrays")?;
                functions::sort_pairs(&mut pairs);
                out(Val::from(pairs.into_iter().map(|pair| pair.1).collect::<Vec<_>>()), at)
            }
            (Special::GroupBy | Special::UniqueBy, [by]) => {
                let mut pairs = self.keyed(by, scope, input, "cannot be sorted, as they are not both arrays")?;
                functions::sort_pairs(&mut pairs);
                let mut groups: Vec<Vec<Val>> = Vec::new();
                let mut key = None;
                for (this, item) in pairs {
                    match groups.last_mut() {
                        Some(group) if key.as_ref().is_some_and(|key| equal(key, &this)) => {
                            if special == Special::GroupBy {
                                group.push(item);
                            }
                        }
                        _ => {
                            groups.push(vec![item]);
                            key = Some(this);
                        }
                    }
                }
                let list = if special == Special::GroupBy {
                    groups.into_iter().map(Val::from).collect::<Vec<_>>()
                } else {
                    groups.into_iter().flatten().collect()
                };
                out(Val::from(list), at)
            }
            (Special::MinBy | Special::MaxBy, [by]) => {
                let pairs = self.keyed(by, scope, input, "cannot be iterated over")?;
                out(functions::extreme(pairs, special == Special::MinBy), at)
            }
            (Special::Match, [pattern, flags, test]) => self.eval(test, scope, input.clone(), None, &mut |test, _| {
                self.eval(flags, scope, input.clone(), None, &mut |flags, _| {
                    self.eval(pattern, scope, input.clone(), None, &mut |pattern, _| {
                        out(self.patterns.find(&input, &pattern, &flags, matches!(test, Val::Bool(true)))?, at.clone())
                    })
                })
            }),
            (Special::Environment, _) => {
                let environment = self.host.borrow_mut().environment();
                out(environment, at)
            }
            (Special::Input, _) => {
                let next = self.host.borrow_mut().next();
                match next {
                    Some(Ok(value)) => out(value, at),
                    Some(Err(message)) => Err(Stop::Raise(Val::from(message))),
                    None => Err(Stop::Raise(Val::from("break"))),
                }
            }
            (Special::Debug | Special::Stderr, _) => {
                self.host.borrow_mut().note(special == Special::Debug, &input);
                out(input, at)
            }
            (Special::Folders, _) => {
                let folders = self.host.borrow_mut().folders();
                out(folders, at)
            }
            (Special::Module, _) => {
                let Some(name) = input.text() else {
                    return Err(Stop::Raise(Val::from("modulemeta input module name must be a string")));
                };
                let module = self.host.borrow_mut().module(name).map_err(|message| Stop::Raise(Val::from(message)))?;
                out(module, at)
            }
            (Special::File, _) => {
                let name = self.host.borrow_mut().place().0;
                out(name.map_or(Val::Null, Val::from), at)
            }
            (Special::Line, _) => {
                let line = self.host.borrow_mut().place().1;
                out(Val::from(line), at)
            }
            (Special::Localtime, _) => {
                let zone = self.host.borrow_mut().zone();
                out(time::localtime(&input, &zone)?, at)
            }
            (Special::Strptime | Special::Strftime | Special::Strflocaltime, [format]) => {
                let zone = self.host.borrow_mut().zone();
                self.eval(format, scope, input.clone(), None, &mut |format, _| {
                    let made = match special {
                        Special::Strptime => time::read(&input, &format, &zone)?,
                        _ => time::write(&input, &format, &zone, special == Special::Strflocaltime)?,
                    };
                    out(made, at.clone())
                })
            }
            (Special::Halt, []) => Err(Stop::Halt(Box::new((0, None)))),
            (Special::Halt, [status]) => self.eval(status, scope, input.clone(), None, &mut |status, _| match status.number() {
                Some(status) => Err(Stop::Halt(Box::new((super::halt_status(status), Some(input.clone()))))),
                None => Err(Stop::Raise(Val::from(format!("{} halt_error/1: number required", input.named())))),
            }),
            _ => Ok(()),
        }
    }

    /// @param of: what to run. @param scope: the bindings there. @param input: what `.` is. @param at: its path, if asked for.
    /// @param count: how many values to take. @param then: takes each, and whether it is the last.
    fn counted(
        &self,
        of: &'p Term,
        scope: &Scope<'p>,
        input: Val,
        at: At,
        count: Val,
        then: &mut dyn FnMut(Val, At, bool) -> Flow,
    ) -> Flow {
        let mut left = count;
        let mut done = false;
        match self.eval(of, scope, input, at, &mut |value, at| {
            left = apply(Op::Subtract, std::mem::take(&mut left), Val::Num(1.0))?;
            let last = !compare(&left, &Val::Num(0.0)).is_gt();
            done = false;
            then(value, at, last)?;
            done = last;
            if last { Err(Stop::Enough) } else { Ok(()) }
        }) {
            Err(Stop::Enough) if done => Ok(()),
            ended => ended,
        }
    }
}

/// The values that [`stopped`] ended at, and whether it did at all.
type Found = (std::iter::Chain<std::option::IntoIter<(Val, At)>, std::vec::IntoIter<(Val, At)>>, Flow<bool>);

/// @param run: gives values to the function it gets. @returns the first of them; only a `?//` on the way goes on from there, to give one more for each further pattern.
fn stopped(run: impl FnOnce(&mut Out<'_>) -> Flow) -> Found {
    let (mut first, mut more) = (None, Vec::new());
    let ended = run(&mut |value, at| {
        match first {
            None => first = Some((value, at)),
            Some(_) => more.push((value, at)),
        }
        Err(Stop::Enough)
    });
    let ended = match ended {
        Err(Stop::Enough) if first.is_some() => Ok(true),
        ended => ended.map(|()| false),
    };
    (first.into_iter().chain(more), ended)
}

/// @param found: what [`stopped`] gave. @param then: takes each value; when it fails, a `?//` goes on just as where a function stops.
/// @returns whether it was stopped.
fn settled(found: Found, then: &mut Out<'_>) -> Flow<bool> {
    let mut last = Ok(());
    for (value, at) in found.0 {
        last = match then(value, at) {
            Err(stop @ (Stop::Nothing | Stop::Closed | Stop::Halt(_))) => return Err(stop),
            ended => ended,
        };
    }
    if found.1? { last.map(|()| true) } else { Ok(false) }
}

/// @param found: what [`stopped`] gave. @param answer: what each value of it means. @param at: a path, if asked for. @param out: takes the answers.
fn answered(found: Found, answer: bool, at: &At, out: &mut Out<'_>) -> Flow {
    if settled(found, &mut |_, _| out(Val::Bool(answer), at.clone()))? { Ok(()) } else { out(Val::Bool(!answer), at.clone()) }
}

/// A part of a value that `as` still has to look at.
#[derive(Clone)]
enum Part<'p> {
    Whole(&'p Pattern, Val),
    Item(Val, usize, &'p Pattern),
    Pair(Val, &'p Term, Option<usize>, Option<&'p Pattern>),
}

/// @param null: whether `null` stood where a change went. @param reach: how far that went. @returns whether jq then sets the place anew: it goes below all but `null`.
fn settles(null: bool, reach: Reach) -> bool {
    reach == Reach::Set || (reach == Reach::Null && !null)
}

/// @param of: a value. @param key: which part of it to change. @param optional: whether a `?` stands behind the key.
/// @param change: gives what stands there afterwards.
fn change_item(of: Val, key: &Val, optional: bool, change: &mut Change<'_>) -> Flow<Changed> {
    let before = of.shared();
    let mut of = of;
    let slot = match (&mut of, key) {
        (Val::Obj(map), Val::Str(key)) => Rc::make_mut(map).get_mut(key),
        (Val::Arr(list), Val::Num(index)) if *index >= 0.0 => Rc::make_mut(list).get_mut(*index as usize),
        _ => None,
    };
    let (new, null, reach) = if let Some(slot) = slot {
        let null = matches!(slot, Val::Null);
        let (new, reach) = change(std::mem::take(slot))?;
        if let Some(new) = new {
            *slot = new;
            return Ok(if settles(null, reach) { (Some(of), Reach::Set) } else { (Some(before.unwrap_or(of)), reach) });
        }
        (None, null, reach)
    } else {
        let old = match looked(get(&of, key), optional) {
            Err(Stop::Nothing) => return Ok((Some(before.unwrap_or(of)), Reach::None)),
            ended => ended?,
        };
        let null = matches!(old, Val::Null);
        let (new, reach) = change(old)?;
        (new, null, reach)
    };
    match new {
        Some(new) if settles(null, reach) => Ok((Some(set(of, key, new)?), Reach::Set)),
        Some(_) => Ok((Some(before.unwrap_or(of)), reach)),
        None if matches!(of, Val::Null) => Ok((Some(of), Reach::Null)),
        None => Ok((Some(delete_paths(of, &Val::from(vec![Val::from(vec![key.clone()])]))?), Reach::Set)),
    }
}

/// @param of: a value whose items are changed. @param optional: whether one without items is left as it is.
/// @param change: gives what stands in their place. @returns one that has none as it is, as a path may lead to it.
fn change_each(of: Val, optional: bool, change: &mut Change<'_>) -> Flow<Changed> {
    let before = of.shared();
    let mut all = Reach::None;
    // @param value: an item. @returns what stands in its place, if anything.
    let mut item = |value: Val| {
        let null = matches!(value, Val::Null);
        let (new, reach) = change(value)?;
        let reach = if new.is_none() || settles(null, reach) { Reach::Set } else { reach };
        if reach > all {
            all = reach;
        }
        Ok::<_, Stop>(new)
    };
    let changed = match of {
        Val::Arr(mut list) => {
            if !list.is_empty() {
                let items = Rc::make_mut(&mut list);
                let mut kept = Vec::new();
                for value in items.iter_mut() {
                    let new = item(std::mem::take(value))?;
                    kept.push(new.is_some());
                    *value = new.unwrap_or_default();
                }
                if kept.contains(&false) {
                    let mut kept = kept.into_iter();
                    items.retain(|_| kept.next().unwrap_or(true));
                }
            }
            Val::Arr(list)
        }
        Val::Obj(mut map) => {
            if !map.is_empty() {
                Rc::make_mut(&mut map).change(item)?;
            }
            Val::Obj(map)
        }
        of if optional => of,
        of => return Err(Stop::Raise(Val::from(format!("Cannot iterate over {}", of.named())))),
    };
    Ok((Some(if all == Reach::Set { changed } else { before.unwrap_or(changed) }), all))
}

/// @param from: first number. @param to: what they stay below; jq goes on unless one has reached it, so a NaN never ends.
/// @param at: a path, if asked for. @param out: takes each number.
fn range(from: &Val, to: &Val, at: &At, out: &mut Out<'_>) -> Flow {
    let (Some(from), Some(to)) = (from.number(), to.number()) else { return Ok(fault("Range bounds must be numeric")?) };
    let mut number = from;
    loop {
        if number >= to {
            return Ok(());
        }
        out(Val::Num(number), at.clone())?;
        number += 1.0;
    }
}

/// @param from: first value. @param to: what the values do not reach. @param by: what is added each time.
/// @param at: a path, if asked for. @param out: takes each value.
fn range_by(from: Val, to: &Val, by: &Val, at: &At, out: &mut Out<'_>) -> Flow {
    let sign = compare(by, &Val::Num(0.0));
    let mut value = from;
    while sign.is_ne() && compare(&value, to) == sign.reverse() {
        out(value.clone(), at.clone())?;
        value = apply(Op::Add, value, by.clone())?;
    }
    Ok(())
}
