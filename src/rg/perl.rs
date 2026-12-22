//! `rg -P`: Perl's syntax as PCRE2 reads it, put into the words of the `fancy-regex` crate.

use fancy_regex::{BytesMode, Regex, RegexBuilder};
use grep_matcher::{Captures, Match, Matcher};

/// What `\h` stands for: a space within a line.
const BLANK: &str = r"\t \x{A0}\x{1680}\x{180E}\x{2000}-\x{200A}\x{202F}\x{205F}\x{3000}";
/// What `\v` stands for: what ends a line.
const VERTICAL: &str = r"\n\x0B\x0C\r\x{85}\x{2028}\x{2029}";

/// Starts the message for a pattern that is right, but that only PCRE2 itself can search for.
pub(crate) const UNKNOWN: &str = "-P: lajush does not know ";
/// So many steps back a search may take, as in PCRE2.
const STEPS: usize = 10_000_000;

/// How a pattern is meant.
#[derive(Clone, Copy, Default)]
pub(crate) struct Meant {
    pub(crate) fixed: bool,
    pub(crate) ignore_case: bool,
    pub(crate) smart_case: bool,
    pub(crate) line: bool,
    pub(crate) word: bool,
    pub(crate) dot_all: bool,
    pub(crate) crlf: bool,
    pub(crate) ascii: bool,
}

/// A pattern in Perl's syntax.
#[derive(Clone, Debug)]
pub(crate) struct Perl {
    regex: Regex,
}

/// The parts of a match, the whole of it first.
#[derive(Debug)]
pub(crate) struct Parts(Vec<Option<Match>>);

impl Captures for Parts {
    fn len(&self) -> usize {
        self.0.len()
    }

    /// @param i: the number of a part.
    fn get(&self, i: usize) -> Option<Match> {
        self.0.get(i).copied().flatten()
    }
}

impl Perl {
    /// @param patterns: any of which may match. @param meant: how they are meant.
    pub(crate) fn new(patterns: &[String], meant: Meant) -> Result<Self, String> {
        let mut capitals = false;
        let mut names = Vec::new();
        let mut parts = Vec::with_capacity(patterns.len());
        for pattern in patterns {
            let out = String::with_capacity(pattern.len() + 8);
            let mut reader = Reader { rest: pattern.chars().peekable(), out, capitals: false, names: std::mem::take(&mut names) };
            if meant.fixed {
                reader.out = fancy_regex::escape(pattern).into_owned();
                reader.capitals = pattern.chars().any(char::is_uppercase);
            } else {
                reader.run()?;
            }
            capitals |= reader.capitals;
            names = reader.names;
            parts.push(reader.out);
        }
        let mut whole = if let [one] = &parts[..] { one.clone() } else { format!("(?:{})", parts.join(")|(?:")) };
        if meant.line {
            whole = format!("(?m:^)(?:{whole})(?m:$)");
        } else if meant.word {
            whole = format!(r"(?<!\w)(?:{whole})(?!\w)");
        }
        let mut builder = RegexBuilder::new(&whole);
        builder.multi_line(true).crlf(meant.crlf).dot_matches_new_line(meant.dot_all).unicode_mode(!meant.ascii);
        builder.bytes_mode(if meant.ascii { BytesMode::Ascii } else { BytesMode::Unicode });
        builder.backtrack_limit(STEPS).case_insensitive(meant.ignore_case || (meant.smart_case && !capitals));
        let regex = builder.build().map_err(|e| match e {
            fancy_regex::Error::CompileError(e) if matches!(*e, fancy_regex::CompileError::FeatureNotYetSupported(_)) => {
                format!("{UNKNOWN}{}", e.to_string().trim_start_matches("Regex uses currently unimplemented feature: "))
            }
            e => format!("PCRE2: error compiling pattern: {e}"),
        })?;
        Ok(Self { regex })
    }
}

impl Matcher for Perl {
    type Captures = Parts;
    type Error = String;

    /// @param haystack: what is searched. @param at: where to start.
    fn find_at(&self, haystack: &[u8], at: usize) -> Result<Option<Match>, String> {
        let found = self.regex.find_from_pos(haystack, at).map_err(|e| format!("PCRE2: error matching: {e}"))?;
        Ok(found.map(|found| Match::new(found.start(), found.end())))
    }

    fn new_captures(&self) -> Result<Parts, String> {
        Ok(Parts(vec![None; self.regex.captures_len()]))
    }

    fn capture_count(&self) -> usize {
        self.regex.captures_len()
    }

    /// @param name: that of a group.
    fn capture_index(&self, name: &str) -> Option<usize> {
        self.regex.capture_names().position(|known| known == Some(name))
    }

    /// @param haystack: what is searched. @param at: where to start. @param caps: gets the parts of the match.
    fn captures_at(&self, haystack: &[u8], at: usize, caps: &mut Parts) -> Result<bool, String> {
        let found = self.regex.captures_from_pos(haystack, at).map_err(|e| format!("PCRE2: error matching: {e}"))?;
        let Some(found) = found else { return Ok(false) };
        for (number, part) in caps.0.iter_mut().enumerate() {
            *part = found.get(number).map(|part| Match::new(part.start(), part.end()));
        }
        Ok(true)
    }
}

/// Reads a pattern of PCRE2 and writes the same for `fancy-regex`, where the two differ.
struct Reader<'a> {
    rest: std::iter::Peekable<std::str::Chars<'a>>,
    out: String,
    /// Whether a capital stands in it that is no part of an escape.
    capitals: bool,
    /// The names of groups so far.
    names: Vec<String>,
}

impl Reader<'_> {
    fn run(&mut self) -> Result<(), String> {
        while let Some(one) = self.rest.next() {
            match one {
                '\\' => self.escape(false)?,
                '[' => self.class()?,
                '(' if self.rest.peek() == Some(&'?') => self.group()?,
                '{' => self.repeats()?,
                _ => self.put(one),
            }
        }
        Ok(())
    }

    /// How often something repeats, or a brace that says nothing of the kind.
    fn repeats(&mut self) -> Result<(), String> {
        let inside: String = self.rest.clone().take_while(|one| *one != '}').collect();
        let ends =
            inside.split_once(',').and_then(|(least, most)| Some((least.trim().parse::<u32>().ok()?, most.trim().parse::<u32>().ok()?)));
        if ends.is_some_and(|(least, most)| least > most) {
            return Err("PCRE2: error compiling pattern: numbers out of order in {} quantifier".to_owned());
        }
        self.out.push('{');
        Ok(())
    }

    /// @param one: a character that stands as it is.
    fn put(&mut self, one: char) {
        self.capitals |= one.is_uppercase();
        self.out.push(one);
    }

    /// @param one: a character that stands for itself.
    fn literal(&mut self, one: char) {
        self.capitals |= one.is_uppercase();
        match one {
            '<' | '>' => self.out.push(one),
            _ if one.is_ascii_punctuation() => self.out.extend(['\\', one]),
            _ if one.is_ascii_alphanumeric() || !one.is_ascii() => self.out.push(one),
            _ => self.out.push_str(&format!(r"\x{{{:X}}}", one as u32)),
        }
    }

    /// Takes what stands in braces, if a brace comes next.
    fn braced(&mut self) -> Option<String> {
        self.rest.next_if_eq(&'{')?;
        Some(self.rest.by_ref().take_while(|one| *one != '}').collect())
    }

    /// What follows a backslash. @param inside: whether it stands in a class.
    fn escape(&mut self, inside: bool) -> Result<(), String> {
        let Some(one) = self.rest.next() else { return Err("PCRE2: error compiling pattern: \\ at end of pattern".to_owned()) };
        // @param set: what a class holds. @param not: whether all else is meant.
        let class = |set: &str, not: bool| format!("[{}{set}]", if not { "^" } else { "" });
        match one {
            'Q' => {
                let mut quoted = String::new();
                for one in self.rest.by_ref() {
                    quoted.push(one);
                    if let Some(whole) = quoted.strip_suffix("\\E") {
                        quoted.truncate(whole.len());
                        break;
                    }
                }
                quoted.chars().for_each(|one| self.literal(one));
            }
            'E' => {}
            'h' | 'H' => self.out.push_str(&class(BLANK, one == 'H')),
            'v' | 'V' => self.out.push_str(&class(VERTICAL, one == 'V')),
            'e' => self.out.push_str(r"\x1B"),
            'a' => self.out.push_str(r"\x07"),
            'c' => match self.rest.next() {
                Some(key) if key.is_ascii() => self.out.push_str(&format!(r"\x{:02X}", (key.to_ascii_uppercase() as u8) ^ 0x40)),
                _ => return Err(r"PCRE2: error compiling pattern: \c at end of pattern".to_owned()),
            },
            'o' => {
                let digits = self.braced().unwrap_or_default();
                let code = u32::from_str_radix(&digits, 8)
                    .map_err(|_| r"PCRE2: error compiling pattern: \o is not followed by an octal number")?;
                self.out.push_str(&format!(r"\x{{{code:X}}}"));
            }
            '0' => self.octal(0),
            '1'..='7' if inside => self.octal(one as u32 - 48),
            'g' => match (self.braced(), self.rest.peek()) {
                (Some(name), _) => self.out.push_str(&format!(r"\k<{name}>")),
                (None, Some('<' | '\'')) => self.out.push_str(r"\g"),
                _ => {
                    let mut number = String::new();
                    while let Some(digit) = self.rest.next_if(|one| one.is_ascii_digit() || (number.is_empty() && *one == '-')) {
                        number.push(digit);
                    }
                    self.out.push_str(&format!(r"\k<{number}>"));
                }
            },
            'k' => match self.braced() {
                Some(name) => self.out.push_str(&format!(r"\k<{name}>")),
                None => self.out.push_str(r"\k"),
            },
            'X' => return Err(format!(r"{UNKNOWN}\X")),
            '<' | '>' => self.out.push(one),
            _ if one.is_ascii_alphanumeric() => self.out.extend(['\\', one]),
            _ => self.literal(one),
        }
        Ok(())
    }

    /// A character by up to two more octal digits. @param code: what the first one says.
    fn octal(&mut self, mut code: u32) {
        for _ in 0..2 {
            let Some(digit) = self.rest.next_if(|one| matches!(one, '0'..='7')) else { break };
            code = code * 8 + (digit as u32 - 48);
        }
        self.out.push_str(&format!(r"\x{{{code:X}}}"));
    }

    /// A class, whose `[` has been read: within it `[`, `&&` and `~~` stand for themselves.
    fn class(&mut self) -> Result<(), String> {
        self.out.push('[');
        if self.rest.next_if_eq(&'^').is_some() {
            self.out.push('^');
        }
        if self.rest.next_if_eq(&']').is_some() {
            self.out.push_str(r"\]");
        }
        while let Some(one) = self.rest.next() {
            match one {
                ']' => {
                    self.out.push(']');
                    return Ok(());
                }
                '\\' if self.rest.next_if_eq(&'b').is_some() => self.out.push_str(r"\x08"),
                '\\' => self.escape(true)?,
                '[' if self.rest.peek() == Some(&':') => {
                    self.out.push('[');
                    for one in self.rest.by_ref() {
                        self.out.push(one);
                        if one == ']' {
                            break;
                        }
                    }
                }
                '[' | '&' | '~' => self.out.extend(['\\', one]),
                _ => self.put(one),
            }
        }
        Err("PCRE2: error compiling pattern: missing terminating ] for character class".to_owned())
    }

    /// A group that starts with `(?`, of which the `(` has been read.
    fn group(&mut self) -> Result<(), String> {
        let mut ahead = self.rest.clone();
        ahead.next();
        let next = ahead.next();
        // @param from: what follows `(?`, up to the end of the group. @returns whom it calls.
        let called = |from: &mut std::iter::Peekable<std::str::Chars<'_>>| from.take_while(|one| *one != ')').collect::<String>();
        let call = match next {
            Some('#') => {
                self.rest.by_ref().find(|one| *one == ')');
                return Ok(());
            }
            Some('|') => return Err(format!("{UNKNOWN}(?|…)")),
            Some('R') => Some("0".to_owned()),
            Some('&') => Some(called(&mut ahead)),
            Some(digit) if digit.is_ascii_digit() || (matches!(digit, '+' | '-') && ahead.peek().is_some_and(char::is_ascii_digit)) => {
                Some(format!("{digit}{}", called(&mut ahead)))
            }
            _ => None,
        };
        let mut name = self.rest.clone();
        name.next();
        name.next_if_eq(&'P');
        if let Some(end) =
            name.next().and_then(|start| [('<', '>'), ('\'', '\'')].into_iter().find(|(open, _)| *open == start)).map(|(_, end)| end)
            && !matches!(name.peek(), Some('=' | '!'))
        {
            let name = name.take_while(|one| *one != end).collect();
            if self.names.contains(&name) {
                let why = "two named subpatterns have the same name (PCRE2_DUPNAMES not set)";
                return Err(format!("PCRE2: error compiling pattern: {why}"));
            }
            self.names.push(name);
        }
        match call {
            Some(whom) => {
                self.rest.by_ref().find(|one| *one == ')');
                self.out.push_str(&format!(r"\g<{whom}>"));
            }
            None => self.out.push('('),
        }
        Ok(())
    }
}
