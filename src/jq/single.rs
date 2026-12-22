//! Finds the terms that give at most one value, which the machine then runs without a step behind them.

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

/// What is known of the body of each definition, and how many parameters and `$name`s it has.
struct Bodies(Vec<(One, usize, Vec<bool>)>);

/// @param definitions: all of a program. Marks each of their terms.
/// Starts from the best, as a function that calls itself gives no more values for it.
pub(super) fn settle(definitions: &mut [Definition]) {
    let mut bodies =
        Bodies(definitions.iter().map(|definition| (One::Yes, definition.parameters.len(), definition.parameters.clone())).collect());
    loop {
        let mut changed = false;
        for (id, definition) in definitions.iter_mut().enumerate() {
            let one = bodies.look(&mut definition.body);
            if bodies.0[id].0 != one {
                bodies.0[id].0 = one;
                changed = true;
            }
        }
        if !changed {
            return;
        }
    }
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
        let mut one = if patterns.list.len() == 1 { One::Yes } else { One::No };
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
            Kind::Special(special, terms) => self.special(*special, terms),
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
                self.look(paths);
                self.look(value)
            }
            Kind::Update(paths, change) => {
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
