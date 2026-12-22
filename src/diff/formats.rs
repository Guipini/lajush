//! The formats `diff` takes for groups of lines and for lines, and `-D`, which is made of them.

use std::io::{self, Write};

use super::script::Change;
use super::show::{Page, Side};

/// What a group of lines or a line is, as the place of its format in [`Formats`].
pub(super) const OLD: usize = 0;
pub(super) const NEW: usize = 1;
pub(super) const UNCHANGED: usize = 2;
pub(super) const CHANGED: usize = 3;

/// The formats, by what they are for.
#[derive(Clone, Default)]
pub(super) struct Formats {
    pub groups: [Option<String>; 4],
    pub lines: [Option<String>; 3],
}

/// The lines of both files a group is made of.
type Group = [(usize, usize); 2];

impl Formats {
    /// The formats of `-D`. @param name: the macro.
    pub fn ifdef(name: &str) -> [String; 4] {
        [
            format!("#ifndef {name}\n%<#endif /* ! {name} */\n"),
            format!("#ifdef {name}\n%>#endif /* {name} */\n"),
            "%=".into(),
            format!("#ifndef {name}\n%<#else /* {name} */\n%>#endif /* {name} */\n"),
        ]
    }

    /// Fills in the formats not given.
    pub fn complete(&mut self) {
        for line in &mut self.lines {
            line.get_or_insert_with(|| "%l\n".into());
        }
        let changed = self.groups[CHANGED].clone();
        let old = self.groups[OLD].get_or_insert_with(|| changed.clone().unwrap_or_else(|| "%<".into())).clone();
        let new = self.groups[NEW].get_or_insert_with(|| changed.unwrap_or_else(|| "%>".into())).clone();
        self.groups[UNCHANGED].get_or_insert_with(|| "%=".into());
        self.groups[CHANGED].get_or_insert_with(|| old + &new);
    }

    /// The format of a group. @param of: what the group is.
    fn group(&self, of: usize) -> &[u8] {
        self.groups[of].as_deref().unwrap_or_default().as_bytes()
    }

    /// The format of a line. @param of: what the line is.
    fn line(&self, of: usize) -> &[u8] {
        self.lines[of].as_deref().unwrap_or_default().as_bytes()
    }

    /// Whether files that are the same give no output.
    pub fn quiet_when_same(&self) -> bool {
        let unchanged = self.group(UNCHANGED);
        unchanged.is_empty() || (unchanged == b"%=" && self.line(UNCHANGED).is_empty())
    }

    /// Writes the files. @param page: the output. @param changes: the changes.
    pub fn show<W: Write>(&self, page: &mut Page<W>, changes: &[Change]) -> io::Result<()> {
        let (mut a, mut b) = (0, 0);
        for change in changes {
            let of = match page.sides(&[*change]) {
                (false, false) => continue,
                (true, true) => CHANGED,
                (true, false) => OLD,
                (false, true) => NEW,
            };
            page.begin()?;
            if a < change.a.0 || b < change.b.0 {
                self.write_group(page, true, self.group(UNCHANGED), None, &[(a, change.a.0), (b, change.b.0)])?;
            }
            self.write_group(page, true, self.group(of), None, &[change.a, change.b])?;
            (a, b) = (change.a.1, change.b.1);
        }
        let ends = (page.a.len(), page.b.len());
        if a < ends.0 || b < ends.1 {
            page.begin()?;
            self.write_group(page, true, self.group(UNCHANGED), None, &[(a, ends.0), (b, ends.1)])?;
        }
        Ok(())
    }

    /// Writes a group, up to the byte that ends this part of its format; returns how much of the format was read. @param page: the output. @param shown: whether to write at all. @param format: the format. @param end: the byte that ends it. @param group: the lines.
    fn write_group<W: Write>(&self, page: &mut Page<W>, shown: bool, format: &[u8], end: Option<u8>, group: &Group) -> io::Result<usize> {
        let mut at = 0;
        while at < format.len() && Some(format[at]) != end {
            let (c, next) = (format[at], format.get(at + 1).copied());
            at += 1;
            if c != b'%' {
                if shown {
                    page.put(&[c])?;
                }
                continue;
            }
            let lines = match next {
                Some(b'%') => {
                    if shown {
                        page.put(b"%")?;
                    }
                    at += 1;
                    continue;
                }
                Some(b'<') => (OLD, Side::Old, group[0]),
                Some(b'=') => (UNCHANGED, Side::Old, group[0]),
                Some(b'>') => (NEW, Side::New, group[1]),
                Some(b'(') => {
                    match condition(&format[at + 1..], group) {
                        Some((met, read)) => {
                            at += 1 + read;
                            at += self.write_group(page, shown && met, &format[at..], Some(b':'), group)?;
                            if at < format.len() {
                                at += 1;
                                at += self.write_group(page, shown && !met, &format[at..], Some(b')'), group)?;
                                at += usize::from(at < format.len());
                            }
                        }
                        None if shown => page.put(b"%")?,
                        None => {}
                    }
                    continue;
                }
                _ => {
                    match directive(&format[at..], |letter| value(letter, group)) {
                        Some((text, read)) => {
                            if shown {
                                page.put(&text)?;
                            }
                            at += read;
                        }
                        None if shown => page.put(b"%")?,
                        None => {}
                    }
                    continue;
                }
            };
            at += 1;
            if shown {
                self.write_lines(page, self.line(lines.0), lines.1, lines.2)?;
            }
        }
        Ok(at)
    }

    /// Writes lines. @param page: the output. @param format: their format. @param side: whose they are. @param range: which.
    fn write_lines<W: Write>(&self, page: &mut Page<W>, format: &[u8], side: Side, range: (usize, usize)) -> io::Result<()> {
        let text = page.text(side);
        if range.0 >= range.1 {
            return Ok(());
        }
        if format == b"%L" && page.is_raw() {
            return page.put(text.lines(range.0, range.1));
        }
        if format == b"%l\n" && page.is_raw() {
            let lines = text.lines(range.0, range.1);
            page.put(lines)?;
            return if lines.ends_with(b"\n") { Ok(()) } else { page.put(b"\n") };
        }
        for line in range.0..range.1 {
            let mut at = 0;
            while at < format.len() {
                let (c, next) = (format[at], format.get(at + 1).copied());
                at += 1;
                match (c, next) {
                    (b'%', Some(b'%')) => {
                        page.put(b"%")?;
                        at += 1;
                    }
                    (b'%', Some(b'l' | b'L')) => {
                        page.body(text.body(line), b"")?;
                        if next == Some(b'L') && text.lines(line, line + 1).ends_with(b"\n") {
                            page.put(b"\n")?;
                        }
                        at += 1;
                    }
                    (b'%', _) => match directive(&format[at..], |letter| (letter == b'n').then_some(line + 1)) {
                        Some((shown, read)) => {
                            page.put(&shown)?;
                            at += read;
                        }
                        None => page.put(b"%")?,
                    },
                    _ => page.put(&[c])?,
                }
            }
        }
        Ok(())
    }
}

/// The number a letter stands for: capitals are the second file's. @param letter: the letter. @param group: the lines.
fn value(letter: u8, group: &Group) -> Option<usize> {
    let (from, to) = group[usize::from(letter.is_ascii_uppercase())];
    Some(match letter.to_ascii_lowercase() {
        b'e' => from,
        b'f' => from + 1,
        b'l' => to,
        b'm' => to + 1,
        b'n' => to.saturating_sub(from),
        _ => return None,
    })
}

/// Reads `A=B?` of `%(A=B?T:E)`; returns whether it holds, and how much was read. @param format: what follows the parenthesis. @param group: the lines.
fn condition(format: &[u8], group: &Group) -> Option<(bool, usize)> {
    let mut at = 0;
    let mut values = [0; 2];
    for (number, end) in values.iter_mut().zip(*b"=?") {
        let digits = format[at..].iter().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 {
            *number = std::str::from_utf8(&format[at..at + digits]).ok()?.parse().ok()?;
            at += digits;
        } else {
            *number = value(*format.get(at)?, group)?;
            at += 1;
        }
        if format.get(at) != Some(&end) {
            return None;
        }
        at += 1;
    }
    Some((values[0] == values[1], at))
}

/// Reads a directive that is one character (`%c'x'`) or a number as `printf` writes it; returns what it writes and how much was read. @param format: what follows the percent sign. @param number: what a letter stands for.
fn directive(format: &[u8], number: impl Fn(u8) -> Option<usize>) -> Option<(Vec<u8>, usize)> {
    let flags = format.iter().take_while(|b| b"-'0".contains(b)).count();
    let (left, zero) = (format[..flags].contains(&b'-'), format[..flags].contains(&b'0'));
    let mut at = flags;
    // @param at: where the digits start.
    let digits = |at: usize| format[at..].iter().take_while(|b| b.is_ascii_digit()).count();
    let n = digits(at);
    let width: usize = std::str::from_utf8(&format[at..at + n]).ok()?.parse().unwrap_or(0);
    at += n;
    let mut precision = None;
    if format.get(at) == Some(&b'.') {
        let n = digits(at + 1);
        precision = Some(std::str::from_utf8(&format[at + 1..at + 1 + n]).ok()?.parse().unwrap_or(0));
        at += 1 + n;
    }
    let (kind, letter) = (*format.get(at)?, *format.get(at + 1)?);
    at += 2;
    if kind == b'c' {
        if letter != b'\'' {
            return None;
        }
        let end = format[at..].iter().skip(1).position(|&b| b == b'\'')? + 1;
        // @param b: a byte.
        let octal = |b: &u8| (b'0'..=b'7').contains(b);
        let byte = match &format[at..at + end] {
            [b'\\', value @ ..] if (1..=3).contains(&value.len()) && value.iter().all(octal) => {
                value.iter().fold(0u8, |byte, digit| byte.wrapping_mul(8).wrapping_add(digit - b'0'))
            }
            [c] if *c != b'\'' && *c != b'\\' => *c,
            _ => return None,
        };
        return Some((vec![byte], at + end + 1));
    }
    if !b"doxX".contains(&kind) {
        return None;
    }
    let value = number(letter)?;
    let digits = match kind {
        b'o' => format!("{value:o}"),
        b'x' => format!("{value:x}"),
        b'X' => format!("{value:X}"),
        _ => value.to_string(),
    };
    let digits = match precision {
        Some(0) if value == 0 => String::new(),
        Some(least) => format!("{digits:0>least$}"),
        None if zero && !left => format!("{digits:0>width$}"),
        None => digits,
    };
    Some((if left { format!("{digits:<width$}") } else { format!("{digits:>width$}") }.into_bytes(), at))
}
