//! A file as `diff` reads it: its lines, what two of them are compared by, and which of them do not matter.

use std::borrow::Cow;

use crate::posix_match::Regex;
use crate::utf8::{blank, step};

/// What `diff` does with white space, each kind taking in the ones before it as far as GNU lets them stand together.
#[derive(Clone, Copy, PartialEq, PartialOrd, Debug)]
pub(super) enum Space {
    Counts,
    /// `-E`: a tab is as many spaces as it reaches over.
    Tabs,
    /// `-Z`: none at the end of a line.
    Trailing,
    TabsAndTrailing,
    /// `-b`: any amount is one space, and none at the end.
    Amount,
    /// `-w`: there is none.
    Ignored,
}

/// What two lines are compared by.
#[derive(Clone, Copy, Debug)]
pub(super) struct Rule {
    /// `-i`.
    pub fold: bool,
    pub space: Space,
    pub tab: usize,
}

/// White space, as the C library's `iswspace` in a UTF-8 locale. @param c: a character, or none for a byte that is no part of one.
pub(super) fn is_space(c: Option<char>) -> bool {
    blank(c) || matches!(c, Some('\n' | '\r' | '\u{b}' | '\u{c}' | '\u{2028}' | '\u{2029}'))
}

/// The column after a character that is no tab. @param column: the column before it. @param c: the character, or none for a byte that is no part of one.
pub(super) fn next_column(column: usize, c: Option<char>) -> usize {
    match c {
        Some('\u{8}') => column.saturating_sub(1),
        Some('\r') => 0,
        Some('\u{ad}') => column + 1,
        Some(c) if c.is_ascii() => column + usize::from(!c.is_ascii_control()),
        Some(c) => column + crate::wc::display_width(c) as usize,
        None => column + 1,
    }
}

/// A character as `-i` compares it: the one the C library's `towlower` gives. @param c: a character.
pub(super) fn lower(c: char) -> char {
    if c.is_ascii() { c.to_ascii_lowercase() } else { c.to_lowercase().next().unwrap_or(c) }
}

impl Rule {
    /// Whether lines are compared byte by byte.
    pub fn is_plain(&self) -> bool {
        !self.fold && self.space == Space::Counts
    }

    /// Writes down what a line is compared by. @param line: the line, without its newline. @param key: where to write, after what is there.
    pub fn key(&self, line: &[u8], key: &mut Vec<u8>) {
        let has_reach = matches!(self.space, Space::Tabs | Space::TabsAndTrailing) && line.contains(&b'\t');
        if line.is_ascii() && !has_reach {
            return self.ascii_key(line, key);
        }
        let start = key.len();
        let (mut at, mut column, mut gap, mut solid) = (0, 0, false, start);
        while at < line.len() {
            let (n, c) = step(&line[at..]);
            let bytes = &line[at..at + n];
            at += n;
            let space = is_space(c);
            match self.space {
                Space::Ignored if space => continue,
                Space::Amount if space => {
                    gap = true;
                    continue;
                }
                Space::Tabs | Space::TabsAndTrailing if c == Some('\t') => {
                    let reach = self.tab - column % self.tab;
                    key.resize(key.len() + reach, b' ');
                    column += reach;
                    continue;
                }
                _ => {}
            }
            if std::mem::take(&mut gap) {
                key.push(b' ');
            }
            match c {
                Some(c) if self.fold => key.extend_from_slice(lower(c).encode_utf8(&mut [0; 4]).as_bytes()),
                _ => key.extend_from_slice(bytes),
            }
            column = next_column(column, c);
            if !space {
                solid = key.len();
            }
        }
        if matches!(self.space, Space::Trailing | Space::TabsAndTrailing) {
            key.truncate(solid);
        }
    }

    /// [`Rule::key`] for a line of ASCII with no tab that reaches over columns. @param line: the line. @param key: where to write.
    fn ascii_key(&self, line: &[u8], key: &mut Vec<u8>) {
        let start = key.len();
        // @param b: a byte.
        let is_white = |b: &u8| matches!(b, b'\t'..=b'\r' | b' ');
        let end = if self.space >= Space::Trailing { line.iter().rposition(|b| !is_white(b)).map_or(0, |at| at + 1) } else { line.len() };
        match self.space {
            Space::Ignored => key.extend(line[..end].iter().filter(|b| !is_white(b))),
            Space::Amount => {
                let mut gap = false;
                for b in &line[..end] {
                    let white = is_white(b);
                    if !white || !gap {
                        key.push(if white { b' ' } else { *b });
                    }
                    gap = white;
                }
            }
            Space::Counts | Space::Tabs | Space::Trailing | Space::TabsAndTrailing => key.extend_from_slice(&line[..end]),
        }
        if self.fold {
            key[start..].make_ascii_lowercase();
        }
    }
}

/// The lines whose changes do not matter: `-B` and `-I`.
pub(super) struct Trifles {
    /// Blank lines: empty ones, or ones of white space alone where that does not count at their end.
    pub blank: bool,
    pub space: Space,
    pub like: Option<Regex>,
}

impl Trifles {
    /// Whether a line is one. @param line: the line, without its newline.
    pub fn cover(&self, line: &[u8]) -> bool {
        let is_blank = || line.is_empty() || (self.space >= Space::Trailing && is_white(line));
        (self.blank && is_blank()) || self.like.as_ref().is_some_and(|like| like.is_match(line))
    }
}

/// Whether text is white space alone. @param text: the text.
fn is_white(text: &[u8]) -> bool {
    let mut at = 0;
    while at < text.len() {
        let (n, c) = step(&text[at..]);
        if !is_space(c) {
            return false;
        }
        at += n;
    }
    true
}

/// A file's bytes, and where its lines start.
pub(super) struct Text<'a> {
    pub bytes: Cow<'a, [u8]>,
    /// The start of each line, and the end of the last.
    pub starts: Vec<usize>,
}

impl<'a> Text<'a> {
    /// @param bytes: the whole file.
    pub fn new(bytes: Cow<'a, [u8]>) -> Self {
        let mut starts = Vec::with_capacity(bytes.len() / 32 + 2);
        starts.push(0);
        starts.extend(memchr::memchr_iter(b'\n', &bytes).map(|at| at + 1));
        if starts[starts.len() - 1] != bytes.len() {
            starts.push(bytes.len());
        }
        Text { bytes, starts }
    }

    /// How many lines there are.
    pub fn len(&self) -> usize {
        self.starts.len() - 1
    }

    /// Whether the last line has no newline.
    pub fn is_cut(&self) -> bool {
        self.bytes.last().is_some_and(|&last| last != b'\n')
    }

    /// Lines as they stand in the file. @param from: the first, counted from 0. @param to: the one after the last.
    pub fn lines(&self, from: usize, to: usize) -> &[u8] {
        &self.bytes[self.starts[from]..self.starts[to]]
    }

    /// A line without its newline. @param at: which, counted from 0.
    pub fn body(&self, at: usize) -> &[u8] {
        let line = self.lines(at, at + 1);
        line.strip_suffix(b"\n").unwrap_or(line)
    }
}

/// A file without the carriage returns that end its lines (`--strip-trailing-cr`). @param bytes: the file.
pub(super) fn without_returns(bytes: Vec<u8>) -> Vec<u8> {
    let mut kept = Vec::with_capacity(bytes.len());
    let mut from = 0;
    for newline in memchr::memchr_iter(b'\n', &bytes) {
        if newline > from && bytes[newline - 1] == b'\r' {
            kept.extend_from_slice(&bytes[from..newline - 1]);
            from = newline;
        }
    }
    if from == 0 {
        return bytes;
    }
    kept.extend_from_slice(&bytes[from..]);
    kept
}
