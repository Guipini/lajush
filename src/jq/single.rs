//! Finds the terms that give at most one value, which the machine then runs without a step behind them.

use std::cell::Cell;

use super::functions::Special;
use super::parse::{Definition, Kind, Pattern, Patterns, Term};
use super::stack::roomy;

/// Whether a term gives at most one value for an input.
#[derive(Clone, PartialEq, Debug)]
pub(super) enum One {
    Yes,
    No,
    /// If these arguments of the functions around it do, given as how far up they were set.
    If(Vec<usize>),
}

impl One {
    /// @param other: what has to hold too.
    fn and(self, other: One) -> One {
        match (self, other) {
            (One::Yes, one) | (one, One::Yes) => one,
            (One::If(mut one), One::If(other)) => {
                one.extend(other);
                one.sort_unstable();
                one.dedup();
                One::If(one)
            }
            _ => One::No,
        }
    }

    /// @param count: how many bindings a term makes. @returns the same as seen from outside of them.
    fn without(self, count: usize) -> One {
        match self {
            One::If(parameters) => One::If(parameters.into_iter().filter_map(|up| up.checked_sub(count)).collect()),
            one => one,
        }
    }
}

/// What is known of the body of each definition, and how many parameters and `$name`s it has;
/// and whether a `?//` stands anywhere: it goes on with its next pattern where a function stops early; and [`makes_text`] of any path.
struct Bodies(Vec<(One, usize, Vec<bool>)>, Cell<bool>, Cell<bool>);

/// @param definitions: all of a program. Marks each of their terms.
/// Starts from the best, as a function that calls itself gives no more values for it.
/// @returns whether a path may lead through text that the program makes: jq then tells it from the same text of the input.
pub(super) fn settle(definitions: &mut [Definition]) -> bool {
    let unknown = definitions.iter().map(|definition| (One::Yes, definition.parameters.len(), definition.parameters.clone()));
    let mut bodies = Bodies(unknown.collect(), Cell::new(false), Cell::new(false));
    loop {
        let alternatives = bodies.1.get();
        let mut changed = false;
        for (id, definition) in definitions.iter_mut().enumerate() {
            let one = bodies.look(&mut definition.body);
            if bodies.0[id].0 != one {
                bodies.0[id].0 = one;
                changed = true;
            }
        }
        if !changed && bodies.1.get() == alternatives {
            return bodies.2.get();
        }
    }
}

/// @param term: a term whose paths are asked for. @returns whether its value, or one on the way, may be text that the program made.
fn makes_text(term: &Term) -> bool {
    roomy(|| match &term.kind {
        Kind::Input
        | Kind::Array(_)
        | Kind::Object(_)
        | Kind::And(..)
        | Kind::Or(..)
        | Kind::Negate(_)
        | Kind::Break(_)
        | Kind::Special(Special::Empty | Special::Recurse | Special::GetPath, _) => false,
        Kind::Const(value) => value.text().is_some(),
        Kind::Index(of, ..) | Kind::Slice(of, ..) | Kind::Each(of, _) => makes_text(of),
        Kind::Pipe(left, right) | Kind::Comma(left, right) | Kind::Otherwise(left, right) => makes_text(left) || makes_text(right),
        Kind::If(_, then, otherwise) => makes_text(then) || otherwise.as_deref().is_some_and(makes_text),
        Kind::Try(body, handler) => makes_text(body) || handler.as_deref().is_some_and(makes_text),
        Kind::Special(Special::First | Special::Last, terms) => terms.iter().any(makes_text),
        Kind::Special(Special::Limit | Special::Skip | Special::Nth, terms) => terms.iter().skip(1).any(makes_text),
        _ => true,
    })
    .unwrap_or(true)
}

impl Bodies {
    /// @param term: a term to mark. @returns what it was marked with.
    fn look(&self, term: &mut Term) -> One {
        let one = roomy(|| self.kind(&mut term.kind)).unwrap_or(One::No);
        term.one = one.clone();
        one
    }

    /// @param terms: terms to mark. @returns whether all of them give at most one value.
    fn all<'t>(&self, terms: impl IntoIterator<Item = &'t mut Term>) -> One {
        terms.into_iter().fold(One::Yes, |one, term| one.and(self.look(term)))
    }

    /// @param patterns: what `as` takes a value apart with. @returns whether that can be done in one way only.
    fn patterns(&self, patterns: &mut Patterns) -> One {
        let mut one = One::Yes;
        if patterns.list.len() > 1 {
            self.1.set(true);
            one = One::No;
        }
        let mut left: Vec<&mut Pattern> = patterns.list.iter_mut().collect();
        while let Some(pattern) = left.pop() {
            match pattern {
                Pattern::Variable(_) => {}
                Pattern::Array(items) => left.extend(items),
                Pattern::Object(pairs) => {
                    for (key, _, inner) in pairs {
                        one = one.and(self.look(key));
                        left.extend(inner);
                    }
                }
            }
        }
        one
    }

    /// @param kind: what a term does. @returns whether that gives at most one value.
    fn kind(&self, kind: &mut Kind) -> One {
        match kind {
            Kind::Input | Kind::Const(_) | Kind::Variable(_) | Kind::Format(_) | Kind::Break(_) => One::Yes,
            Kind::Array(of) => {
                self.look(of);
                One::Yes
            }
            Kind::Each(of, _) => {
                self.look(of);
                One::No
            }
            Kind::Slice(of, from, to, _) => {
                let bounds = [from, to].into_iter().flatten().map(|bound| &mut **bound);
                self.all(bounds).and(self.look(of))
            }
            Kind::Object(pairs) => {
                let mut one = One::Yes;
                for (key, value) in pairs {
                    one = one.and(self.look(key)).and(self.all(value));
                }
                one
            }
            Kind::Text(_, terms) | Kind::Function(_, terms) => self.all(terms),
            Kind::Special(special, terms) => {
                if matches!(special, Special::Path | Special::Delete) {
                    self.lead(&terms[0]);
                }
                self.special(*special, terms)
            }
            Kind::Negate(of) => self.look(of),
            Kind::Index(left, right, _)
            | Kind::Binary(_, left, right)
            | Kind::And(left, right)
            | Kind::Or(left, right)
            | Kind::Otherwise(left, right)
            | Kind::Pipe(left, right) => self.look(left).and(self.look(right)),
            Kind::Comma(left, right) => {
                self.look(left);
                self.look(right);
                One::No
            }
            Kind::Assign(paths, value) | Kind::UpdateWith(_, paths, value) | Kind::UpdateOtherwise(paths, value) => {
                self.lead(paths);
                self.look(paths);
                self.look(value)
            }
            Kind::Update(paths, change) => {
                self.lead(paths);
                self.look(paths);
                self.look(change);
                One::Yes
            }
            Kind::If(condition, then, otherwise) => {
                let one = self.look(condition).and(self.look(then));
                one.and(self.all(otherwise.as_deref_mut()))
            }
            Kind::Try(body, handler) => self.look(body).and(self.all(handler.as_deref_mut())),
            Kind::Reduce(source, patterns, start, body) => {
                self.look(source);
                self.patterns(patterns);
                self.look(body);
                self.look(start)
            }
            Kind::Foreach(source, patterns, start, body, extract) => {
                self.all([&mut **source, &mut **start, &mut **body]);
                self.all(extract.as_deref_mut());
                self.patterns(patterns);
                One::No
            }
            Kind::Bind(source, patterns, body) => {
                let one = self.look(source).and(self.patterns(patterns));
                one.and(self.look(body).without(patterns.count))
            }
            Kind::Label(body) => self.look(body).without(1),
            Kind::Parameter(up) => One::If(vec![*up]),
            Kind::Call(id, up, arguments) => self.call(*id, *up, arguments),
        }
    }

    /// @param paths: a term whose paths are asked for; notes whether it [`makes_text`].
    fn lead(&self, paths: &Term) {
        if !self.2.get() && makes_text(paths) {
            self.2.set(true);
        }
    }

    /// @param id: a definition. @param up: how far up it was made. @param arguments: what it is called with.
    fn call(&self, id: usize, up: usize, arguments: &mut [Term]) -> One {
        let mut given: Vec<One> = arguments.iter_mut().map(|argument| self.look(argument)).collect();
        let (body, count, variables) = &self.0[id];
        let values = variables.iter().filter(|variable| **variable).count();
        let mut one = One::Yes;
        for (argument, variable) in given.iter().zip(variables) {
            if *variable {
                one = one.and(argument.clone());
            }
        }
        match body {
            One::Yes => one,
            One::No => One::No,
            One::If(parameters) => {
                for far in parameters {
                    one = one.and(match far.checked_sub(values) {
                        None => One::No,
                        Some(far) if far < *count => std::mem::replace(&mut given[count - 1 - far], One::Yes),
                        Some(far) => One::If(vec![far - count + up]),
                    });
                }
                one
            }
        }
    }

    /// @param special: what the machine does itself. @param terms: its arguments. Of `nth` only the count matters, which comes first.
    fn special(&self, special: Special, terms: &mut [Term]) -> One {
        let all = self.all(terms.iter_mut());
        match special {
            Special::Recurse | Special::Limit | Special::Skip | Special::Range => One::No,
            Special::First | Special::Nth | Special::IsEmpty | Special::Any | Special::All if self.1.get() => One::No,
            Special::Nth => terms.first().map_or(One::No, |count| count.one.clone()),
            Special::Path
            | Special::GetPath
            | Special::Match
            | Special::Halt
            | Special::Strptime
            | Special::Strftime
            | Special::Strflocaltime => all,
            _ => One::Yes,
        }
    }
}
