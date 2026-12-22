//! jq's regular expressions: Oniguruma's Perl syntax, put into the words of the `fancy-regex` crate.

use std::cell::{OnceCell, RefCell};
use std::fmt::Write as _;
use std::rc::Rc;

use fancy_regex::{Captures, CompileError, Error, Regex, RegexBuilder, RegexInput, RuntimeError};

use super::shape::{self, Behind, Shape};
use super::value::{Res, Val, fault, object};

/// The largest count Oniguruma takes in `{n,m}`.
const MOST: usize = 100_000;
/// `\Y`: a place within what the reader takes for one character, by the rules GB3 to GB13 of Unicode's Annex 29.
const WITHIN: &str = concat!(
    r"(?:(?<=\r)(?=\n)|(?<=[^\p{gcb=Control}\r\n])(?=[^\p{gcb=Control}\r\n])(?:(?=[\p{gcb=Extend}\p{gcb=ZWJ}\p{gcb=SpacingMark}])",
    r"|(?<=\p{gcb=Prepend})|(?<=\p{gcb=L})(?=[\p{gcb=L}\p{gcb=V}\p{gcb=LV}\p{gcb=LVT}])|(?<=[\p{gcb=LV}\p{gcb=V}])(?=[\p{gcb=V}\p{gcb=T}])",
    r"|(?<=[\p{gcb=LVT}\p{gcb=T}])(?=\p{gcb=T})|(?=\p{Extended_Pictographic})(?<=\p{Extended_Pictographic}\p{gcb=Extend}*\p{gcb=ZWJ})",
    r"|(?=\p{gcb=RI})(?<=(?:\A|[^\p{gcb=RI}])(?:\p{gcb=RI}\p{gcb=RI})*\p{gcb=RI})))",
);
/// What Oniguruma takes for a part of a word in a class; the `regex` crate adds the two characters that join others.
const WORDS: &str = r"[\w--\x{200C}\x{200D}]";
/// The same outside of a class, where `²³¹¼½¾` belong to it.
const WORD: &str = r"[[\w--\x{200C}\x{200D}]\xB2\xB3\xB9\xBC-\xBE]";
/// How often one match may go back before Oniguruma gives up.
const RETRIES: usize = 10_000_000;

/// What the letters behind a pattern ask for.
#[derive(Clone, Copy, Default, PartialEq)]
struct Flags {
    global: bool,
    ignore_case: bool,
    extended: bool,
    dot_all: bool,
    longest: bool,
    not_empty: bool,
    /// Whether the pattern asks where words end, in a text where the `regex` crate would answer otherwise.
    edges: bool,
}

/// The options that change within a pattern, which this module carries out itself.
#[derive(Clone, Copy)]
struct Local {
    extended: bool,
    ignore_case: bool,
    /// `(?m)`: `^` and `$` stand at every line.
    lines: bool,
}

/// What a group is for.
#[derive(Clone, Copy)]
enum Purpose {
    /// `(?:…)`, which only holds together.
    Plain,
    /// `(?>…)`, `(?i:…)`.
    Held,
    Capture(usize),
    /// Whether it looks back, and whether it is negative.
    Look(bool, bool),
    /// `(?(1)…|…)`
    Choice,
    /// `(?~…)`
    Absent,
}

/// What has been read of a group.
#[derive(Default)]
struct Level {
    branches: Vec<Shape>,
    parts: Vec<Shape>,
}

/// A pattern on its way from one syntax to the other.
struct Translator<'a> {
    pattern: &'a str,
    at: usize,
    out: String,
    /// What to go back to at each `)`: the options, where the group starts in `out`, what it is for, and what stands around it.
    open: Vec<(Local, usize, Purpose, Level)>,
    local: Local,
    level: Level,
    /// Where in `out` the last part starts, unless there is none that a quantifier could repeat.
    last: Option<usize>,
    /// The names of the groups met so far, `None` for those without, and what is in each that is closed.
    met: Vec<Option<String>>,
    shapes: Vec<Option<Rc<Shape>>>,
    /// The same of all groups; the first time through they are not known yet, and what refers to one is let pass.
    known: Option<Known>,
    /// Whether to look for the longest match, for which a quantifier need not take the least first.
    longest: bool,
    /// Whether to spell out where words end.
    edges: bool,
    lazy: bool,
    held: bool,
    /// Whether a group stands in a `{0}`.
    idle: bool,
    /// Whether a match may depend on what stands around it, or on a byte that is no character.
    loose: bool,
    /// What Oniguruma says once it has read the whole pattern, of a group that is not there or of a look-behind.
    missing: Option<String>,
    refused: bool,
}

/// The names of all groups of a pattern, and what is in them.
struct Known {
    names: Vec<Option<String>>,
    shapes: Vec<Option<Rc<Shape>>>,
    /// Which of them are run again from elsewhere, once that is known too.
    called: Option<Vec<bool>>,
}

type Translated<T = ()> = Result<T, String>;

/// @param out: where to write. @param one: a character that stands for itself.
fn literal(out: &mut String, one: char) {
    if one.is_ascii_alphanumeric() || (!one.is_ascii() && !one.is_whitespace()) {
        out.push(one);
    } else {
        let _ = write!(out, "\\x{{{:X}}}", one as u32);
    }
}

/// @param name: what stands in `[:...:]`. @returns the same as items of a class.
fn posix(name: &str) -> Option<&'static str> {
    Some(match name {
        "alnum" => r"\p{Alphabetic}\p{Nd}",
        "alpha" => r"\p{Alphabetic}",
        "ascii" => r"\x00-\x7F",
        "blank" => r"\p{Zs}\t",
        "cntrl" => r"\p{Cc}",
        "digit" => r"\p{Nd}",
        "graph" => r"[^\s\p{Cc}\p{Cn}\p{Cs}]",
        "lower" => r"\p{Lowercase}",
        "print" => r"[^\p{Zl}\p{Zp}\p{Cc}\p{Cn}\p{Cs}]",
        "punct" => r"\p{P}\p{S}",
        "space" => r"\s",
        "upper" => r"\p{Uppercase}",
        "word" => WORDS,
        "xdigit" => "0-9A-Fa-f",
        _ => return None,
    })
}

/// @param class: a class in the new syntax. @returns whether it takes a character that stands for several where case is ignored, as `ß` does
/// for `ss`. Oniguruma adds those to a class that is not negated.
fn pairs(class: &str) -> bool {
    // @param one: a character. @returns whether it becomes more than one in the other case.
    let several = |one: &char| one.to_uppercase().count() > 1 || one.to_lowercase().count() > 1 || *one == 'ẞ';
    let Ok(hir) = regex_syntax::parse(class) else { return false };
    let regex_syntax::hir::HirKind::Class(regex_syntax::hir::Class::Unicode(class)) = hir.kind() else { return false };
    let mut folded = ('ß'..='և').chain('\u{1E96}'..='\u{1FFC}').chain('\u{FB00}'..='\u{FB17}').filter(several);
    folded.any(|one| class.iter().any(|range| (range.start()..=range.end()).contains(&one)))
}

impl Translator<'_> {
    fn peek(&self) -> Option<char> {
        self.pattern[self.at..].chars().next()
    }

    /// @returns the next character, which is then used up.
    fn take(&mut self) -> Option<char> {
        let one = self.peek()?;
        self.at += one.len_utf8();
        Some(one)
    }

    /// @param text: what may come. @returns whether it did, and was used up.
    fn accept(&mut self, text: &str) -> bool {
        let here = self.pattern[self.at..].starts_with(text);
        if here {
            self.at += text.len();
        }
        here
    }

    /// @param text: a part in the new syntax. @param shape: what it is.
    fn put(&mut self, text: &str, shape: Shape) {
        self.last = Some(self.out.len());
        self.out.push_str(text);
        self.level.parts.push(shape);
    }

    /// @param one: a character that stands for itself.
    fn put_literal(&mut self, one: char) {
        self.last = Some(self.out.len());
        literal(&mut self.out, one);
        self.level.parts.push(Shape::Letter);
    }

    /// @param text: a part that may match where the bytes make up no character, or that looks around. @param shape: what it is.
    fn put_loose(&mut self, text: &str, shape: Shape) {
        self.loose = true;
        self.put(text, shape);
    }

    fn run(&mut self) -> Translated {
        while let Some(one) = self.take() {
            match one {
                '\\' => self.escape()?,
                '[' => {
                    let start = self.out.len();
                    self.class()?;
                    self.last = Some(start);
                    let behind = self.open.iter().any(|group| matches!(group.2, Purpose::Look(true, _)));
                    let pairs = behind && self.local.ignore_case && !self.out[start..].starts_with("[^") && pairs(&self.out[start..]);
                    let pair = || Shape::Either(vec![Shape::Class, Shape::List(vec![Shape::Letter, Shape::Letter])]);
                    self.level.parts.push(if pairs { pair() } else { Shape::Class });
                }
                '(' => self.group()?,
                ')' => self.close()?,
                '|' => {
                    self.out.push('|');
                    self.branch();
                    self.last = None;
                }
                '^' => self.put_loose(if self.local.lines { "(?m:^)" } else { "\\A" }, Shape::Anchor(true)),
                '$' if self.local.lines => self.put_loose("(?m:$)", Shape::Anchor(true)),
                '$' => self.put_loose("\\Z", Shape::Anchor(false)),
                '.' => self.put_loose(".", Shape::Class),
                '*' => self.repeat(0, None)?,
                '+' => self.repeat(1, None)?,
                '?' => self.repeat(0, Some(1))?,
                '{' => match self.interval()? {
                    Some((least, most)) => self.repeat(least, most)?,
                    None => self.put_literal('{'),
                },
                '#' if self.local.extended => while self.take().is_some_and(|one| one != '\n') {},
                one if self.local.extended && one.is_ascii_whitespace() => {}
                one => self.put_literal(one),
            }
        }
        self.branch();
        if self.open.is_empty() { Ok(()) } else { Err("end pattern with unmatched parenthesis".to_owned()) }
    }

    /// Ends a branch of the group.
    fn branch(&mut self) {
        let parts = std::mem::take(&mut self.level.parts);
        self.level.branches.push(Shape::list(parts));
    }

    /// Ends a group whose `)` was used up.
    fn close(&mut self) -> Translated {
        let Some((local, start, purpose, around)) = self.open.pop() else { return Err("unmatched close parenthesis".to_owned()) };
        self.branch();
        let level = std::mem::replace(&mut self.level, around);
        let mut branches = level.branches;
        if matches!(purpose, Purpose::Choice) && branches.len() == 1 {
            branches.push(Shape::List(Vec::new()));
        }
        let body = Shape::either(branches);
        let shape = match purpose {
            Purpose::Plain => body,
            Purpose::Held | Purpose::Choice => {
                if body.single() {
                    const LETS_IT_REPEAT: &str = "(?:a){0}";
                    self.out.push_str(LETS_IT_REPEAT);
                }
                Shape::Held(Rc::new(body))
            }
            Purpose::Capture(number) => {
                self.shapes[number - 1] = Some(Rc::new(body));
                Shape::Group(number)
            }
            Purpose::Look(behind, not) => {
                if let Some(known) = self.known.as_ref().filter(|_| behind) {
                    let around =
                        self.open.iter().filter_map(|group| if let Purpose::Capture(number) = group.2 { Some(number) } else { None });
                    self.refused |= !Behind::new(&known.shapes, around.collect()).takes(not, &body);
                }
                Shape::Look(behind, not, Rc::new(body))
            }
            Purpose::Absent => Shape::Times(0, None, Rc::new(Shape::Class)),
        };
        self.out.push(')');
        (self.local, self.last) = (local, Some(start));
        self.level.parts.push(shape);
        Ok(())
    }

    /// @param least: how often to repeat the last part at least. @param most: at most, if there is such a limit. A `?` behind it goes with it
    /// even where both are the same, and what is never run leaves only its groups, as it may run itself for ever.
    fn repeat(&mut self, least: usize, most: Option<usize>) -> Translated {
        let Some((start, part)) = self.last.zip(self.level.parts.pop()) else {
            return Err("target of repeat operator is not specified".to_owned());
        };
        if part.single() {
            return Err("target of repeat operator is invalid".to_owned());
        }
        if most == Some(0) {
            let mut within = Vec::new();
            shape::holds(&part, &self.shapes, &mut within);
            self.idle |= !within.is_empty();
            let called = self.known.as_ref().and_then(|known| known.called.as_ref());
            if called.is_some_and(|called| !within.iter().any(|number| called[number - 1])) {
                self.out.truncate(start);
                let _ = write!(self.out, "(?:{})", "()".repeat(within.len()));
            }
        }
        let _ = match most {
            Some(most) => write!(self.out, "{{{least},{most}}}"),
            None => write!(self.out, "{{{least},}}"),
        };
        let mut shape = Shape::Times(least, most, Rc::new(part));
        let lazy = self.accept("?");
        if lazy && most != Some(least) {
            self.lazy = true;
            if !self.longest {
                self.out.push('?');
            }
        }
        let mut group = "(?:";
        if !lazy && self.accept("+") {
            group = "(?>";
            shape = Shape::Held(Rc::new(shape));
        }
        self.out.insert_str(start, group);
        self.out.push(')');
        self.level.parts.push(shape);
        Ok(())
    }

    /// @returns the numbers of the `{n,m}` whose brace was used up, if it is one.
    fn interval(&mut self) -> Translated<Option<(usize, Option<usize>)>> {
        let rest = &self.pattern[self.at..];
        let Some(end) = rest.find('}') else { return Ok(None) };
        let (least, most) = rest[..end].split_once(',').map_or((&rest[..end], None), |(least, most)| (least, Some(most)));
        // @param text: digits, or nothing. @returns whether it is only that.
        let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
        if least.is_empty() || !digits(least) || !most.is_none_or(digits) {
            return Ok(None);
        }
        // @param digits: a number. @returns it, or one that is too large.
        let number = |digits: &str| digits.parse::<usize>().unwrap_or(usize::MAX);
        let least = number(least);
        let most = most.map_or(Some(least), |most| (!most.is_empty()).then(|| number(most)));
        if least > MOST || most.is_some_and(|most| most > MOST) {
            return Err("too big number for repeat range".to_owned());
        }
        if most.is_some_and(|most| most < least) {
            return Err("upper is smaller than lower in repeat range".to_owned());
        }
        self.at += end + 1;
        Ok(Some((least, most)))
    }

    /// @param local: the options inside. @param text: how the group starts. @param purpose: what it is for.
    fn enter(&mut self, local: Local, text: &str, purpose: Purpose) {
        self.open.push((self.local, self.out.len(), purpose, std::mem::take(&mut self.level)));
        self.local = local;
        self.out.push_str(text);
        self.last = None;
    }

    /// @param name: name of a capturing group that starts here, if it has one. It goes by its number, as names only matter in what refers to them.
    fn capture(&mut self, name: Option<String>) {
        self.met.push(name);
        self.shapes.push(None);
        self.enter(self.local, "(", Purpose::Capture(self.met.len()));
    }

    /// Reads what stands behind a `(`.
    fn group(&mut self) -> Translated {
        if self.peek() == Some('*') {
            return Err("undefined callout name".to_owned());
        }
        if !self.accept("?") {
            self.capture(None);
            return Ok(());
        }
        if self.accept("#") {
            let Some(end) = self.pattern[self.at..].find(')') else { return Err("end pattern in group".to_owned()) };
            self.at += end + 1;
            return Ok(());
        }
        for (start, purpose) in [
            (":", Purpose::Plain),
            ("=", Purpose::Look(false, false)),
            ("!", Purpose::Look(false, true)),
            (">", Purpose::Held),
            ("~", Purpose::Absent),
            ("<=", Purpose::Look(true, false)),
            ("<!", Purpose::Look(true, true)),
        ] {
            if self.accept(start) {
                self.loose |= !matches!(purpose, Purpose::Plain | Purpose::Held);
                self.held |= matches!(purpose, Purpose::Held);
                self.enter(self.local, &format!("(?{start}"), purpose);
                return Ok(());
            }
        }
        if self.accept("<") {
            return self.named('>');
        }
        if self.accept("'") {
            return self.named('\'');
        }
        if self.accept("(") {
            let end = self.pattern[self.at..].find(')').ok_or("end pattern in group")?;
            let condition = &self.pattern[self.at..self.at + end];
            let name = condition.trim_matches(['<', '>', '\'']);
            let number = match (&self.known, condition.parse::<usize>()) {
                (_, Err(_)) if let Some(place) = self.met.iter().position(|known| known.as_deref() == Some(name)) => place + 1,
                (_, Err(_)) => return Err(format!("undefined name <{name}> reference")),
                (None, _) => 0,
                (Some(known), Ok(number)) if (1..=known.names.len()).contains(&number) => number,
                _ => return Err("invalid backref number/name".to_owned()),
            };
            self.at += end + 1;
            self.enter(self.local, &format!("(?({number})"), Purpose::Choice);
            return Ok(());
        }
        self.options()
    }

    /// Reads `imsx-imsx` with what ends it.
    fn options(&mut self) -> Translated {
        let mut local = self.local;
        let (mut on, mut off) = (String::new(), String::new());
        let mut negative = false;
        loop {
            match self.take() {
                None => return Err("end pattern in group".to_owned()),
                Some('-') => negative = true,
                Some('x') => local.extended = !negative,
                Some('m') => local.lines = !negative,
                Some(one @ ('i' | 's')) => {
                    local.ignore_case = if one == 'i' { !negative } else { local.ignore_case };
                    if negative { &mut off } else { &mut on }.push(one);
                }
                Some(end @ (')' | ':')) => {
                    let minus = if off.is_empty() { "" } else { "-" };
                    if end == ':' {
                        self.enter(local, &format!("(?{on}{minus}{off}:"), Purpose::Held);
                        return Ok(());
                    }
                    self.local = local;
                    if !on.is_empty() || !off.is_empty() {
                        let _ = write!(self.out, "(?{on}{minus}{off})");
                    }
                    self.last = None;
                    return Ok(());
                }
                Some(_) => return Err("undefined group option".to_owned()),
            }
        }
    }

    /// @param end: what ends the name of the group.
    fn named(&mut self, end: char) -> Translated {
        let rest = &self.pattern[self.at..];
        let Some(length) = rest.find(end) else { return Err(format!("invalid group name <{rest}>")) };
        let name = &rest[..length];
        match name.chars().next() {
            None => return Err("group name is empty".to_owned()),
            Some(first) if first.is_ascii_digit() || !(first.is_alphanumeric() || first == '_') || name.contains(')') => {
                return Err(format!("invalid group name <{name}>"));
            }
            Some(_) => {}
        }
        let name = name.to_owned();
        self.at += length + 1;
        self.capture(Some(name));
        Ok(())
    }

    /// @param open: what the name starts with. @param call: whether for a `\g`, which may name a group further on, not a `\k`. @returns the group it means.
    fn reference(&mut self, open: char, call: bool) -> Translated<usize> {
        let end = if open == '<' { '>' } else { '\'' };
        let rest = &self.pattern[self.at..];
        let Some(length) = rest.find(end) else { return Err("invalid group name <>".to_owned()) };
        let name = &rest[..length];
        self.at += length + 1;
        let Some(Known { names, .. }) = &self.known else { return Ok(0) };
        if let Ok(number) = name.parse::<i64>() {
            let from = if number < 0 { self.met.len() as i64 + 1 } else { i64::from(name.starts_with('+')) * self.met.len() as i64 };
            return match usize::try_from(number.saturating_add(from)) {
                Ok(number) if number <= names.len() && (number > 0 || call) => Ok(number),
                _ if call => {
                    self.missing.get_or_insert_with(|| format!("undefined group <{name}> reference"));
                    Ok(0)
                }
                _ => Err("invalid backref number/name".to_owned()),
            };
        }
        let names = if call { names } else { &self.met };
        match names.iter().rposition(|known| known.as_deref() == Some(name)) {
            Some(place) if !name.is_empty() => Ok(place + 1),
            _ => Err(format!("undefined name <{name}> reference")),
        }
    }

    /// Reads what stands behind a `\` outside of a class.
    fn escape(&mut self) -> Translated {
        let from = self.at;
        let Some(one) = self.take() else { return Err("end pattern at escape".to_owned()) };
        match one {
            'w' => self.put(WORD, Shape::Class),
            'W' => self.put_loose(&format!("[^{WORD}]"), Shape::Class),
            'd' | 's' => self.put(&format!("\\{one}"), Shape::Class),
            'D' | 'S' => self.put_loose(&format!("\\{one}"), Shape::Class),
            'N' => self.put_loose("[^\\n]", Shape::Class),
            'O' => self.put_loose("(?s:.)", Shape::Class),
            'R' => {
                let ends = vec![Shape::List(vec![Shape::Letter, Shape::Letter]), Shape::Class];
                self.put("\\R", Shape::Held(Rc::new(Shape::Either(ends))));
            }
            'X' => {
                let marks = Shape::Times(0, None, Rc::new(Shape::List(vec![Shape::Anchor(true), Shape::Class])));
                let shape = Shape::Held(Rc::new(Shape::List(vec![Shape::Class, marks])));
                self.put_loose(&format!("(?>(?s:.)(?:{WITHIN}(?s:.))*)"), shape);
            }
            'b' if self.edges => self.put_loose(&format!("(?:(?<={WORD})(?!{WORD})|(?<!{WORD})(?={WORD}))"), Shape::Anchor(true)),
            'B' if self.edges => self.put_loose(&format!("(?:(?<={WORD})(?={WORD})|(?<!{WORD})(?!{WORD}))"), Shape::Anchor(true)),
            'b' | 'B' | 'A' | 'G' => self.put_loose(&format!("\\{one}"), Shape::Anchor(true)),
            'Z' | 'z' => self.put_loose(&format!("\\{one}"), Shape::Anchor(false)),
            'y' => self.put_loose(&format!("(?!{WITHIN})"), Shape::Anchor(true)),
            'Y' => self.put_loose(WITHIN, Shape::Anchor(true)),
            'K' => self.put_loose("\\K", Shape::Keep),
            'Q' => {
                let rest = &self.pattern[self.at..];
                let (text, used) = rest.find("\\E").map_or((rest, rest.len()), |end| (&rest[..end], end + 2));
                self.at += used;
                for one in text.chars() {
                    self.put_literal(one);
                }
            }
            'k' if matches!(self.peek(), Some('<' | '\'')) => {
                let open = self.take().unwrap_or('<');
                let number = self.reference(open, false)?;
                self.put(&format!("(?:\\{number})"), Shape::Again(number, false));
            }
            'g' if matches!(self.peek(), Some('<' | '\'')) => {
                let open = self.take().unwrap_or('<');
                let number = self.reference(open, true)?;
                self.put(&format!("\\g<{number}>"), Shape::Again(number, true));
            }
            '1'..='9' => {
                let digits = self.pattern[from..].bytes().take_while(u8::is_ascii_digit).count();
                let number = self.pattern[from..from + digits].parse::<usize>().unwrap_or(usize::MAX);
                if self.known.as_ref().is_none_or(|known| number <= known.names.len()) {
                    self.at = from + digits;
                    self.put(&format!("(?:\\{number})"), Shape::Again(number, false));
                } else if number <= 9 || one > '7' {
                    return Err("invalid backref number/name".to_owned());
                } else {
                    self.at = from;
                    let one = self.octal(3);
                    self.put_literal(one);
                }
            }
            'p' | 'P' if self.peek() == Some('{') => {
                let property = self.property(one == 'P')?.replace(WORDS, WORD);
                self.loose |= property.starts_with("[^");
                self.put(&property, Shape::Class);
            }
            'x' | 'o' if self.peek() == Some('{') => match self.numbers(one, false)? {
                numbers if numbers.is_empty() => self.put_literal(one),
                numbers => numbers.into_iter().for_each(|(one, _)| self.put_literal(one)),
            },
            one => {
                let one = self.character(one);
                self.put_literal(one);
            }
        }
        Ok(())
    }

    /// @param most: how many digits to take. @returns the character with that octal number.
    fn octal(&mut self, most: usize) -> char {
        let digits = self.pattern[self.at..].bytes().take(most).take_while(|byte| (b'0'..=b'7').contains(byte)).count();
        let number = u32::from_str_radix(&self.pattern[self.at..self.at + digits], 8).unwrap_or(0);
        self.at += digits;
        char::from_u32(number).unwrap_or(char::MAX)
    }

    /// @param one: a letter or sign behind a `\`. @returns the character the two stand for.
    fn character(&mut self, one: char) -> char {
        match one {
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            'f' => '\u{C}',
            'a' => '\u{7}',
            'e' => '\u{1B}',
            '0' => self.octal(2),
            'c' => match self.take() {
                Some('?') => '\u{7F}',
                Some(one) => char::from((one as u32 & 0x1F) as u8),
                None => 'c',
            },
            'x' if self.at < self.pattern.len() => {
                let digits = self.pattern[self.at..].bytes().take(2).take_while(u8::is_ascii_hexdigit).count();
                let number = u32::from_str_radix(&self.pattern[self.at..self.at + digits], 16).unwrap_or(0);
                self.at += digits;
                char::from_u32(number).unwrap_or(char::MAX)
            }
            one => one,
        }
    }

    /// @param letter: `x` or `o`, with a `{` behind it. @param class: whether in a class, where there may be ranges.
    /// @returns the characters whose numbers stand in the braces, each as a range; none if the letter stands for itself.
    fn numbers(&mut self, letter: char, class: bool) -> Translated<Vec<(char, char)>> {
        let (radix, most) = if letter == 'x' { (16, 8) } else { (8, 11) };
        let rest = &self.pattern[self.at + 1..];
        // @param from: a place. @param of: what to count. @returns how many characters from there are such.
        let count = |from: usize, of: fn(char, u32) -> bool| rest[from..].chars().take_while(|one| of(*one, radix)).count();
        let wrong = || "invalid code point value".to_owned();
        let mut numbers: Vec<(char, char)> = Vec::new();
        let (mut at, mut range, mut read) = (0, false, 0);
        loop {
            let digits = count(at, char::is_digit);
            match digits {
                0 if numbers.is_empty() && !rest.starts_with(|one: char| one.is_ascii_digit()) => return Ok(numbers),
                0 if numbers.is_empty() => return Err("too long wide-char value".to_owned()),
                0 => return Err(wrong()),
                digits if digits > most => return Err("too long wide-char value".to_owned()),
                _ => {}
            }
            let number = u32::from_str_radix(&rest[at..at + digits], radix).map_err(|_| "too big number".to_owned())?;
            if number >= 0x20_0000 {
                return Err(wrong());
            }
            let one = char::from_u32(number).unwrap_or(char::MAX);
            match numbers.last_mut().filter(|_| range) {
                Some((low, _)) if one < *low => return Err("empty range in char class".to_owned()),
                Some((_, high)) => *high = one,
                None => numbers.push((one, one)),
            }
            at += digits;
            read += 1;
            let gap = count(at, |one, _| matches!(one, ' ' | '\n'));
            at += gap;
            match rest[at..].chars().next() {
                Some('}') if read > 1 || gap == 0 => {
                    self.at += at + 2;
                    return Ok(numbers);
                }
                Some('-') if class && !range => {
                    at += 1;
                    at += count(at, |one, _| matches!(one, ' ' | '\n'));
                    range = true;
                }
                Some(_) if gap > 0 => range = false,
                _ => return Err(wrong()),
            }
        }
    }

    /// @param negative: whether it was written `\P`. @returns the `{...}` here as an item of a class.
    /// Unlike `[:punct:]`, the property leaves out the signs.
    fn property(&mut self, negative: bool) -> Translated<String> {
        let rest = &self.pattern[self.at + 1..];
        let Some(end) = rest.find('}') else { return Err("invalid character property name {p}".to_owned()) };
        let name = &rest[..end];
        self.at += end + 2;
        let plain = name.strip_prefix('^').unwrap_or(name);
        let negative = negative != name.starts_with('^');
        let caret = if negative { "^" } else { "" };
        let lower = plain.to_ascii_lowercase();
        if let Some(items) = posix(&lower).filter(|_| lower != "punct") {
            return Ok(format!("[{caret}{items}]"));
        }
        let name = if lower == "punct" { "P" } else { plain };
        let known = name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b' ' | b'-'));
        if !known || regex_syntax::parse(&format!("\\p{{{name}}}")).is_err() {
            return Err(format!("invalid character property name {{{plain}}}"));
        }
        Ok(format!("[{caret}\\p{{{name}}}]"))
    }

    /// @param range: the first and the last of the characters to add to a class.
    fn put_range(&mut self, range: (char, char)) {
        literal(&mut self.out, range.0);
        self.out.push('-');
        literal(&mut self.out, range.1);
    }

    /// Reads a class whose `[` was used up.
    fn class(&mut self) -> Translated {
        let missing = || "premature end of char-class".to_owned();
        self.out.push('[');
        if self.accept("^") {
            self.out.push('^');
            self.loose = true;
        }
        let start = self.at;
        let mut from: Option<char> = None;
        loop {
            let first = self.at == start;
            let one = self.take().ok_or_else(missing)?;
            let mut item = None;
            match one {
                ']' if !first => break,
                ']' if !self.pattern[self.at..].contains(']') => return Err("empty char-class".to_owned()),
                '[' if self.accept(":") => {
                    let rest = &self.pattern[self.at..];
                    let Some(end) = rest.find(":]") else { return Err(missing()) };
                    let name = rest[..end].strip_prefix('^').unwrap_or(&rest[..end]);
                    let items = posix(name).ok_or("invalid POSIX bracket type")?;
                    item = Some(if rest.starts_with('^') { format!("[^{items}]") } else { items.to_owned() });
                    self.at += end + 2;
                }
                '-' if from.is_some() && self.peek().is_some_and(|next| next != ']') => {
                    let low = from.take().unwrap_or('-');
                    let next = self.take().ok_or_else(missing)?;
                    let mut more = Vec::new();
                    let high = match next {
                        '\\' => match self.take().ok_or("end pattern at escape")? {
                            letter @ ('x' | 'o') if self.peek() == Some('{') => {
                                let numbers = self.numbers(letter, true)?;
                                let Some((high, _)) = numbers.first().copied() else { return Err(missing()) };
                                more = numbers;
                                high
                            }
                            'd' | 'D' | 'w' | 'W' | 's' | 'S' | 'p' | 'P' => return Err("char-class value at end of range".to_owned()),
                            'b' => '\u{8}',
                            digit @ '1'..='7' => {
                                self.at -= digit.len_utf8();
                                self.octal(3)
                            }
                            next => self.character(next),
                        },
                        next => next,
                    };
                    if high < low {
                        return Err("empty range in char class".to_owned());
                    }
                    self.out.push('-');
                    literal(&mut self.out, high);
                    more.into_iter().for_each(|range| self.put_range(range));
                    continue;
                }
                '\\' => match self.take().ok_or("end pattern at escape")? {
                    'w' => item = Some(WORDS.to_owned()),
                    'W' => item = Some(format!("[^{WORDS}]")),
                    next @ ('d' | 'D' | 's' | 'S') => item = Some(format!("\\{next}")),
                    next @ ('p' | 'P') if self.peek() == Some('{') => item = Some(self.property(next == 'P')?),
                    letter @ ('x' | 'o') if self.peek() == Some('{') => {
                        let mut numbers = self.numbers(letter, true)?;
                        from = match numbers.pop() {
                            None => Some(letter),
                            Some((low, high)) if low == high => Some(low),
                            Some(range) => {
                                numbers.push(range);
                                None
                            }
                        };
                        numbers.into_iter().for_each(|range| self.put_range(range));
                        if from.is_none() {
                            continue;
                        }
                    }
                    'b' => from = Some('\u{8}'),
                    digit @ '1'..='7' => {
                        self.at -= digit.len_utf8();
                        from = Some(self.octal(3));
                    }
                    next => from = Some(self.character(next)),
                },
                one => from = Some(one),
            }
            match (item, from) {
                (Some(item), _) => {
                    self.out.push_str(&item);
                    from = None;
                }
                (None, Some(one)) => literal(&mut self.out, one),
                (None, None) => {}
            }
        }
        self.out.push(']');
        Ok(())
    }
}

/// Where a match is, in bytes: first all of it, then each group that took part.
type Spans = Vec<Option<(usize, usize)>>;

/// A pattern ready to use.
struct Compiled {
    regex: Regex,
    longest: bool,
    loose: bool,
    /// What it matches where nothing is, once that is needed.
    nothing: OnceCell<Option<Spans>>,
    /// The names of its groups, `null` for those without.
    names: Vec<Val>,
}

/// @param pattern: jq's pattern. @param flags: its options. @returns it compiled, or what Oniguruma says is wrong.
fn compile(pattern: &str, flags: Flags) -> Translated<Compiled> {
    // @param known: what is known of the groups. @returns the translator at the end of the pattern.
    let translate = |known| {
        let mut translator = Translator {
            pattern,
            at: 0,
            out: String::with_capacity(pattern.len() * 2),
            open: Vec::new(),
            local: Local { extended: flags.extended, ignore_case: flags.ignore_case, lines: false },
            level: Level::default(),
            last: None,
            met: Vec::new(),
            shapes: Vec::new(),
            known,
            longest: flags.longest,
            edges: flags.edges,
            lazy: false,
            held: false,
            idle: false,
            loose: false,
            missing: None,
            refused: false,
        };
        translator.run().map(|()| translator)
    };
    let first = translate(None)?;
    let mut done = translate(Some(Known { names: first.met, shapes: first.shapes, called: None }))?;
    if let Some(missing) = done.missing {
        return Err(missing);
    }
    let endless = || "never ending recursion".to_owned();
    let called = shape::called(&done.level.branches, &done.shapes);
    if shape::endless(&done.shapes, &called) {
        return Err(endless());
    }
    if done.idle {
        done = translate(Some(Known { names: done.met, shapes: done.shapes, called: Some(called) }))?;
    }
    let regex = match built(&done.out, flags) {
        Err(Error::CompileError(why)) => match *why {
            CompileError::LeftRecursiveSubroutineCall(_) | CompileError::NeverEndingRecursion => return Err(endless()),
            CompileError::PatternCanNeverMatch => Regex::new("(?!)"),
            why => Err(why.into()),
        },
        built => built,
    };
    if done.refused {
        return Err("invalid pattern in look-behind".to_owned());
    }
    if flags.longest && done.lazy && (done.held || !done.met.is_empty()) {
        return Err("lajush does not take a lazy quantifier together with groups and the flag l".to_owned());
    }
    let names = done.met.into_iter().map(|name| name.map_or(Val::Null, Val::from)).collect();
    let regex = regex.map_err(|error| error.to_string())?;
    Ok(Compiled { regex, longest: flags.longest, loose: done.loose, nothing: OnceCell::new(), names })
}

/// @param translated: a pattern in the new syntax. @param flags: its options.
fn built(translated: &str, flags: Flags) -> Result<Regex, Error> {
    let mut builder = RegexBuilder::new(translated);
    builder.oniguruma_mode(true).case_insensitive(flags.ignore_case).dot_matches_new_line(flags.dot_all);
    builder.leftmost_longest(flags.longest).find_not_empty(flags.not_empty).backtrack_limit(RETRIES);
    builder.build()
}

/// @param byte: one of a character that a match starts within. @returns whether Oniguruma takes it for part of a word, as the character with
/// that number is.
fn wordly(byte: u8) -> bool {
    matches!(byte, 0xAA | 0xB2 | 0xB3 | 0xB5 | 0xB9 | 0xBA | 0xBC..=0xBE)
}

/// @param text: a text. @returns whether words may end elsewhere in it than the `regex` crate says.
fn odd_words(text: &str) -> bool {
    !text.is_ascii() && (text.bytes().any(wordly) || text.contains(['\u{200C}', '\u{200D}']))
}

impl Compiled {
    /// @param found: a match. @param place: gives the place in the text for one in what was searched.
    fn spans(&self, found: &Captures<str>, place: impl Fn(usize) -> usize) -> Spans {
        (0..=self.names.len()).map(|number| found.get(number).map(|part| (place(part.start()), place(part.end())))).collect()
    }

    /// @param text: a text. @param at: a byte within a character of it. @returns what matches right there, if anything does.
    /// Each byte left of the character becomes one that no class names, in a word if Oniguruma takes the byte for that.
    fn within(&self, text: &str, at: usize) -> Result<Option<Spans>, Error> {
        if !self.loose {
            if self.nothing.get().is_none() {
                let found = self.regex.captures("")?;
                let _ = self.nothing.set(found.map(|found| self.spans(&found, |place| place)));
            }
            // @param span: an empty one. @returns the same at this byte.
            let here = |span: &Option<(usize, usize)>| span.map(|_| (at, at));
            return Ok(self.nothing.get().and_then(Option::as_ref).map(|spans| spans.iter().map(here).collect()));
        }
        let end = text.ceil_char_boundary(at);
        let mut torn = String::with_capacity(text.len() + 6);
        torn.push_str(&text[..end]);
        torn.extend(text.as_bytes()[at..end].iter().map(|byte| if wordly(*byte) { '²' } else { '\u{378}' }));
        let more = torn.len() - end;
        torn.push_str(&text[end..]);
        let found = self.regex.captures_input(RegexInput::new(&torn[..]).from_pos(end).anchored(true))?;
        // @param place: a place in the torn text. @returns that in the text; each byte left over takes up two there.
        let back = |place: usize| match place {
            place if place >= end + more => place - more,
            place if place >= end => at + (place - end) / 2,
            place => place,
        };
        Ok(found.map(|found| self.spans(&found, back)))
    }

    /// @param text: a text. @param at: where to start, which may be within a character. @returns the next match.
    /// The longest is that of all that start from there on, the first one of several as long.
    fn next(&self, text: &str, at: usize) -> Result<Option<Spans>, Error> {
        // @param spans: a match. @returns its length.
        let length = |spans: &Spans| spans[0].map_or(0, |(start, end)| end - start);
        let mut best: Option<Spans> = None;
        let mut from = at;
        loop {
            let whole = text.is_char_boundary(from);
            let found = if whole {
                let input = RegexInput::new(text).from_pos(from).continue_from_previous_match_end(from == at);
                self.regex.captures_input(input)?.map(|found| self.spans(&found, |place| place))
            } else {
                self.within(text, from)?
            };
            if found.is_some() && !self.longest {
                return Ok(found);
            }
            let start = found.as_ref().and_then(|spans| spans[0]).map(|(start, _)| start);
            if let Some(found) = found
                && best.as_ref().is_none_or(|best| length(&found) > length(best))
            {
                best = Some(found);
            }
            from = match start {
                Some(start) if whole => text.ceil_char_boundary(start + 1).max(start + 1),
                None if whole => break,
                _ => from + 1,
            };
            if from + best.as_ref().map_or(0, |best| length(best) + 1) > text.len() {
                break;
            }
        }
        Ok(best)
    }
}

/// The patterns a filter has used.
#[derive(Default)]
pub(super) struct Patterns(RefCell<Vec<(String, Flags, Rc<Compiled>)>>);

/// How many patterns are kept; a filter that makes up more of them starts anew.
const KEPT: usize = 256;

/// @param letters: what stands behind the pattern. @returns the options they mean.
fn flags(letters: &Val) -> Res<Flags> {
    let mut flags = Flags::default();
    let letters = match letters {
        Val::Null => return Ok(flags),
        Val::Str(letters) => letters.as_str(),
        letters => return fault(format!("{} is not a string", letters.named())),
    };
    for letter in letters.chars() {
        match letter {
            'g' => flags.global = true,
            'i' => flags.ignore_case = true,
            'x' => flags.extended = true,
            'm' | 'p' => flags.dot_all = true,
            's' => {}
            'l' => flags.longest = true,
            'n' => flags.not_empty = true,
            _ => return fault(format!("{letters} is not a valid modifier string")),
        }
    }
    Ok(flags)
}

/// Counts characters on the way through a text.
struct Counter<'t> {
    text: &'t str,
    /// Whether every character is one byte.
    ascii: bool,
    /// A place in bytes, and how many characters stand before it.
    at: (usize, usize),
}

impl Counter<'_> {
    /// @param byte: a place in bytes. @returns how many characters start before it.
    fn before(&mut self, byte: usize) -> usize {
        if self.ascii {
            return byte;
        }
        let byte = self.text.ceil_char_boundary(byte);
        let (from, count) = if byte < self.at.0 { (0, 0) } else { self.at };
        let count = count + self.text[from..byte].chars().count();
        self.at = (byte, count);
        count
    }

    /// @param span: a part of the text that is not empty. @returns its offset, length and text. To jq, one that starts within a character starts at 0.
    fn part(&mut self, span: (usize, usize)) -> [(&'static str, Val); 3] {
        let (start, end) = span;
        let offset = if self.text.is_char_boundary(start) { self.before(start) } else { 0 };
        let length = self.before(end) - offset;
        let text = match self.text.get(start..end) {
            Some(text) => Val::from(text),
            None => Val::from(String::from_utf8_lossy(&self.text.as_bytes()[start..end]).into_owned()),
        };
        [("offset", Val::from(offset)), ("length", Val::from(length)), ("string", text)]
    }
}

/// @param counter: counts in the text. @param spans: a match. @param names: names of the groups. @returns what `match` gives for it.
/// In an empty match, jq tells of every group that took part as if it were empty there.
fn describe(counter: &mut Counter, spans: &Spans, names: &[Val]) -> Val {
    let Some(all) = spans[0] else { return Val::Null };
    // @param offset: where it is. @param text: what it is. @returns a capture that takes up nothing.
    let nothing = |offset: Val, text: Val| [("offset", offset), ("string", text), ("length", Val::from(0))];
    let mut captures = Vec::with_capacity(names.len());
    for (span, name) in spans[1..].iter().zip(names) {
        let [first, second, third] = match *span {
            None => nothing(Val::Num(-1.0), Val::Null),
            Some(_) if all.0 == all.1 => nothing(Val::from(counter.before(all.0)), Val::from("")),
            Some((start, end)) if start == end => nothing(Val::from(counter.before(start)), Val::from("")),
            Some(span) => counter.part(span),
        };
        captures.push(object([first, second, third, ("name", name.clone())]));
    }
    let [offset, length, text] = if all.0 == all.1 {
        [("offset", Val::from(counter.before(all.0))), ("length", Val::from(0)), ("string", Val::from(""))]
    } else {
        counter.part(all)
    };
    object([offset, length, text, ("captures", Val::from(captures))])
}

/// @param error: what went wrong while matching. @returns jq's error for it.
fn failure<T>(error: Error) -> Res<T> {
    match error {
        Error::RuntimeError(RuntimeError::BacktrackLimitExceeded) => fault("Regex failure: retry-limit-in-match over"),
        Error::RuntimeError(RuntimeError::StackOverflow) => fault("Regex failure: match-stack limit over"),
        error => fault(format!("Regex failure: {error}")),
    }
}

impl Patterns {
    /// @param pattern: a pattern. @param flags: its options. @returns it compiled.
    fn compiled(&self, pattern: &str, flags: Flags) -> Res<Rc<Compiled>> {
        let mut kept = self.0.borrow_mut();
        if let Some(at) = kept.iter().position(|known| known.0 == pattern && known.1 == flags) {
            return Ok(kept[at].2.clone());
        }
        let compiled = match compile(pattern, flags) {
            Ok(compiled) => Rc::new(compiled),
            Err(message) => return fault(format!("Regex failure: {message}")),
        };
        if kept.len() == KEPT {
            kept.clear();
        }
        kept.push((pattern.to_owned(), flags, compiled.clone()));
        Ok(compiled)
    }

    /// @param text: where to look. @param pattern: what for. @param letters: options. @param test: whether only to tell if it is there.
    /// @returns whether it is, or an array of what `match` gives.
    pub(super) fn find(&self, text: &Val, pattern: &Val, letters: &Val, test: bool) -> Res {
        let Some(text) = text.text() else { return fault(format!("{} cannot be matched, as it is not a string", text.named())) };
        let Some(pattern) = pattern.text() else { return fault(format!("{} is not a string", pattern.named())) };
        let flags = flags(letters)?;
        let edges = (pattern.contains("\\b") || pattern.contains("\\B")) && odd_words(text);
        let compiled = self.compiled(pattern, Flags { global: false, edges, ..flags })?;
        if test {
            return compiled.regex.is_match(text).map_or_else(failure, |found| Ok(Val::Bool(found)));
        }
        let mut counter = Counter { text, ascii: text.is_ascii(), at: (0, 0) };
        let mut found = Vec::new();
        let mut at = 0;
        while at <= text.len() {
            let spans = match compiled.next(text, at) {
                Ok(Some(spans)) => spans,
                Ok(None) => break,
                Err(error) => return failure(error),
            };
            found.push(describe(&mut counter, &spans, &compiled.names));
            let Some((start, end)) = spans[0].filter(|_| flags.global) else { break };
            let behind_the_next_byte = end + 1;
            at = if start == end { behind_the_next_byte } else { end };
        }
        Ok(Val::from(found))
    }
}
