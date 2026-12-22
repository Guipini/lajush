//! Splits the input of `xargs` into items, read only as far as the next command needs.

use std::io::{ErrorKind, Read};

use crate::builtin_io::CHUNK;

/// What ends an item.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Split {
    /// Blanks and newlines, with quotes and backslashes.
    Words,
    /// Newlines, with quotes and backslashes (`-I`).
    Lines,
    /// This byte; everything else is taken as it is.
    By(u8),
}

/// One item of the input.
#[derive(Debug, PartialEq)]
pub(super) struct Item {
    pub text: Vec<u8>,
    /// Whether it is the last of its line, which `-L` counts.
    pub ends_line: bool,
}

/// Input that no command line can be made of.
#[derive(Debug, PartialEq)]
pub(super) enum Fault {
    TooLong,
    /// A quote (this one) that its line does not close.
    Quote(u8),
}

/// The input, and what is said of it.
pub(super) struct Input<R> {
    from: R,
    buf: Vec<u8>,
    at: usize,
    end: usize,
    split: Split,
    /// The item that ends the input (`-E`).
    last: Option<Vec<u8>>,
    done: bool,
    /// Whether a NUL was read where none can be passed on.
    pub nul: bool,
}

/// Where the reader stands in a word.
enum At {
    Before,
    Within,
    Escape,
    Quote(u8),
}

impl<R: Read> Input<R> {
    /// @param from: what is read. @param split: what ends an item. @param last: the item that ends the input.
    pub(super) fn new(from: R, split: Split, last: Option<Vec<u8>>) -> Self {
        Self { from, buf: vec![0; CHUNK], at: 0, end: 0, split, last, done: false, nul: false }
    }

    /// The next byte. What cannot be read ends the input, as GNU has it.
    fn byte(&mut self) -> Option<u8> {
        while self.at == self.end {
            match self.from.read(&mut self.buf) {
                Ok(0) => return None,
                Ok(n) => (self.at, self.end) = (0, n),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
        self.at += 1;
        Some(self.buf[self.at - 1])
    }

    /// The next item, or `None` at the end. @param room: the bytes a command line has left; an item takes its length and one more.
    pub(super) fn next(&mut self, room: usize) -> Result<Option<Item>, Fault> {
        if self.done {
            return Ok(None);
        }
        let item = match self.split {
            Split::By(end) => self.ended_by(end, room)?,
            Split::Words | Split::Lines => self.word(room)?,
        };
        self.done |= item.is_none();
        Ok(item)
    }

    /// The next item that this byte ends. @param end: the byte. @param room: as for [`Self::next`].
    fn ended_by(&mut self, end: u8, room: usize) -> Result<Option<Item>, Fault> {
        let mut text = Vec::new();
        loop {
            match self.byte() {
                None if text.is_empty() => return Ok(None),
                Some(b) if b != end => text.push(b),
                _ => break,
            }
            fits(&text, room)?;
        }
        fits(&text, room)?;
        Ok(Some(Item { text, ends_line: true }))
    }

    /// The next word or line, without its quotes. @param room: as for [`Self::next`].
    fn word(&mut self, room: usize) -> Result<Option<Item>, Fault> {
        let mut text = Vec::new();
        let mut at = At::Before;
        loop {
            let Some(b) = self.byte() else {
                self.done = true;
                return match at {
                    At::Quote(q) => Err(Fault::Quote(q)),
                    _ if text.is_empty() => Ok(None),
                    _ => fits(&text, room).map(|()| Some(Item { text, ends_line: true })),
                };
            };
            self.nul |= b == 0;
            at = match (at, b) {
                (At::Before, b' ' | b'\t' | b'\n') => At::Before,
                (At::Quote(q), b'\n') => return Err(Fault::Quote(q)),
                (At::Quote(q), b) if b == q => At::Within,
                (At::Before | At::Within, b'\'' | b'"') => At::Quote(b),
                (At::Before | At::Within, b'\\') => At::Escape,
                (At::Within, b'\n') => break self.finish(text, true, room),
                (At::Within, b' ' | b'\t') if self.split == Split::Words => break self.finish(text, false, room),
                (now, b) => {
                    text.push(b);
                    fits(&text, room)?;
                    if matches!(now, At::Quote(_)) { now } else { At::Within }
                }
            };
        }
    }

    /// The item read, unless it is the one that ends the input.
    /// @param text: the item. @param ends_line: whether a newline ended it. @param room: as for [`Self::next`].
    fn finish(&self, text: Vec<u8>, ends_line: bool, room: usize) -> Result<Option<Item>, Fault> {
        fits(&text, room)?;
        Ok((self.last.as_ref() != Some(&text)).then_some(Item { text, ends_line }))
    }
}

/// @param text: an item, or its start. @param room: the bytes left for it.
fn fits(text: &[u8], room: usize) -> Result<(), Fault> {
    if text.len() < room { Ok(()) } else { Err(Fault::TooLong) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The items of an input, each with `.` after the last of a line. @param split: what ends an item. @param text: the input.
    fn items(split: Split, text: &str) -> Vec<String> {
        let mut input = Input::new(text.as_bytes(), split, Some(b"_".to_vec()));
        let mut found = Vec::new();
        while let Some(item) = input.next(100).unwrap() {
            found.push(String::from_utf8(item.text).unwrap() + if item.ends_line { "." } else { "" });
        }
        found
    }

    #[test]
    fn words_end_at_blanks_and_lines_at_newlines() {
        assert_eq!(items(Split::Words, "a b\n\n 'c d' e\\ f \ng"), ["a", "b.", "c d", "e f", "g."]);
        assert_eq!(items(Split::Lines, " a  b \n\n'c' d\n"), ["a  b .", "c d."]);
        assert_eq!(items(Split::By(b','), "a b,,'c"), ["a b.", ".", "'c."]);
        assert_eq!(items(Split::Words, "a _ b\n"), ["a"]);
        assert_eq!(items(Split::Words, "a '' _"), ["a", "", "_."]);
    }

    #[test]
    fn faults_are_found_where_they_stand() {
        let mut input = Input::new(&b"ab 'c\n"[..], Split::Words, None);
        assert_eq!(input.next(3), Ok(Some(Item { text: b"ab".to_vec(), ends_line: false })));
        assert_eq!(input.next(3), Err(Fault::Quote(b'\'')));
        assert_eq!(Input::new(&b"ab"[..], Split::Words, None).next(2), Err(Fault::TooLong));
    }
}
