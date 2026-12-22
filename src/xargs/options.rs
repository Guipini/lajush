//! The command line of `xargs`.

use super::input::Split;
use crate::getopt::{Item, Spec};

/// What `xargs` accepts.
pub(super) const SPEC: Spec = Spec {
    flags: "0oprtx",
    valued: "ade::i::l::nsEILP",
    long: &[
        ("null", false),
        ("arg-file", true),
        ("delimiter", true),
        ("eof", false),
        ("replace", false),
        ("max-lines", false),
        ("max-args", true),
        ("open-tty", false),
        ("interactive", false),
        ("no-run-if-empty", false),
        ("max-chars", true),
        ("verbose", false),
        ("show-limits", false),
        ("exit", false),
        ("max-procs", true),
        ("process-slot-var", true),
        ("version", false),
        ("help", false),
    ],
    optional: &["eof", "replace", "max-lines"],
};

/// What the options say.
pub(super) struct Options {
    pub split: Split,
    pub max_args: Option<usize>,
    pub max_lines: Option<usize>,
    pub replace: Option<String>,
    pub file: Option<String>,
    pub last: Option<String>,
    pub no_empty: bool,
    pub verbose: bool,
    pub ask: bool,
    pub terminal: bool,
    /// Whether a command line that would be too long is an error, not split.
    pub exact: bool,
    /// The value of `-s` as given, and as read.
    pub max_chars: Option<(String, i64)>,
    /// How many commands run at a time; 0 for no limit.
    pub procs: usize,
    pub slot_var: Option<String>,
    pub show_limits: bool,
}

/// Why nothing is to run.
#[derive(Debug, PartialEq)]
pub(super) enum Stop {
    /// A command line that is wrong: the message, which the usage hint follows.
    Usage(String),
    /// A value that is wrong: the message.
    Value(String),
    Help,
    Version,
}

impl Options {
    /// Reads the options. @param items: them, scanned. @param notes: gets GNU's warnings, a line each.
    pub(super) fn read(items: Vec<Result<Item, String>>, notes: &mut String) -> Result<Self, Stop> {
        let mut o = Self {
            split: Split::Words,
            max_args: None,
            max_lines: None,
            replace: None,
            file: None,
            last: None,
            no_empty: false,
            verbose: false,
            ask: false,
            terminal: false,
            exact: false,
            max_chars: None,
            procs: 1,
            slot_var: None,
            show_limits: false,
        };
        for item in items {
            let (name, value) = match item.map_err(Stop::Usage)? {
                Item::Short(c, value) => (short(c), value),
                Item::Long(name, value) => (name, value),
                Item::Operand(_) => continue,
            };
            o.set(name, value, notes)?;
        }
        if o.last.is_some() && matches!(o.split, Split::By(_)) {
            notes.push_str("xargs: warning: the -E option has no effect if -0 or -d is used.\n\n");
            o.last = None;
        }
        if o.replace.is_some() && o.split == Split::Words {
            o.split = Split::Lines;
        }
        Ok(o)
    }

    /// Takes one option. @param name: its long name, or its letter where the letter alone means it.
    /// @param value: its value. @param notes: as for [`Self::read`].
    fn set(&mut self, name: &str, value: Option<String>, notes: &mut String) -> Result<(), Stop> {
        let text = value.as_deref().unwrap_or_default();
        match name {
            "null" => self.split = Split::By(0),
            "delimiter" => self.split = Split::By(delimiter(text).map_err(Stop::Value)?),
            "arg-file" => self.file = value,
            "eof" => self.last = value.filter(|text| !text.is_empty()),
            "no-run-if-empty" => self.no_empty = true,
            "verbose" => self.verbose = true,
            "interactive" => self.ask = true,
            "open-tty" => self.terminal = true,
            "exit" => self.exact = true,
            "show-limits" => self.show_limits = true,
            "replace" => {
                self.drop_others("--replace/-I/-i", true, true, false, notes);
                self.replace = Some(value.unwrap_or_else(|| "{}".to_owned()));
                self.exact = true;
            }
            "max-lines" | "L" => {
                let (letter, names) = if name == "L" { ('L', "-L") } else { ('l', "--max-lines/-l") };
                let count = value.as_deref().map_or(Ok(1), |text| count(text, letter, 1))?;
                self.drop_others(names, true, false, true, notes);
                self.max_lines = Some(usize::try_from(count).unwrap_or(usize::MAX));
                self.exact = true;
            }
            "max-args" => {
                let count = count(text, 'n', 1)?;
                if count == 1 && self.replace.is_some() {
                    return Ok(());
                }
                self.drop_others("--max-args/-n", false, true, true, notes);
                self.max_args = Some(usize::try_from(count).unwrap_or(usize::MAX));
            }
            "max-chars" => self.max_chars = Some((text.to_owned(), number(text, 's')?)),
            "max-procs" => {
                let count = count(text, 'P', 0)?;
                if count > i64::from(i32::MAX) {
                    return Err(Stop::Usage(format!("value {text} for -P option should be <= {}", i32::MAX)));
                }
                self.procs = usize::try_from(count).unwrap_or_default();
            }
            "process-slot-var" => {
                if text.contains('=') {
                    return Err(Stop::Value("option --process-slot-var may not be set to a value which includes `='".to_owned()));
                }
                self.slot_var = value;
            }
            "version" => return Err(Stop::Version),
            _ => return Err(Stop::Help),
        }
        Ok(())
    }

    /// Drops what an option cannot go with, and says so. @param names: the option's names. @param args: whether it drops `-n`;
    /// @param lines: `-L`; @param replace: `-I`. @param notes: as for [`Self::read`].
    fn drop_others(&mut self, names: &str, args: bool, lines: bool, replace: bool, notes: &mut String) {
        let dropped = [
            ("--max-args", args && self.max_args.take().is_some()),
            ("--max-lines", lines && self.max_lines.take().is_some()),
            ("--replace", replace && self.replace.take().is_some()),
        ];
        for (other, _) in dropped.into_iter().filter(|(_, was_set)| *was_set) {
            notes.push_str(&format!(
                "xargs: warning: options {other} and {names} are mutually exclusive, ignoring previous {other} value\n"
            ));
        }
    }
}

/// The long name of a short option, or its letter if none means the same. @param c: the option.
fn short(c: char) -> &'static str {
    match c {
        '0' => "null",
        'a' => "arg-file",
        'd' => "delimiter",
        'e' | 'E' => "eof",
        'i' | 'I' => "replace",
        'l' => "max-lines",
        'L' => "L",
        'n' => "max-args",
        'o' => "open-tty",
        'p' => "interactive",
        'r' => "no-run-if-empty",
        's' => "max-chars",
        't' => "verbose",
        'P' => "max-procs",
        _ => "exit",
    }
}

/// A number as C reads it: blanks and a sign may come first, and one too large for the machine is the largest.
/// @param text: the value. @param letter: the option.
fn number(text: &str, letter: char) -> Result<i64, Stop> {
    let digits = text.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let (negative, digits) = match digits.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, digits.strip_prefix('+').unwrap_or(digits)),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Stop::Usage(format!("invalid number \"{text}\" for -{letter} option")));
    }
    let size = digits.parse().unwrap_or(i64::MAX);
    Ok(if negative { -size } else { size })
}

/// A number that must not be less than `least`. @param text: the value. @param letter: the option. @param least: the bound.
fn count(text: &str, letter: char, least: i64) -> Result<i64, Stop> {
    let count = number(text, letter)?;
    if count < least {
        return Err(Stop::Usage(format!("value {text} for -{letter} option should be >= {least}")));
    }
    Ok(count)
}

/// The byte `-d` names: one character, or a backslash and a letter, up to three octal digits, or `x` and two hexadecimal ones.
/// @param text: the value.
fn delimiter(text: &str) -> Result<u8, String> {
    let (first, rest) = match text.as_bytes() {
        [byte] => return Ok(*byte),
        [b'\\', first, rest @ ..] => (*first, rest),
        _ => {
            return Err(format!(
                "Invalid input delimiter specification {text}: the delimiter must be either a single character or an escape sequence starting with \\."
            ));
        }
    };
    let (digits, base, most) = match first {
        b'a' => return Ok(7),
        b'b' => return Ok(8),
        b'f' => return Ok(12),
        b'n' => return Ok(b'\n'),
        b'r' => return Ok(b'\r'),
        b't' => return Ok(b'\t'),
        b'v' => return Ok(11),
        b'\\' => return Ok(b'\\'),
        b'x' => (rest, 16, "ff"),
        b'0'..=b'9' => (&text.as_bytes()[1..], 8, "377"),
        _ => return Err(format!("Invalid escape sequence {text} in input delimiter specification.")),
    };
    let valid = digits.iter().take_while(|&&d| char::from(d).is_digit(base)).count();
    let value = digits[..valid].iter().fold(0u32, |v, &d| v.saturating_mul(base) + char::from(d).to_digit(base).unwrap_or(0));
    let wrong = format!("Invalid escape sequence {text} in input delimiter specification;");
    match u8::try_from(value) {
        Err(_) => Err(format!("{wrong} character values must not exceed {most}.")),
        Ok(_) if valid < digits.len() => {
            Err(format!("{wrong} trailing characters {} not recognised.", String::from_utf8_lossy(&digits[valid..])))
        }
        Ok(byte) => Ok(byte),
    }
}
