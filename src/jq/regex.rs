//! jq's regular expressions: Oniguruma's Perl syntax, put into the words of the `fancy-regex` crate.

use std::cell::{OnceCell, RefCell};
use std::fmt::Write as _;
use std::rc::Rc;

use fancy_regex::{Captures, CompileError, Error, Regex, RegexBuilder, RuntimeError};

use super::value::{Res, Val, fault, object};

/// The largest count Oniguruma takes in `{n,m}`.
const MOST: usize = 100_000;
/// `\y`: where one character ends for the reader, with the marks that belong to it.
const SEGMENT: &str = r"(?:\A|\z|(?!(?<=\r)\n)(?![\p{M}\x{200D}\x{1F3FB}-\x{1F3FF}])(?<!\x{200D}))";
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
}

/// What a quantifier would repeat here.
#[derive(Clone, Copy, PartialEq)]
enum Target {
    Nothing,
    Anchor,
    Atom,
}

/// The options that change within a pattern, which this module carries out itself.
#[derive(Clone, Copy)]
struct Local {
    extended: bool,
    /// `(?m)`: `^` and `$` stand at every line.
    lines: bool,
}

/// A pattern on its way from one syntax to the other.
struct Translator<'a> {
    pattern: &'a str,
    at: usize,
    out: String,
    /// What to go back to at each `)`, and what the group is for a quantifier.
    open: Vec<(Local, usize, Target)>,
    local: Local,
    /// Where in `out` the last atom starts.
    atom: usize,
    target: Target,
    /// The names of the groups, and how many groups there are.
    names: Vec<String>,
    groups: usize,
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
        "word" => r"\w",
        "xdigit" => "0-9A-Fa-f",
        _ => return None,
    })
}

/// @param pattern: a pattern. @returns the names of its groups by number, `None` for those without.
/// In a class, a `]` that comes first is one of the characters.
fn groups(pattern: &str) -> Vec<Option<String>> {
    let bytes = pattern.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if bytes.get(at + 1) == Some(&b'Q') => {
                at += pattern[at..].find("\\E").unwrap_or(pattern.len() - at);
            }
            b'\\' => at += 1,
            b'[' => {
                at += 1 + usize::from(bytes.get(at + 1) == Some(&b'^'));
                at += usize::from(bytes.get(at) == Some(&b']'));
                while at < bytes.len() && bytes[at] != b']' {
                    if pattern[at..].starts_with("[:")
                        && let Some(end) = pattern[at..].find(":]")
                    {
                        at += end + 1;
                    }
                    at += 1 + usize::from(bytes[at] == b'\\');
                    while at < bytes.len() && !pattern.is_char_boundary(at) {
                        at += 1;
                    }
                }
            }
            b'(' if bytes.get(at + 1) != Some(&b'?') => found.push(None),
            b'(' => {
                let rest = &pattern[at + 2..];
                let end = match rest.as_bytes() {
                    [b'<', next, ..] if *next != b'=' && *next != b'!' => rest.find('>'),
                    [b'\'', ..] => rest[1..].find('\'').map(|end| end + 1),
                    _ => None,
                };
                if let Some(end) = end {
                    found.push(Some(rest[1..end].to_owned()));
                }
            }
            _ => {}
        }
        at += 1;
        while at < bytes.len() && !pattern.is_char_boundary(at) {
            at += 1;
        }
    }
    found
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

    /// @param text: an atom in the new syntax. @param target: what it is for a quantifier.
    fn put(&mut self, text: &str, target: Target) {
        self.atom = self.out.len();
        self.out.push_str(text);
        self.target = target;
    }

    /// @param one: a character that stands for itself.
    fn put_literal(&mut self, one: char) {
        self.atom = self.out.len();
        literal(&mut self.out, one);
        self.target = Target::Atom;
    }

    fn run(&mut self) -> Translated {
        while let Some(one) = self.take() {
            match one {
                '\\' => self.escape()?,
                '[' => {
                    self.atom = self.out.len();
                    self.class()?;
                    self.target = Target::Atom;
                }
                '(' => self.group()?,
                ')' => {
                    let Some((local, atom, target)) = self.open.pop() else { return Err("unmatched close parenthesis".to_owned()) };
                    self.out.push(')');
                    (self.local, self.atom, self.target) = (local, atom, target);
                }
                '|' => {
                    self.out.push('|');
                    self.target = Target::Nothing;
                }
                '^' => self.put(if self.local.lines { "(?m:^)" } else { "\\A" }, Target::Anchor),
                '$' => self.put(if self.local.lines { "(?m:$)" } else { "\\Z" }, Target::Anchor),
                '.' => self.put(".", Target::Atom),
                '*' => self.repeat("*")?,
                '+' => self.repeat("+")?,
                '?' => self.repeat("?")?,
                '{' => match self.interval()? {
                    Some(interval) => self.repeat(&interval)?,
                    None => self.put_literal('{'),
                },
                '#' if self.local.extended => while self.take().is_some_and(|one| one != '\n') {},
                one if self.local.extended && one.is_ascii_whitespace() => {}
                one => self.put_literal(one),
            }
        }
        if self.open.is_empty() { Ok(()) } else { Err("end pattern with unmatched parenthesis".to_owned()) }
    }

    /// @param quantifier: how often to repeat the last atom. Another behind it repeats all of it; a `+` keeps it from giving anything back.
    fn repeat(&mut self, quantifier: &str) -> Translated {
        match self.target {
            Target::Nothing => return Err("target of repeat operator is not specified".to_owned()),
            Target::Anchor => return Err("target of repeat operator is invalid".to_owned()),
            Target::Atom => {}
        }
        self.out.push_str(quantifier);
        if self.accept("?") {
            self.out.push('?');
        }
        let start = if !self.out.ends_with("??") && !self.out.ends_with("*?") && self.accept("+") { "(?>" } else { "(?:" };
        self.out.insert_str(self.atom, start);
        self.out.push(')');
        Ok(())
    }

    /// @returns the `{n,m}` whose brace was used up, if it is one.
    fn interval(&mut self) -> Translated<Option<String>> {
        let rest = &self.pattern[self.at..];
        let Some(end) = rest.find('}') else { return Ok(None) };
        let (least, most) = rest[..end].split_once(',').map_or((&rest[..end], None), |(least, most)| (least, Some(most)));
        // @param text: digits, or nothing. @returns whether it is only that.
        let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
        if least.is_empty() || !digits(least) || !most.is_none_or(digits) {
            return Ok(None);
        }
        let least_count = least.parse::<usize>().unwrap_or(usize::MAX);
        let most_count = most.filter(|most| !most.is_empty()).map(|most| most.parse::<usize>().unwrap_or(usize::MAX));
        if least_count > MOST || most_count.is_some_and(|most| most > MOST) {
            return Err("too big number for repeat range".to_owned());
        }
        if most_count.is_some_and(|most| most < least_count) {
            return Err("upper is smaller than lower in repeat range".to_owned());
        }
        let interval = rest[..=end].to_owned();
        self.at += end + 1;
        Ok(Some(format!("{{{interval}")))
    }

    /// @param local: the options inside. @param text: how the group starts. @param target: what it is for a quantifier.
    fn enter(&mut self, local: Local, text: &str, target: Target) {
        self.open.push((self.local, self.out.len(), target));
        self.local = local;
        self.out.push_str(text);
        self.target = Target::Nothing;
    }

    /// Reads what stands behind a `(`.
    fn group(&mut self) -> Translated {
        if self.peek() == Some('*') {
            return Err("undefined callout name".to_owned());
        }
        if !self.accept("?") {
            self.enter(self.local, "(", Target::Atom);
            return Ok(());
        }
        if self.accept("#") {
            let Some(end) = self.pattern[self.at..].find(')') else { return Err("end pattern in group".to_owned()) };
            self.at += end + 1;
            return Ok(());
        }
        for (start, target) in [
            (":", Target::Atom),
            ("=", Target::Anchor),
            ("!", Target::Anchor),
            (">", Target::Atom),
            ("~", Target::Atom),
            ("<=", Target::Anchor),
            ("<!", Target::Anchor),
        ] {
            if self.accept(start) {
                self.enter(self.local, &format!("(?{start}"), target);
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
            let known = match condition.parse::<usize>() {
                Ok(number) => (1..=self.groups).contains(&number),
                Err(_) => self.names.iter().any(|name| name == condition.trim_matches(['<', '>', '\''])),
            };
            if !known {
                return Err("invalid backref number/name".to_owned());
            }
            self.at += end + 1;
            self.enter(self.local, &format!("(?({condition})"), Target::Atom);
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
                Some(one @ ('i' | 's')) => if negative { &mut off } else { &mut on }.push(one),
                Some(end @ (')' | ':')) => {
                    let minus = if off.is_empty() { "" } else { "-" };
                    if end == ':' {
                        self.enter(local, &format!("(?{on}{minus}{off}:"), Target::Atom);
                        return Ok(());
                    }
                    self.local = local;
                    if !on.is_empty() || !off.is_empty() {
                        let _ = write!(self.out, "(?{on}{minus}{off})");
                    }
                    self.target = Target::Nothing;
                    return Ok(());
                }
                Some(_) => return Err("undefined group option".to_owned()),
            }
        }
    }

    /// @param end: what ends the name of the group. Each group goes by its number, as names only matter in what refers to them.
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
        self.at += length + 1;
        self.enter(self.local, "(", Target::Atom);
        Ok(())
    }

    /// @param open: what the name starts with. @returns the group a `\k` or `\g` means.
    fn reference(&mut self, open: char) -> Translated<usize> {
        let end = if open == '<' { '>' } else { '\'' };
        let rest = &self.pattern[self.at..];
        let Some(length) = rest.find(end) else { return Err("invalid group name <>".to_owned()) };
        let name = &rest[..length];
        self.at += length + 1;
        if let Ok(number) = name.parse::<i64>() {
            let number = if number < 0 { number + 1 + self.open_groups() as i64 } else { number };
            return match usize::try_from(number) {
                Ok(number) if number <= self.groups && (number > 0 || name == "0") => Ok(number),
                _ => Err("invalid backref number/name".to_owned()),
            };
        }
        match self.names.iter().rposition(|known| known == name) {
            Some(place) if !name.is_empty() => Ok(place + 1),
            _ => Err(format!("undefined name <{name}> reference")),
        }
    }

    /// @returns how many groups started before this place.
    fn open_groups(&self) -> usize {
        groups(&self.pattern[..self.at]).len()
    }

    /// Reads what stands behind a `\` outside of a class.
    fn escape(&mut self) -> Translated {
        let from = self.at;
        let Some(one) = self.take() else { return Err("end pattern at escape".to_owned()) };
        match one {
            'd' | 'D' | 'w' | 'W' | 's' | 'S' | 'X' | 'R' => self.put(&format!("\\{one}"), Target::Atom),
            'N' => self.put("[^\\n]", Target::Atom),
            'b' | 'B' | 'A' | 'Z' | 'z' | 'G' => self.put(&format!("\\{one}"), Target::Anchor),
            'y' => self.put(SEGMENT, Target::Anchor),
            'Y' => self.put(&format!("(?!{SEGMENT})"), Target::Anchor),
            'K' => self.put("\\K", Target::Atom),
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
                let number = self.reference(open)?;
                self.put(&format!("(?:\\{number})"), Target::Atom);
            }
            'g' if matches!(self.peek(), Some('<' | '\'')) => {
                let open = self.take().unwrap_or('<');
                let number = self.reference(open)?;
                self.put(&format!("\\g<{number}>"), Target::Atom);
            }
            '1'..='9' => {
                let digits = self.pattern[from..].bytes().take_while(u8::is_ascii_digit).count();
                let number = self.pattern[from..from + digits].parse::<usize>().unwrap_or(usize::MAX);
                if number <= self.groups {
                    self.at = from + digits;
                    self.put(&format!("(?:\\{number})"), Target::Atom);
                } else if number <= 9 || one > '7' {
                    return Err("invalid backref number/name".to_owned());
                } else {
                    self.at = from;
                    let one = self.octal(3);
                    self.put_literal(one);
                }
            }
            'p' | 'P' if self.peek() == Some('{') => {
                let property = self.property(one == 'P')?;
                self.put(&property, Target::Atom);
            }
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
        char::from_u32(number).unwrap_or('\u{FFFD}')
    }

    /// @param one: a letter or sign behind a `\`. @returns the character the two stand for.
    fn character(&mut self, one: char) -> char {
        match one {
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            'f' => '\u{C}',
            'v' => '\u{B}',
            'a' => '\u{7}',
            'e' => '\u{1B}',
            '0' => self.octal(2),
            'c' => match self.take() {
                Some('?') => '\u{7F}',
                Some(one) => char::from((one as u32 & 0x1F) as u8),
                None => 'c',
            },
            'x' => {
                let braced = self.accept("{");
                let most = if braced { 8 } else { 2 };
                let digits = self.pattern[self.at..].bytes().take(most).take_while(u8::is_ascii_hexdigit).count();
                let number = u32::from_str_radix(&self.pattern[self.at..self.at + digits], 16).unwrap_or(0);
                self.at += digits;
                if braced {
                    self.accept("}");
                }
                char::from_u32(number).unwrap_or('\u{FFFD}')
            }
            one => one,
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

    /// Reads a class whose `[` was used up.
    fn class(&mut self) -> Translated {
        let missing = || "premature end of char-class".to_owned();
        self.out.push('[');
        if self.accept("^") {
            self.out.push('^');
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
                    let high = match next {
                        '\\' => match self.take().ok_or("end pattern at escape")? {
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
                    continue;
                }
                '\\' => match self.take().ok_or("end pattern at escape")? {
                    next @ ('d' | 'D' | 'w' | 'W' | 's' | 'S') => item = Some(format!("\\{next}")),
                    next @ ('p' | 'P') if self.peek() == Some('{') => item = Some(self.property(next == 'P')?),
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

/// A pattern ready to use.
struct Compiled {
    regex: Regex,
    /// The same for one place only, once it is needed.
    here: OnceCell<Option<Regex>>,
    translated: String,
    flags: Flags,
    /// The names of its groups, `null` for those without.
    names: Vec<Val>,
}

/// @param pattern: jq's pattern. @param flags: its options. @returns it compiled, or what Oniguruma says is wrong.
fn compile(pattern: &str, flags: Flags) -> Translated<Compiled> {
    let named = groups(pattern);
    let mut translator = Translator {
        pattern,
        at: 0,
        out: String::with_capacity(pattern.len() * 2),
        open: Vec::new(),
        local: Local { extended: flags.extended, lines: false },
        atom: 0,
        target: Target::Nothing,
        names: named.iter().map(|name| name.clone().unwrap_or_default()).collect(),
        groups: named.len(),
    };
    translator.run()?;
    let translated = translator.out;
    let regex = match built(&translated, flags) {
        Err(Error::CompileError(why)) if matches!(*why, CompileError::PatternCanNeverMatch) => Regex::new("(?!)"),
        built => built,
    }
    .map_err(|error| error.to_string())?;
    let names = named.into_iter().map(|name| name.map_or(Val::Null, Val::from)).collect();
    Ok(Compiled { regex, here: OnceCell::new(), translated, flags, names })
}

/// @param translated: a pattern in the new syntax. @param flags: its options.
fn built(translated: &str, flags: Flags) -> Result<Regex, Error> {
    let mut builder = RegexBuilder::new(translated);
    builder.oniguruma_mode(true).case_insensitive(flags.ignore_case).dot_matches_new_line(flags.dot_all);
    builder.leftmost_longest(flags.longest).find_not_empty(flags.not_empty).backtrack_limit(RETRIES);
    builder.build()
}

impl Compiled {
    /// @param text: a text. @param at: a place in it. @returns whether the pattern matches nothing at all there.
    fn empty_at(&self, text: &str, at: usize) -> bool {
        let here = self.here.get_or_init(|| built(&format!("\\G(?:{})", self.translated), self.flags).ok());
        let found = here.as_ref().and_then(|here| here.find_from_pos(text, at).ok().flatten());
        found.is_some_and(|found| (found.start(), found.end()) == (at, at))
    }
}

/// A text with a character of three bytes for each byte of those that are not ASCII, and where each byte went. jq looks for
/// a match behind every byte that follows an empty one, even inside a character.
struct Broken {
    text: String,
    places: Vec<usize>,
}

impl Broken {
    /// @param text: a text.
    fn new(text: &str) -> Self {
        let mut broken = Broken { text: String::with_capacity(text.len()), places: Vec::with_capacity(text.len()) };
        for byte in text.bytes() {
            broken.places.push(broken.text.len());
            broken.text.push(if byte.is_ascii() { char::from(byte) } else { '\u{FFFE}' });
        }
        broken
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
    /// @param byte: a place in bytes. @returns how many characters stand before it.
    fn before(&mut self, byte: usize) -> usize {
        if self.ascii {
            return byte;
        }
        let (from, count) = if byte < self.at.0 { (0, 0) } else { self.at };
        let count = count + self.text[from..byte].chars().count();
        self.at = (byte, count);
        count
    }
}

/// @param counter: counts in the text. @param found: a match. @param names: names of the groups. @returns what `match` gives for it.
fn describe(counter: &mut Counter, found: &Captures<str>, names: &[Val]) -> Val {
    let Some(whole) = found.get(0) else { return Val::Null };
    let offset = counter.before(whole.start());
    let mut captures = Vec::with_capacity(names.len());
    for (number, name) in names.iter().enumerate() {
        let name = ("name", name.clone());
        captures.push(match found.get(number + 1) {
            None => object([("offset", Val::Num(-1.0)), ("string", Val::Null), ("length", Val::from(0)), name]),
            Some(part) if part.start() == part.end() => {
                object([("offset", Val::from(counter.before(part.start()))), ("string", Val::from("")), ("length", Val::from(0)), name])
            }
            Some(part) => {
                let offset = counter.before(part.start());
                let length = counter.before(part.end()) - offset;
                object([("offset", Val::from(offset)), ("length", Val::from(length)), ("string", Val::from(part.as_str())), name])
            }
        });
    }
    let length = counter.before(whole.end()) - offset;
    object([
        ("offset", Val::from(offset)),
        ("length", Val::from(length)),
        ("string", Val::from(whole.as_str())),
        ("captures", Val::from(captures)),
    ])
}

/// @param offset: a place in characters. @param names: names of the groups. @returns what `match` gives for an empty match inside a character.
fn nothing(offset: usize, names: &[Val]) -> Val {
    // @param name: name of a group.
    let group = |name: &Val| object([("offset", Val::Num(-1.0)), ("string", Val::Null), ("length", Val::from(0)), ("name", name.clone())]);
    object([
        ("offset", Val::from(offset)),
        ("length", Val::from(0)),
        ("string", Val::from("")),
        ("captures", Val::from(names.iter().map(group).collect::<Vec<_>>())),
    ])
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
        let compiled = self.compiled(pattern, Flags { global: false, ..flags })?;
        if test {
            return compiled.regex.is_match(text).map_or_else(failure, |found| Ok(Val::Bool(found)));
        }
        let mut counter = Counter { text, ascii: text.is_ascii(), at: (0, 0) };
        let mut broken = None;
        let mut found = Vec::new();
        let mut at = 0;
        while at <= text.len() {
            let captures = match compiled.regex.captures_from_pos(text, at) {
                Ok(Some(captures)) => captures,
                Ok(None) => break,
                Err(error) => return failure(error),
            };
            found.push(describe(&mut counter, &captures, &compiled.names));
            let Some(whole) = captures.get(0) else { break };
            if !flags.global {
                break;
            }
            at = whole.end();
            if whole.start() < at {
                continue;
            }
            at += 1;
            while at < text.len() && !text.is_char_boundary(at) {
                let broken = broken.get_or_insert_with(|| Broken::new(text));
                if compiled.empty_at(&broken.text, broken.places[at]) {
                    found.push(nothing(counter.before(whole.end()) + 1, &compiled.names));
                }
                at += 1;
            }
        }
        Ok(Val::from(found))
    }
}
