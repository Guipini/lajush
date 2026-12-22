//! jq's grammar: a filter made into terms whose names are all looked up.

use std::collections::HashMap;
use std::rc::Rc;

use super::functions::{self, Function, Special};
use super::lex::{Token, Word, words};
use super::modules::{self, Shelf, part};
use super::single::{One, settle};
use super::stack::roomy;
use super::value::{Map, Op, Val, apply, object};

/// How deep terms may stand in one another, as in jq.
const DEEPEST: usize = 10_000;
/// How many operators may follow one another on the left.
const LONGEST: usize = 100_000;

/// A filter, and whether it gives at most one value for an input.
pub(super) struct Term {
    pub(super) kind: Kind,
    pub(super) one: One,
}

/// How `\(...)` in a string is written.
#[derive(Clone, PartialEq)]
pub(super) enum Format {
    Text,
    Json,
    Csv,
    Tsv,
    Html,
    Uri,
    Urid,
    Sh,
    Base64,
    Base64d,
    Unknown(String),
}

/// What `as` takes a value apart with; a variable goes by its place among all of the `as`.
pub(super) enum Pattern {
    Variable(usize),
    Array(Vec<Pattern>),
    /// Keys, a variable for the whole value there, and what takes it apart.
    Object(Vec<(Term, Option<usize>, Option<Pattern>)>),
}

/// The patterns between `?//`, and how many variables they set.
pub(super) struct Patterns {
    pub(super) list: Vec<Pattern>,
    pub(super) count: usize,
}

/// Variables, parameters and labels are given as how far up they were set.
pub(super) enum Kind {
    Input,
    Const(Val),
    Variable(usize),
    Index(Box<Term>, Box<Term>, bool),
    /// The value, and from where to where.
    Slice(Box<Term>, Option<Box<Term>>, Option<Box<Term>>, bool),
    Each(Box<Term>, bool),
    Array(Box<Term>),
    /// Keys and values; without one, the input's own value of that key.
    Object(Vec<(Term, Option<Term>)>),
    Text(Format, Vec<Term>),
    Format(Format),
    Negate(Box<Term>),
    Binary(Op, Box<Term>, Box<Term>),
    And(Box<Term>, Box<Term>),
    Or(Box<Term>, Box<Term>),
    Otherwise(Box<Term>, Box<Term>),
    Pipe(Box<Term>, Box<Term>),
    Comma(Box<Term>, Box<Term>),
    Assign(Box<Term>, Box<Term>),
    Update(Box<Term>, Box<Term>),
    UpdateWith(Op, Box<Term>, Box<Term>),
    UpdateOtherwise(Box<Term>, Box<Term>),
    If(Box<Term>, Box<Term>, Option<Box<Term>>),
    Try(Box<Term>, Option<Box<Term>>),
    Reduce(Box<Term>, Patterns, Box<Term>, Box<Term>),
    Foreach(Box<Term>, Patterns, Box<Term>, Box<Term>, Option<Box<Term>>),
    Bind(Box<Term>, Patterns, Box<Term>),
    Label(Box<Term>),
    Break(usize),
    Parameter(usize),
    /// A definition, how far up it was made, and its arguments.
    Call(usize, usize, Vec<Term>),
    Function(Function, Vec<Term>),
    Special(Special, Vec<Term>),
}

/// A `def`: for each parameter whether it is a `$name`, and its body.
pub(super) struct Definition {
    pub(super) parameters: Vec<bool>,
    pub(super) body: Term,
    /// The definitions the body calls.
    calls: Vec<usize>,
    /// Which source holds names in the body that mean nothing, where in it, and jq's message.
    unknown: Vec<(usize, usize, String)>,
}

/// A filter ready to run: its definitions, the filter itself first.
pub(super) struct Program {
    pub(super) definitions: Vec<Definition>,
    /// Whether it has to tell a text from an equal one, as [`telling_apart`](super::value::telling_apart) does.
    pub(super) apart: bool,
}

/// What a name in scope is; numbers are how many bindings stood when it was made.
#[derive(Clone)]
enum Meaning {
    /// What a file of data holds.
    Data(Val),
    Variable(usize),
    Parameter(usize),
    Label(usize),
    Definition {
        arity: usize,
        id: usize,
        depth: usize,
    },
}

/// Marks that a syntax error was noted.
struct Failed;

type Parsed<T = Term> = Result<T, Failed>;

/// @param kind: a term. @returns it, for [`settle`] to find out how many values it gives.
fn term(kind: Kind) -> Term {
    Term { kind, one: One::No }
}

/// @param kind: what to box. @returns the term in a box.
fn boxed(kind: Kind) -> Box<Term> {
    Box::new(term(kind))
}

/// @param condition: what to look at. @returns the input where it holds, else nothing.
fn select(condition: Kind) -> Kind {
    Kind::If(boxed(condition), boxed(Kind::Input), Some(boxed(Kind::Special(Special::Empty, Vec::new()))))
}

/// @param terms: what stands between commas. @returns them as terms that do not nest deep.
fn commas(mut terms: Vec<Term>) -> Term {
    let half = terms.split_off(terms.len() / 2);
    match (half.len(), terms.is_empty()) {
        (0, _) => term(Kind::Special(Special::Empty, Vec::new())),
        (1, true) => half.into_iter().next().unwrap_or_else(|| term(Kind::Input)),
        _ => term(Kind::Comma(Box::new(commas(terms)), Box::new(commas(half)))),
    }
}

/// @param of: a term. @param out: the constants between its commas. @returns whether it is nothing else.
fn constants(of: &Term, out: &mut Vec<Val>) -> bool {
    match &of.kind {
        Kind::Const(value) => {
            out.push(value.clone());
            true
        }
        Kind::Comma(left, right) => constants(left, out) && constants(right, out),
        _ => false,
    }
}

/// The definitions of a program while it is read.
struct Builder<'a> {
    definitions: Vec<Option<Definition>>,
    /// jq's own definitions that were called, by name and number of arguments.
    library: HashMap<(&'static str, usize), usize>,
    /// The library definitions still to be read.
    waiting: Vec<(usize, &'static str)>,
    /// Variables from the command line.
    globals: &'a [(String, Val)],
    shelf: &'a Shelf<'a>,
    /// The filter, then the files of the modules: how jq names each, and its text.
    sources: Vec<(String, Rc<str>)>,
    /// The definitions of each module that was read, by its file.
    modules: Vec<(String, Names)>,
    /// The files of the modules that are being read.
    open: Vec<String>,
    /// jq's messages for the modules.
    faults: Vec<String>,
}

/// Names with what they mean; the last of the same name counts.
type Names = Vec<(String, Meaning)>;

struct Parser<'a, 'b> {
    /// Which of the sources `filter` is.
    source: usize,
    filter: &'a str,
    tokens: Vec<Token>,
    at: usize,
    names: Names,
    /// How many bindings the running filter will have set here.
    depth: usize,
    builder: &'a mut Builder<'b>,
    calls: Vec<usize>,
    unknown: Vec<(usize, usize, String)>,
    /// Messages with their places.
    errors: Vec<(usize, String)>,
    /// Whether jq's parser has recovered from the error by now.
    recovered: bool,
    /// How deep the term that is read stands in others.
    nested: usize,
    /// How many terms became constants here that are none to jq: negative numbers, and variables from the command line.
    folded: usize,
}

/// How tightly each operator binds; the one to its right may repeat it, or may not.
#[derive(Clone, Copy, PartialEq)]
enum Side {
    Left,
    Right,
    Neither,
}

/// @param sign: an operator. @returns how tightly it binds and to which side.
fn binding(sign: &str) -> Option<(u8, Side)> {
    Some(match sign {
        "|" => (1, Side::Right),
        "," => (2, Side::Left),
        "//" => (3, Side::Right),
        "=" | "|=" | "+=" | "-=" | "*=" | "/=" | "%=" | "//=" => (4, Side::Neither),
        "or" => (5, Side::Left),
        "and" => (6, Side::Left),
        "==" | "!=" | "<" | ">" | "<=" | ">=" => (7, Side::Neither),
        "+" | "-" => (8, Side::Left),
        "*" | "/" | "%" => (9, Side::Left),
        _ => return None,
    })
}

/// @param sign: an operator. @returns the operation on two values that it is, or that its assignment does.
fn operation(sign: &str) -> Option<Op> {
    Some(match sign {
        "+" | "+=" => Op::Add,
        "-" | "-=" => Op::Subtract,
        "*" | "*=" => Op::Multiply,
        "/" | "/=" => Op::Divide,
        "%" | "%=" => Op::Remainder,
        "==" => Op::Equal,
        "!=" => Op::Unequal,
        "<" => Op::Less,
        "<=" => Op::LessEqual,
        ">" => Op::Greater,
        ">=" => Op::GreaterEqual,
        _ => return None,
    })
}

/// @param sign: an operator. @param left: what stands before it. @param right: what stands behind it.
/// jq drops a `.` in a pipe, so a constant beside it stays one.
fn combine(sign: &str, left: Term, right: Term) -> Term {
    let (left, right) = (Box::new(left), Box::new(right));
    term(match (sign, operation(sign)) {
        ("|", _) if matches!((&left.kind, &right.kind), (Kind::Const(_), Kind::Input)) => return *left,
        ("|", _) if matches!((&left.kind, &right.kind), (Kind::Input, Kind::Const(_))) => return *right,
        ("|", _) => Kind::Pipe(left, right),
        (",", _) => Kind::Comma(left, right),
        ("//", _) => Kind::Otherwise(left, right),
        ("=", _) => Kind::Assign(left, right),
        ("|=", _) => Kind::Update(left, right),
        ("//=", _) => Kind::UpdateOtherwise(left, right),
        ("or", _) => Kind::Or(left, right),
        ("and", _) => Kind::And(left, right),
        ("+=" | "-=" | "*=" | "/=" | "%=", Some(op)) => Kind::UpdateWith(op, left, right),
        (_, Some(op)) => {
            if let (Kind::Const(one), Kind::Const(other)) = (&left.kind, &right.kind)
                && let Ok(value) = apply(op, one.clone(), other.clone())
            {
                return term(Kind::Const(value));
            }
            Kind::Binary(op, left, right)
        }
        _ => Kind::Input,
    })
}

impl Format {
    /// @param name: what stands behind `@`.
    pub(super) fn of(name: &str) -> Self {
        match name {
            "text" => Format::Text,
            "json" => Format::Json,
            "csv" => Format::Csv,
            "tsv" => Format::Tsv,
            "html" => Format::Html,
            "uri" => Format::Uri,
            "urid" => Format::Urid,
            "sh" => Format::Sh,
            "base64" => Format::Base64,
            "base64d" => Format::Base64d,
            _ => Format::Unknown(name.to_owned()),
        }
    }
}

impl<'a, 'b> Parser<'a, 'b> {
    /// @param source: which source it is. @param filter: text to read. @param builder: definitions so far.
    fn new(source: usize, filter: &'a str, builder: &'a mut Builder<'b>) -> Self {
        let (tokens, errors) = words(filter);
        Parser {
            source,
            filter,
            tokens,
            at: 0,
            names: Vec::new(),
            depth: 0,
            builder,
            calls: Vec::new(),
            unknown: Vec::new(),
            errors,
            recovered: false,
            nested: 0,
            folded: 0,
        }
    }

    fn peek(&self) -> &Word {
        &self.tokens[self.at].word
    }

    fn place(&self) -> usize {
        self.tokens[self.at].at
    }

    /// @returns the next word, which is then used up.
    fn take(&mut self) -> Word {
        let word = self.peek().clone();
        if self.at + 1 < self.tokens.len() {
            self.at += 1;
        }
        word
    }

    /// @param sign: a word that may come. @returns whether it did, and was used up.
    fn accept(&mut self, sign: &str) -> bool {
        let here = self.peek().is(sign);
        if here {
            self.at += 1;
        }
        here
    }

    /// @param expected: the words jq names as fitting here. @returns the error for the next word. lajush's shell is a Unix one on Windows too, so the hint always says so.
    fn unexpected<T>(&mut self, expected: &str) -> Parsed<T> {
        let expecting = if expected.is_empty() { String::new() } else { format!(", expecting {expected}") };
        let message = format!("syntax error, unexpected {}{expecting} (Unix shell quoting issues?)", self.peek().named());
        self.errors.push((self.place(), message));
        Err(Failed)
    }

    /// @param sign: the word that has to come. @param expected: the words jq names as fitting here.
    fn expect(&mut self, sign: &str, expected: &str) -> Parsed<()> {
        if self.accept(sign) { Ok(()) } else { self.unexpected_behind(expected) }
    }

    /// @param expected: the words that fit behind a term. Behind a `.`, jq names them only for a word that fits behind some term.
    fn unexpected_behind<T>(&mut self, expected: &str) -> Parsed<T> {
        let dot = self.at > 0 && self.tokens[self.at - 1].word.is(".");
        let fits = match self.peek() {
            Word::End | Word::Field(_) => true,
            Word::Sign(")" | "]" | "}" | ":" | ";" | "then" | "else" | "elif" | "end" | "as" | "catch" | "?" | "." | "[") => true,
            Word::Sign(sign) => binding(sign).is_some(),
            _ => false,
        };
        self.unexpected(if dot && !fits { "" } else { expected })
    }

    /// @param at: place. @param message: what jq adds once it has recovered from an error, if nothing around it did before.
    fn hint(&mut self, at: usize, message: &str) {
        if !self.recovered {
            self.recovered = true;
            self.errors.push((at, message.to_owned()));
        }
    }

    /// @param parsed: what stood in brackets, inside which jq recovers from errors by itself.
    fn bracketed<T>(&mut self, parsed: Parsed<T>) -> Parsed<T> {
        self.recovered |= parsed.is_err();
        parsed
    }

    /// @param name: what is bound. @param meaning: makes what it is from how many bindings stand.
    fn bind(&mut self, name: &str, meaning: fn(usize) -> Meaning) {
        self.names.push((name.to_owned(), meaning(self.depth)));
        self.depth += 1;
    }

    /// @param names: how many names to keep. @param depth: how many bindings to keep.
    fn leave(&mut self, names: usize, depth: usize) {
        self.names.truncate(names);
        self.depth = depth;
    }

    /// @param read: reads a term that stands in the one that is being read. @returns what it read.
    fn deeper<T>(&mut self, read: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<T> {
        self.nested += 1;
        let parsed = if self.nested > DEEPEST { None } else { roomy(|| read(self)) };
        self.nested -= 1;
        parsed.unwrap_or_else(|| {
            self.errors.push((self.place(), "memory exhausted".to_owned()));
            Err(Failed)
        })
    }

    /// Reads a whole filter or module. @returns the filter behind the definitions, if there is one.
    /// Behind definitions and imports jq also takes the end.
    fn top(&mut self) -> Parsed<Option<Term>> {
        while self.peek().is("def") {
            self.definition(None)?;
        }
        if matches!(self.peek(), Word::End) {
            return Ok(None);
        }
        let (start, before) = (self.at, self.errors.len());
        let read = self.expression(0);
        if read.is_err() && start > 0 && self.at == start {
            self.errors.truncate(before);
            return self.unexpected("end of file");
        }
        let body = read?;
        if matches!(self.peek(), Word::End) { Ok(Some(body)) } else { self.unexpected_behind("end of file") }
    }

    /// Reads what a filter or module says before its definitions. @returns the data of `module`, and each import as `modulemeta` shows it.
    fn header(&mut self) -> Parsed<(Val, Vec<Val>)> {
        let mut own = Val::Null;
        let mut imports = Vec::new();
        let at = self.place();
        if self.accept("module") {
            own = self.metadata(at)?;
        }
        while let Word::Sign(word @ ("import" | "include")) = *self.peek() {
            let start = self.place();
            self.at += 1;
            let at = self.place();
            if !matches!(self.peek(), Word::Quote | Word::Format(_)) {
                return self.unexpected("FORMAT or QQSTRING_START");
            }
            let name = match self.string()?.kind {
                Kind::Const(name) => name,
                _ => {
                    self.errors.push((at, "Import path must be constant".to_owned()));
                    Val::from("")
                }
            };
            let mut called = None;
            let mut data = false;
            if word == "import" {
                self.expect("as", "as")?;
                match self.peek() {
                    Word::Name(name) => called = Some(name.clone()),
                    Word::Variable(name) => (called, data) = (Some(name.clone()), true),
                    _ => return self.unexpected("IDENT or BINDING"),
                }
                self.at += 1;
            }
            let mut import = if self.accept(";") { Map::default() } else { self.metadata(start)?.into_map() };
            if let Some(called) = called {
                import.insert("as".into(), Val::from(called));
            }
            import.insert("is_data".into(), Val::Bool(data));
            import.insert("relpath".into(), name);
            imports.push(Val::from(import));
        }
        Ok((own, imports))
    }

    /// Reads the object with data on a module, and the `;` behind it. @param at: where the statement starts that has it.
    fn metadata(&mut self, at: usize) -> Parsed<Val> {
        let folded = self.folded;
        let read = self.expression(0)?;
        self.expect(";", "")?;
        let wrong = match read.kind {
            Kind::Const(value @ Val::Obj(_)) if self.folded == folded => return Ok(value),
            Kind::Const(_) if self.folded == folded => "Module metadata must be an object",
            _ => "Module metadata must be constant",
        };
        self.errors.push((at, wrong.to_owned()));
        Ok(Val::Null)
    }

    /// @param least: how tightly operators have to bind to be taken in.
    fn expression(&mut self, least: u8) -> Parsed {
        self.deeper(|this| this.operators(least))
    }

    /// Like [`Parser::expression`], which gives it room. @param least: how tightly operators have to bind to be taken in.
    fn operators(&mut self, least: u8) -> Parsed {
        let mut left = self.prefix()?;
        for _ in 0..LONGEST {
            if self.accept("?") {
                left = term(Kind::Try(Box::new(left), None));
                continue;
            }
            let Word::Sign(sign) = *self.peek() else { break };
            let Some((level, side)) = binding(sign) else { break };
            if level < least {
                break;
            }
            self.at += 1;
            if sign == "," {
                let mut terms = vec![left, self.expression(level + 1)?];
                while self.accept(",") {
                    terms.push(self.expression(level + 1)?);
                }
                left = commas(terms);
                continue;
            }
            let right = self.expression(if side == Side::Right { level } else { level + 1 })?;
            left = combine(sign, left, right);
            if side == Side::Neither
                && let Word::Sign(next) = *self.peek()
                && binding(next).is_some_and(|next| next.0 == level)
            {
                return self.unexpected("");
            }
        }
        Ok(left)
    }

    fn prefix(&mut self) -> Parsed {
        let at = self.place();
        match *self.peek() {
            Word::Sign("def") => {
                let names = self.names.len();
                self.definition(None)?;
                let body = self.expression(0);
                self.names.truncate(names);
                body
            }
            Word::Sign("-") => {
                self.at += 1;
                let of = self.expression(9)?;
                Ok(match of.kind {
                    Kind::Const(Val::Num(value)) => {
                        self.folded += 1;
                        term(Kind::Const(Val::Num(-value)))
                    }
                    kind => term(Kind::Negate(boxed(kind))),
                })
            }
            Word::Sign("try") => {
                self.at += 1;
                let body = Box::new(self.deeper(Self::prefix)?);
                if !self.accept("catch") {
                    return Ok(term(Kind::Try(body, None)));
                }
                match self.deeper(Self::prefix) {
                    Ok(handler) => Ok(term(Kind::Try(body, Some(Box::new(handler))))),
                    Err(failed) => {
                        self.hint(at, "Possibly unterminated 'try' statement");
                        Err(failed)
                    }
                }
            }
            Word::Sign("label") => {
                self.at += 1;
                let Word::Variable(name) = self.take_variable()? else { return Err(Failed) };
                self.expect("|", "'|'")?;
                self.bind(&name, Meaning::Label);
                let body = self.expression(0);
                self.leave(self.names.len() - 1, self.depth - 1);
                Ok(term(Kind::Label(Box::new(body?))))
            }
            _ => {
                let of = self.postfix()?;
                if !self.accept("as") {
                    return Ok(of);
                }
                let (names, depth) = (self.names.len(), self.depth);
                let patterns = self.patterns()?;
                self.expect("|", "'|'")?;
                let body = self.expression(0);
                self.leave(names, depth);
                Ok(term(Kind::Bind(Box::new(of), patterns, Box::new(body?))))
            }
        }
    }

    /// @returns the variable that has to come here.
    fn take_variable(&mut self) -> Parsed<Word> {
        if matches!(self.peek(), Word::Variable(_)) { Ok(self.take()) } else { self.unexpected("BINDING") }
    }

    /// @param id: where its place among the definitions is, if it has one. Reads a `def` and puts its name in scope.
    fn definition(&mut self, id: Option<usize>) -> Parsed<()> {
        self.at += 1;
        if !matches!(self.peek(), Word::Name(_)) {
            return self.unexpected("IDENT");
        }
        let Word::Name(name) = self.take() else { return Err(Failed) };
        let mut parameters = Vec::new();
        if self.accept("(") {
            loop {
                match self.peek() {
                    Word::Name(name) => parameters.push((name.clone(), false)),
                    Word::Variable(name) => parameters.push((name.clone(), true)),
                    _ => return self.unexpected("IDENT or BINDING"),
                }
                self.at += 1;
                if !self.accept(";") {
                    break;
                }
            }
            self.expect(")", "';' or ')'")?;
            self.expect(":", "':'")?;
        } else {
            self.expect(":", "'(' or ':'")?;
        }
        let id = id.unwrap_or_else(|| {
            self.builder.definitions.push(None);
            self.builder.definitions.len() - 1
        });
        let depth = self.depth;
        self.names.push((name, Meaning::Definition { arity: parameters.len(), id, depth }));
        let names = self.names.len();
        for (name, _) in &parameters {
            self.bind(name, Meaning::Parameter);
        }
        for (name, variable) in &parameters {
            if *variable {
                self.bind(name, Meaning::Variable);
            }
        }
        let calls = std::mem::take(&mut self.calls);
        let unknown = std::mem::take(&mut self.unknown);
        let body = self.expression(0).and_then(|body| self.expect(";", "").map(|()| body));
        self.leave(names, depth);
        let calls = std::mem::replace(&mut self.calls, calls);
        let unknown = std::mem::replace(&mut self.unknown, unknown);
        let parameters = parameters.into_iter().map(|parameter| parameter.1).collect();
        self.builder.definitions[id] = Some(Definition { parameters, body: body?, calls, unknown });
        Ok(())
    }

    /// Reads what `as` takes apart, and binds its variables.
    fn patterns(&mut self) -> Parsed<Patterns> {
        let mut variables: Vec<String> = Vec::new();
        let mut list = vec![self.pattern(&mut variables)?];
        while self.accept("?//") {
            list.push(self.pattern(&mut variables)?);
        }
        for name in &variables {
            self.bind(name, Meaning::Variable);
        }
        Ok(Patterns { list, count: variables.len() })
    }

    /// @param variables: names met so far.
    fn pattern(&mut self, variables: &mut Vec<String>) -> Parsed<Pattern> {
        // @param name: a variable. @param variables: names met so far.
        let variable = |name: String, variables: &mut Vec<String>| {
            variables.iter().position(|known| *known == name).unwrap_or_else(|| {
                variables.push(name);
                variables.len() - 1
            })
        };
        if self.accept("[") {
            let mut items = vec![self.pattern(variables)?];
            while self.accept(",") {
                items.push(self.pattern(variables)?);
            }
            self.expect("]", "',' or ']'")?;
            return Ok(Pattern::Array(items));
        }
        if !self.accept("{") {
            let Ok(Word::Variable(name)) =
                (if matches!(self.peek(), Word::Variable(_)) { Ok(self.take()) } else { self.unexpected::<Word>("BINDING or '[' or '{'") })
            else {
                return Err(Failed);
            };
            return Ok(Pattern::Variable(variable(name, variables)));
        }
        let mut pairs = Vec::new();
        loop {
            let at = self.place();
            let mut whole = None;
            let key = match self.peek() {
                Word::Variable(name) => {
                    let name = name.clone();
                    self.at += 1;
                    let key = term(Kind::Const(Val::from(name.as_str())));
                    whole = Some(variable(name, variables));
                    key
                }
                Word::Quote | Word::Format(_) => self.string()?,
                Word::Sign("(") => self.bracketed_key(at)?,
                Word::Name(name) => {
                    let key = term(Kind::Const(Val::from(name.as_str())));
                    self.at += 1;
                    key
                }
                Word::Sign(name) if name.len() > 1 && name.as_bytes()[0].is_ascii_alphabetic() => {
                    let key = term(Kind::Const(Val::from(*name)));
                    self.at += 1;
                    key
                }
                _ => return self.unexpected(""),
            };
            let inner = if whole.is_none() || self.peek().is(":") {
                self.expect(":", "':'")?;
                Some(self.pattern(variables)?)
            } else {
                None
            };
            pairs.push((key, whole, inner));
            if !self.accept(",") {
                break;
            }
        }
        self.expect("}", "',' or '}'")?;
        Ok(Pattern::Object(pairs))
    }

    /// Reads a key in brackets; jq says at once that a constant can be none.
    /// @param at: where it stands.
    fn bracketed_key(&mut self, at: usize) -> Parsed {
        self.at += 1;
        let folded = self.folded;
        let key = self.expression(0).and_then(|key| self.expect(")", "").map(|()| key));
        let key = self.bracketed(key)?;
        if let Kind::Const(value) = &key.kind
            && value.text().is_none()
            && self.folded == folded
        {
            self.errors.push((at, format!("Cannot use {} as object key", value.named())));
        }
        Ok(key)
    }

    /// Reads a term and what is looked up in it.
    fn postfix(&mut self) -> Parsed {
        let mut of = self.primary()?;
        loop {
            match self.peek() {
                Word::Field(name) => {
                    let key = term(Kind::Const(Val::from(name.as_str())));
                    self.at += 1;
                    of = self.index(of, key);
                }
                Word::Sign("[") => of = self.subscript(of, true)?,
                Word::Sign(".") => {
                    self.at += 1;
                    match self.peek() {
                        Word::Quote | Word::Format(_) => {
                            let key = self.string()?;
                            of = self.index(of, key);
                        }
                        Word::Sign("[") => of = self.subscript(of, false)?,
                        _ => return self.unexpected("FORMAT or QQSTRING_START or '['"),
                    }
                }
                _ => return Ok(of),
            }
        }
    }

    /// @param of: value to look into. @param key: index; a `?` may follow.
    fn index(&mut self, of: Term, key: Term) -> Term {
        let optional = self.accept("?");
        term(Kind::Index(Box::new(of), Box::new(key), optional))
    }

    /// @param of: value to look into. @param slices: whether `[from:to]` may come. @returns the lookup in brackets here.
    fn subscript(&mut self, of: Term, slices: bool) -> Parsed {
        self.at += 1;
        let inner = self.subscript_inner(slices);
        let (from, to, slice) = self.bracketed(inner)?;
        let optional = self.accept("?");
        let of = Box::new(of);
        Ok(term(match (from, to, slice) {
            (from, to, true) => Kind::Slice(of, from.map(Box::new), to.map(Box::new), optional),
            (Some(key), ..) => Kind::Index(of, Box::new(key), optional),
            (None, ..) => Kind::Each(of, optional),
        }))
    }

    /// @param slices: whether `from:to` may come. @returns what stands in the brackets, and whether it was a slice.
    fn subscript_inner(&mut self, slices: bool) -> Parsed<(Option<Term>, Option<Term>, bool)> {
        if self.accept("]") {
            return Ok((None, None, false));
        }
        if slices && self.accept(":") {
            let to = self.expression(0)?;
            self.expect("]", "")?;
            return Ok((None, Some(to), true));
        }
        let from = self.expression(0)?;
        if !slices || !self.accept(":") {
            self.expect("]", "")?;
            return Ok((Some(from), None, false));
        }
        let to = if self.peek().is("]") { None } else { Some(self.expression(0)?) };
        self.expect("]", "")?;
        Ok((Some(from), to, true))
    }

    /// Reads a string with its format.
    fn string(&mut self) -> Parsed {
        let mut shape = Format::Text;
        if let Word::Format(name) = self.peek() {
            shape = Format::of(name);
            self.at += 1;
        }
        if !matches!(self.peek(), Word::Quote) {
            return self.unexpected("QQSTRING_START");
        }
        self.at += 1;
        let mut parts: Vec<Term> = Vec::new();
        let mut plain = Val::from("");
        let mut fixed = true;
        loop {
            match self.peek() {
                Word::Text(text) => {
                    let text = text.clone();
                    self.at += 1;
                    plain = apply(Op::Add, plain, text).unwrap_or_default();
                }
                Word::Open => {
                    self.at += 1;
                    fixed = false;
                    parts.push(term(Kind::Const(std::mem::replace(&mut plain, Val::from("")))));
                    parts.push(self.expression(0)?);
                    if !matches!(self.peek(), Word::Close) {
                        return self.unexpected("");
                    }
                    self.at += 1;
                }
                Word::Unquote => {
                    self.at += 1;
                    if fixed {
                        return Ok(term(Kind::Const(plain)));
                    }
                    parts.push(term(Kind::Const(plain)));
                    return Ok(term(Kind::Text(shape, parts)));
                }
                _ => return self.unexpected("QQSTRING_TEXT or QQSTRING_INTERP_START or QQSTRING_END"),
            }
        }
    }

    fn primary(&mut self) -> Parsed {
        let at = self.place();
        match self.peek() {
            Word::Quote => return self.string(),
            Word::Format(name) => {
                if matches!(self.tokens[self.at + 1].word, Word::Quote) {
                    return self.string();
                }
                let shape = Format::of(name);
                self.at += 1;
                return Ok(term(Kind::Format(shape)));
            }
            Word::Literal(_) | Word::Field(_) | Word::Variable(_) | Word::Name(_) | Word::Sign(_) => {}
            _ => return self.unexpected(if self.at == 0 { "end of file" } else { "" }),
        }
        match self.take() {
            Word::Literal(value) => Ok(term(Kind::Const(value))),
            Word::Field(name) => Ok(self.index(term(Kind::Input), term(Kind::Const(Val::from(name))))),
            Word::Variable(name) => Ok(self.variable(&name, at)),
            Word::Name(name) => self.call(&name, at),
            Word::Sign(".") => match self.peek() {
                Word::Quote | Word::Format(_) => {
                    let key = self.string()?;
                    Ok(self.index(term(Kind::Input), key))
                }
                Word::Name(_) | Word::Invalid | Word::Literal(_) => {
                    if matches!(self.peek(), Word::Name(_)) {
                        self.at += 1;
                    }
                    let failed = self.unexpected("");
                    self.hint(at, "try .[\"field\"] instead of .field for unusually named fields");
                    failed
                }
                _ => Ok(term(Kind::Input)),
            },
            Word::Sign("..") => Ok(term(Kind::Special(Special::Recurse, Vec::new()))),
            Word::Sign("$__loc__") => {
                let line = self.filter[..at].matches('\n').count() + 1;
                Ok(term(Kind::Const(object([("file", Val::from("<top-level>")), ("line", Val::from(line))]))))
            }
            Word::Sign("break") => {
                if !matches!(self.peek(), Word::Variable(_)) {
                    let failed = self.unexpected("BINDING");
                    self.hint(at, "break requires a label to break to");
                    return failed;
                }
                let Word::Variable(name) = self.take() else { return Err(Failed) };
                let label = self.names.iter().rev().find_map(|known| match known.1 {
                    Meaning::Label(slot) if known.0 == name => Some(slot),
                    _ => None,
                });
                if label.is_none() {
                    self.unknown.push((self.source, at, format!("$*label-{name} is not defined")));
                }
                Ok(term(Kind::Break(label.map_or(0, |slot| self.depth - slot - 1))))
            }
            Word::Sign("(") => {
                let inner = self.expression(0).and_then(|inner| self.expect(")", "").map(|()| inner));
                self.bracketed(inner)
            }
            Word::Sign("[") => {
                if self.accept("]") {
                    return Ok(term(Kind::Const(Val::from(Vec::new()))));
                }
                let inner = self.expression(0).and_then(|inner| self.expect("]", "").map(|()| inner));
                let inner = self.bracketed(inner)?;
                let mut values = Vec::new();
                Ok(term(if constants(&inner, &mut values) { Kind::Const(Val::from(values)) } else { Kind::Array(Box::new(inner)) }))
            }
            Word::Sign("{") => {
                let inner = self.object();
                self.bracketed(inner)
            }
            Word::Sign("if") => self.deeper(|this| this.condition(at)),
            Word::Sign(sign @ ("reduce" | "foreach")) => {
                let source = Box::new(self.postfix()?);
                self.expect("as", "FIELD or as or '.' or '['")?;
                let (names, depth) = (self.names.len(), self.depth);
                let patterns = self.patterns()?;
                let bound = (std::mem::take(&mut self.depth), self.names.split_off(names));
                self.depth = depth;
                self.expect("(", "'('")?;
                let start = Box::new(self.expression(0)?);
                self.expect(";", "")?;
                self.depth = bound.0;
                self.names.extend(bound.1);
                let update = Box::new(self.expression(0)?);
                let extract = if sign == "foreach" && self.accept(";") { Some(Box::new(self.expression(0)?)) } else { None };
                self.expect(")", "")?;
                self.leave(names, depth);
                Ok(term(if sign == "reduce" {
                    Kind::Reduce(source, patterns, start, update)
                } else {
                    Kind::Foreach(source, patterns, start, update, extract)
                }))
            }
            _ => {
                self.at -= 1;
                if self.accept("$") {
                    return self.unexpected("'$'");
                }
                self.unexpected(if self.at == 0 { "end of file" } else { "" })
            }
        }
    }

    /// @param at: where the `if` or `elif` stands, which was used up.
    fn condition(&mut self, at: usize) -> Parsed {
        let condition = Box::new(self.expression(0)?);
        self.expect("then", "")?;
        let rest = self.branches(at);
        let (then, otherwise) = match rest {
            Ok(rest) => rest,
            Err(failed) => {
                self.hint(at, "Possibly unterminated 'if' statement");
                return Err(failed);
            }
        };
        Ok(term(Kind::If(condition, Box::new(then), otherwise.map(Box::new))))
    }

    /// @param at: where the `if` stands. @returns what stands behind `then` and behind `else`.
    fn branches(&mut self, at: usize) -> Parsed<(Term, Option<Term>)> {
        let then = self.expression(0)?;
        if self.accept("elif") {
            return Ok((then, Some(self.deeper(|this| this.condition(at))?)));
        }
        let otherwise = if self.accept("else") { Some(self.expression(0)?) } else { None };
        self.expect("end", "")?;
        Ok((then, otherwise))
    }

    /// @returns the object whose `{` was used up.
    fn object(&mut self) -> Parsed {
        let mut pairs: Vec<(Term, Option<Term>)> = Vec::new();
        while !self.peek().is("}") {
            let at = self.place();
            let mut needs_value = false;
            let mut value = None;
            let key = match self.peek() {
                Word::Name(name) => {
                    let key = term(Kind::Const(Val::from(name.as_str())));
                    self.at += 1;
                    key
                }
                Word::Quote | Word::Format(_) => self.string()?,
                Word::Variable(name) => {
                    let name = name.clone();
                    self.at += 1;
                    if self.peek().is(":") {
                        self.variable(&name, at)
                    } else {
                        value = Some(self.variable(&name, at));
                        term(Kind::Const(Val::from(name)))
                    }
                }
                Word::Sign("$__loc__") => {
                    value = Some(self.primary()?);
                    term(Kind::Const(Val::from("__loc__")))
                }
                Word::Sign("(") => {
                    let key = self.bracketed_key(at)?;
                    needs_value = true;
                    key
                }
                Word::Sign(name) if name.as_bytes()[0].is_ascii_alphabetic() => {
                    let key = term(Kind::Const(Val::from(*name)));
                    self.at += 1;
                    key
                }
                _ => {
                    let failed = self.unexpected("");
                    if self.tokens[self.at..].iter().any(|token| token.word.is(":")) {
                        self.hint(at, "May need parentheses around object key expression");
                    }
                    return failed;
                }
            };
            if value.is_none() && (needs_value || self.peek().is(":")) {
                self.expect(":", "':'")?;
                value = Some(self.object_value()?);
            }
            pairs.push((key, value));
            if !self.accept(",") {
                break;
            }
        }
        self.expect("}", "'}'")?;
        let mut map = Map::default();
        for (key, value) in &pairs {
            match (&key.kind, value) {
                (Kind::Const(Val::Str(key)), Some(Term { kind: Kind::Const(value), .. })) => map.insert(key.clone(), value.clone()),
                _ => return Ok(term(Kind::Object(pairs))),
            }
        }
        Ok(term(Kind::Const(Val::from(map))))
    }

    /// @returns a value in an object, where no operator but `|` may stand.
    fn object_value(&mut self) -> Parsed {
        let value = if self.accept("-") { term(Kind::Negate(Box::new(self.object_negated()?))) } else { self.postfix()? };
        if self.accept("|") {
            let next = self.deeper(Self::object_value)?;
            return Ok(combine("|", value, next));
        }
        Ok(value)
    }

    /// @returns what stands behind a `-` in an object.
    fn object_negated(&mut self) -> Parsed {
        if self.accept("-") { Ok(term(Kind::Negate(Box::new(self.deeper(Self::object_negated)?)))) } else { self.postfix() }
    }

    /// @param name: variable without its `$`. @param at: where it stands.
    fn variable(&mut self, name: &str, at: usize) -> Term {
        let slot = self.names.iter().rev().find_map(|known| match known.1 {
            Meaning::Variable(slot) if known.0 == name => Some(slot),
            _ => None,
        });
        if let Some(slot) = slot {
            return term(Kind::Variable(self.depth - slot - 1));
        }
        let data = self.names.iter().rev().find_map(|known| match &known.1 {
            Meaning::Data(value) if known.0 == name => Some(value.clone()),
            _ => None,
        });
        if let Some(value) = data {
            self.folded += 1;
            return term(Kind::Const(value));
        }
        if let Some(global) = self.builder.globals.iter().rev().find(|global| global.0 == name) {
            self.folded += 1;
            return term(Kind::Const(global.1.clone()));
        }
        if name == "ENV" {
            return term(Kind::Special(Special::Environment, Vec::new()));
        }
        self.unknown.push((self.source, at, format!("${name} is not defined")));
        term(Kind::Input)
    }

    /// @param name: a function, already used up. @param at: where it stands.
    fn call(&mut self, name: &str, at: usize) -> Parsed {
        let mut arguments = Vec::new();
        if self.accept("(") {
            let read = self.arguments(&mut arguments);
            self.bracketed(read)?;
        }
        let arity = arguments.len();
        let meaning = self.names.iter().rev().find(|known| {
            known.0 == name
                && match known.1 {
                    Meaning::Parameter(_) => arity == 0,
                    Meaning::Definition { arity: wanted, .. } => arity == wanted,
                    _ => false,
                }
        });
        match meaning.map(|known| &known.1) {
            Some(Meaning::Parameter(slot)) => return Ok(term(Kind::Parameter(self.depth - slot - 1))),
            Some(&Meaning::Definition { id, depth, .. }) => {
                self.calls.push(id);
                return Ok(term(Kind::Call(id, if depth == 0 { usize::MAX } else { self.depth - depth }, arguments)));
            }
            _ => {}
        }
        match (name, arity) {
            ("null", 0) => return Ok(term(Kind::Const(Val::Null))),
            ("true", 0) => return Ok(term(Kind::Const(Val::Bool(true)))),
            ("false", 0) => return Ok(term(Kind::Const(Val::Bool(false)))),
            _ => {}
        }
        let arguments = match written(name, arguments) {
            Ok(kind) => return Ok(term(kind)),
            Err(arguments) => arguments,
        };
        if let Some(function) = functions::function(name, arity) {
            return Ok(term(Kind::Function(function, arguments)));
        }
        if let Some(special) = functions::special(name, arity) {
            return Ok(term(Kind::Special(special, arguments)));
        }
        let Some((name, source)) = functions::library(name, arity) else {
            self.unknown.push((self.source, at, format!("{name}/{arity} is not defined")));
            return Ok(term(Kind::Input));
        };
        let builder = &mut *self.builder;
        let id = *builder.library.entry((name, arity)).or_insert_with(|| {
            builder.definitions.push(None);
            builder.waiting.push((builder.definitions.len() - 1, source));
            builder.definitions.len() - 1
        });
        self.calls.push(id);
        Ok(term(Kind::Call(id, usize::MAX, arguments)))
    }

    /// @param arguments: where to put them.
    fn arguments(&mut self, arguments: &mut Vec<Term>) -> Parsed<()> {
        loop {
            arguments.push(self.expression(0)?);
            if !self.accept(";") {
                return self.expect(")", "';' or ')'");
            }
        }
    }
}

/// @param name: a function. @param arguments: what it is called with. @returns what jq defines it as, or the arguments again.
fn written(name: &str, arguments: Vec<Term>) -> Result<Kind, Vec<Term>> {
    // @param name: what the string says.
    let text = |name: &str| boxed(Kind::Const(Val::from(name)));
    let each = || boxed(Kind::Each(boxed(Kind::Input), false));
    // @param name: a function without arguments.
    let plain = |name: &str| {
        functions::function(name, 0).map_or_else(|| boxed(Kind::Input), |function| boxed(Kind::Function(function, Vec::new())))
    };
    // @param op: how to compare the type of the input. @param kind: name of a type.
    let typed = |op: Op, kind: &str| Kind::Binary(op, plain("type"), text(kind));
    // @param pattern: a pattern. @param flags: how to read it. @param mode: whether only to tell if there is a match.
    let find = |pattern: Term, flags: Term, mode: bool| {
        let mode = term(Kind::Const(Val::Bool(mode)));
        Kind::Special(Special::Match, vec![pattern, flags, mode])
    };
    let null = || term(Kind::Const(Val::Null));
    let mut arguments = arguments.into_iter();
    Ok(match (name, arguments.next(), arguments.next()) {
        ("map", Some(change), None) => Kind::Array(boxed(Kind::Pipe(each(), Box::new(change)))),
        ("map_values", Some(change), None) => Kind::Update(each(), Box::new(change)),
        ("select", Some(condition), None) => select(condition.kind),
        ("with_entries", Some(change), None) => {
            let entries = Kind::Array(boxed(Kind::Pipe(each(), Box::new(change))));
            Kind::Pipe(plain("to_entries"), boxed(Kind::Pipe(boxed(entries), plain("from_entries"))))
        }
        ("error", Some(message), None) => Kind::Pipe(Box::new(message), plain("error")),
        ("halt_error", None, _) => Kind::Special(Special::Halt, vec![term(Kind::Const(Val::Num(5.0)))]),
        ("unique", None, _) => Kind::Special(Special::UniqueBy, vec![term(Kind::Input)]),
        ("first", None, _) => Kind::Index(boxed(Kind::Input), boxed(Kind::Const(Val::Num(0.0))), false),
        ("last", None, _) => Kind::Index(boxed(Kind::Input), boxed(Kind::Const(Val::Num(-1.0))), false),
        ("nth", Some(place), None) => Kind::Index(boxed(Kind::Input), Box::new(place), false),
        ("any", None, _) => Kind::Special(Special::Any, vec![*each(), term(Kind::Input)]),
        ("any", Some(condition), None) => Kind::Special(Special::Any, vec![*each(), condition]),
        ("all", None, _) => Kind::Special(Special::All, vec![*each(), term(Kind::Input)]),
        ("all", Some(condition), None) => Kind::Special(Special::All, vec![*each(), condition]),
        ("values", None, _) => select(Kind::Binary(Op::Unequal, boxed(Kind::Input), Box::new(null()))),
        ("nulls", None, _) => select(Kind::Binary(Op::Equal, boxed(Kind::Input), Box::new(null()))),
        ("booleans", None, _) => select(typed(Op::Equal, "boolean")),
        ("numbers", None, _) => select(typed(Op::Equal, "number")),
        ("strings", None, _) => select(typed(Op::Equal, "string")),
        ("arrays", None, _) => select(typed(Op::Equal, "array")),
        ("objects", None, _) => select(typed(Op::Equal, "object")),
        ("iterables", None, _) => select(Kind::Or(boxed(typed(Op::Equal, "array")), boxed(typed(Op::Equal, "object")))),
        ("scalars", None, _) => select(Kind::And(boxed(typed(Op::Unequal, "array")), boxed(typed(Op::Unequal, "object")))),
        ("normals", None, _) => select(plain("isnormal").kind),
        ("finites", None, _) => select(plain("isfinite").kind),
        ("test", Some(pattern @ Term { kind: Kind::Const(Val::Str(_)), .. }), None) => find(pattern, null(), true),
        ("test", Some(pattern), Some(flags)) => find(pattern, flags, true),
        ("match", Some(pattern @ Term { kind: Kind::Const(Val::Str(_)), .. }), None) => {
            Kind::Each(boxed(find(pattern, null(), false)), false)
        }
        ("match", Some(pattern), Some(flags)) => Kind::Each(boxed(find(pattern, flags, false)), false),
        (name, one, two) => {
            let sign = match name {
                "_plus" => "+",
                "_minus" => "-",
                "_multiply" => "*",
                "_divide" => "/",
                "_mod" => "%",
                "_equal" => "==",
                "_notequal" => "!=",
                "_less" => "<",
                "_greater" => ">",
                "_lesseq" => "<=",
                "_greatereq" => ">=",
                "_modify" => "|=",
                "_assign" => "=",
                _ => "",
            };
            match (sign, one, two) {
                ("", one, two) => return Err(one.into_iter().chain(two).chain(arguments).collect()),
                (sign, Some(one), Some(two)) => combine(sign, one, two).kind,
                (_, one, two) => return Err(one.into_iter().chain(two).collect()),
            }
        }
    })
}

impl Builder<'_> {
    /// @param globals: variables from the command line. @param shelf: where modules are.
    fn new<'a>(globals: &'a [(String, Val)], shelf: &'a Shelf<'a>) -> Builder<'a> {
        Builder {
            definitions: vec![None],
            library: HashMap::new(),
            waiting: Vec::new(),
            globals,
            shelf,
            sources: Vec::new(),
            modules: Vec::new(),
            open: Vec::new(),
            faults: Vec::new(),
        }
    }

    /// @param imports: what a source imports, as [`Parser::header`] gives it. @param origin: the folder the source is in.
    /// @returns the names that brings, and how many errors jq counts. The last import comes first, as jq looks there first.
    fn import(&mut self, imports: &[Val], origin: &str) -> (Names, usize) {
        let mut groups = Vec::new();
        let mut count = 0;
        for import in imports.iter().rev() {
            // @param name: a key of the import.
            let holds = |name: &str| matches!(part(import, name), Some(Val::Bool(true)));
            let (data, optional) = (holds("is_data"), holds("optional"));
            let called = part(import, "as").and_then(Val::text);
            let name = part(import, "relpath").and_then(Val::text).unwrap_or_default();
            let path = match self.shelf.find(name, part(import, "search"), if data { ".json" } else { ".jq" }, Some(origin)) {
                Ok(path) => path,
                Err(_) if optional => continue,
                Err(message) => {
                    self.faults.push(format!("jq: error: {message}\n"));
                    return (Vec::new(), 1);
                }
            };
            if data {
                let read = if holds("raw") { modules::text(&path).map(Val::from) } else { modules::data(&path) };
                match (read, called) {
                    (Ok(value), Some(called)) => {
                        groups.push(vec![
                            (format!("{called}::{called}"), Meaning::Data(value.clone())),
                            (called.to_owned(), Meaning::Data(value)),
                        ]);
                    }
                    (Err(message), _) if !optional => {
                        count += 1;
                        self.faults.push(format!("jq: error loading data file {path}: {message}\n"));
                    }
                    _ => {}
                }
                continue;
            }
            let (mut names, errors) = self.module(path, optional);
            count += errors;
            if let Some(called) = called {
                for name in &mut names {
                    name.0 = format!("{called}::{}", name.0);
                }
            }
            groups.push(names);
        }
        (groups.into_iter().rev().flatten().collect(), count)
    }

    /// @param path: file of a module. @param optional: whether it is no error that it cannot be read. @returns its definitions, and how many errors jq counts.
    /// Errors of its own hide those of what it imports, which jq reads after it. For one that imports itself jq runs out of memory.
    fn module(&mut self, path: String, optional: bool) -> (Names, usize) {
        if let Some(module) = self.modules.iter().find(|module| module.0 == path) {
            return (module.1.clone(), 0);
        }
        if self.open.contains(&path) {
            self.faults.push(format!("jq: error: module {path} imports itself\n"));
            return (Vec::new(), 1);
        }
        let text: Rc<str> = match modules::text(&path) {
            Ok(text) => text.into(),
            Err(_) if optional => return (Vec::new(), 0),
            Err(message) => {
                self.faults.push(format!("jq: error loading data file {path}: {message}\n"));
                return (Vec::new(), 1);
            }
        };
        self.sources.push((path.clone(), text.clone()));
        self.open.push(path.clone());
        let faults = self.faults.len();
        let mut parser = Parser::new(self.sources.len() - 1, &text, self);
        let mut count = 0;
        let mut imported = 0;
        let read = parser.header().and_then(|(_, imports)| {
            (parser.names, count) = parser.builder.import(&imports, modules::parent(&path));
            imported = parser.names.len();
            parser.top()
        });
        let Parser { errors, mut names, .. } = parser;
        self.open.pop();
        if let Some(messages) = refused(&path, &text, &read.map(|body| body.is_some()), errors) {
            self.faults.truncate(faults);
            count = messages.len();
            self.faults.extend(messages);
            return (Vec::new(), count);
        }
        let names = names.split_off(imported);
        self.modules.push((path, names.clone()));
        (names, count)
    }
}

/// @param path: file of a module. @param text: what it holds. @param read: whether a filter stands behind its definitions.
/// @param errors: what was wrong in it. @returns jq's messages, if it is no module.
fn refused(path: &str, text: &str, read: &Parsed<bool>, errors: Vec<(usize, String)>) -> Option<Vec<String>> {
    if !errors.is_empty() {
        return Some(reports(path, text, errors));
    }
    let message = "jq: error: jq: error: library should only have function definitions, not a main expression\n<unknown location>";
    matches!(read, Ok(true)).then(|| vec![message.to_owned()])
}

/// @param name: how jq names a source. @param text: what it holds. @param errors: what was wrong in it. @returns jq's messages, hints last.
fn reports(name: &str, text: &str, mut errors: Vec<(usize, String)>) -> Vec<String> {
    errors.sort_by_key(|error| ["Possibly", "try .[", "May need", "break requires"].iter().any(|hint| error.1.contains(hint)));
    let mut messages = Vec::with_capacity(errors.len());
    for (at, message) in &errors {
        messages.push(report(name, text, *at, message));
    }
    messages
}

/// @param name: how jq names a source. @param filter: what it holds. @param at: a place in it. @param message: what is wrong there. @returns it as jq reports it.
fn report(name: &str, filter: &str, at: usize, message: &str) -> String {
    let start = filter[..at].rfind('\n').map_or(0, |end| end + 1);
    let line = filter[start..].split('\n').next().unwrap_or("");
    format!("jq: error: {message} at {name}, line {}:\n{line}{}", filter[..start].matches('\n').count() + 1, " ".repeat(at - start))
}

/// How jq names the filter itself in messages.
const TOP: &str = "<top-level>";

/// @param name: a module, as `import` names it. @param shelf: where modules are.
/// @returns what `modulemeta` tells of it or why it is not found, and jq's messages for what is wrong in it.
pub(super) fn module(name: &str, shelf: &Shelf) -> (Result<Val, String>, Vec<String>) {
    let path = match shelf.find(name, None, ".jq", None) {
        Ok(path) => path,
        Err(message) => return (Err(message), Vec::new()),
    };
    let Ok(text) = modules::text(&path) else { return (Ok(Val::Null), Vec::new()) };
    let mut builder = Builder::new(&[], shelf);
    let mut parser = Parser::new(0, &text, &mut builder);
    let mut header = (Val::Null, Vec::new());
    let read = parser.header().and_then(|read| {
        header = read;
        parser.top()
    });
    let Parser { errors, names, .. } = parser;
    if let Some(messages) = refused(&path, &text, &read.map(|body| body.is_some()), errors) {
        return (Ok(Val::Null), messages);
    }
    let mut own = header.0.into_map();
    let mut definitions: Vec<Val> = Vec::new();
    for (name, meaning) in names {
        if let Meaning::Definition { arity, .. } = meaning {
            let name = Val::from(format!("{name}/{arity}"));
            if !definitions.iter().any(|known| known.text() == name.text()) {
                definitions.push(name);
            }
        }
    }
    own.insert("deps".into(), Val::from(header.1));
    own.insert("defs".into(), Val::from(definitions));
    (Ok(Val::from(own)), Vec::new())
}

/// @param filter: a filter. @param globals: variables from the command line. @param shelf: where modules are.
/// @returns the program, or jq's messages and how many errors it counts. The file `.jq` in the home folder is read like a module without a name.
pub(super) fn program(filter: &str, globals: &[(String, Val)], shelf: &Shelf) -> Result<Program, (Vec<String>, usize)> {
    let mut builder = Builder::new(globals, shelf);
    builder.sources.push((TOP.to_owned(), filter.into()));
    let mut parser = Parser::new(0, filter, &mut builder);
    let mut count = 0;
    let read = parser.header().and_then(|(_, mut imports)| {
        if let Some(home) = &shelf.home {
            let own = [("optional", Val::Bool(true)), ("search", Val::from(home.as_str())), ("relpath", Val::from(""))];
            imports.insert(0, object(own));
        }
        (parser.names, count) = parser.builder.import(&imports, &shelf.origin);
        parser.top()
    });
    let Parser { errors, calls, unknown, .. } = parser;
    if !errors.is_empty() {
        let messages = reports(TOP, filter, errors);
        let count = messages.len();
        return Err((messages, count));
    }
    let Ok(Some(body)) = read else {
        return Err((vec!["jq: error: Top-level program not given (try \".\")".to_owned()], 1));
    };
    if count > 0 {
        return Err((builder.faults, count));
    }
    builder.definitions[0] = Some(Definition { parameters: Vec::new(), body, calls, unknown });
    while let Some((id, source)) = builder.waiting.pop() {
        let mut parser = Parser::new(0, source, &mut builder);
        let _ = parser.definition(Some(id));
    }
    let mut reached = vec![false; builder.definitions.len()];
    let mut next = vec![0];
    let mut unknown = Vec::new();
    while let Some(id) = next.pop() {
        if !std::mem::replace(&mut reached[id], true)
            && let Some(definition) = &builder.definitions[id]
        {
            next.extend(&definition.calls);
            unknown.extend(definition.unknown.iter().cloned());
        }
    }
    if !unknown.is_empty() {
        unknown.sort_by_key(|error| (std::cmp::Reverse(error.0), error.1));
        let mut messages = Vec::new();
        for (source, at, message) in &unknown {
            let (name, text) = &builder.sources[*source];
            messages.push(report(name, text, *at, message));
        }
        let count = messages.len();
        return Err((messages, count));
    }
    // @param definition: one that was read, or a hole that nothing calls.
    let filled = |definition: Option<Definition>| {
        definition.unwrap_or_else(|| Definition { parameters: Vec::new(), body: term(Kind::Input), calls: Vec::new(), unknown: Vec::new() })
    };
    let mut definitions: Vec<Definition> = builder.definitions.into_iter().map(filled).collect();
    let apart = settle(&mut definitions);
    Ok(Program { definitions, apart })
}
