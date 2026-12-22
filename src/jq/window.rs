//! The part of the input that jq's readers still have to look at, with jq's line and column in it.

use bytes::{Buf, Bytes, BytesMut};

const BOM: &[u8] = b"\xef\xbb\xbf";

/// What stands at the start of the input.
#[derive(PartialEq)]
pub(super) enum Start {
    /// The input may begin; a byte order mark was skipped.
    Ready,
    /// More bytes have to come first.
    More,
    /// Only part of a byte order mark.
    BrokenBom,
}

#[derive(Default)]
pub(super) struct Window {
    pub(super) data: Bytes,
    /// Where the next token starts.
    pub(super) at: usize,
    /// How far the bytes were looked at: past the one that ended the last value.
    pub(super) seen: usize,
    /// How much of the token at `at` was looked at before the bytes ran out.
    pub(super) scanned: usize,
    /// Nothing follows `data`.
    pub(super) last: bool,
    /// The byte before `data`.
    before: u8,
    /// Where `data` starts in the whole input.
    base: usize,
    /// How much of the byte order mark was read.
    bom: usize,
    /// jq's line, counted from 0, and column at byte `mark`.
    mark: usize,
    line: usize,
    column: usize,
}

impl Window {
    /// @param block: the bytes that follow. A token that spans many blocks is copied once in a while, not once a block.
    pub(super) fn feed(&mut self, block: Bytes) {
        self.move_mark(self.at);
        self.before = self.previous();
        let mut rest = std::mem::take(&mut self.data);
        rest.advance(self.at);
        self.data = if rest.is_empty() {
            block
        } else {
            let mut joined = match rest.try_into_mut() {
                Ok(joined) => joined,
                Err(rest) => {
                    let mut joined = BytesMut::with_capacity(2 * (rest.len() + block.len()));
                    joined.extend_from_slice(&rest);
                    joined
                }
            };
            joined.extend_from_slice(&block);
            joined.freeze()
        };
        self.base += self.at;
        self.seen -= self.at;
        self.mark = 0;
        self.at = 0;
    }

    /// @returns the byte before the token at `at`.
    pub(super) fn previous(&self) -> u8 {
        match self.at.checked_sub(1) {
            Some(before) => self.data[before],
            None => self.before,
        }
    }

    /// @returns how many bytes of the whole input were looked at.
    pub(super) fn reached(&self) -> usize {
        self.base + self.seen
    }

    /// @returns how many bytes of the whole input were read.
    pub(super) fn end(&self) -> usize {
        self.base + self.data.len()
    }

    /// @param to: place in the whole input to read on from; the bytes before it are never scanned.
    pub(super) fn skip_to(&mut self, to: usize) {
        self.move_mark(self.seen);
        self.at = to - self.base;
        self.seen = self.at;
        self.mark = self.at;
        self.scanned = 0;
    }

    /// Skips a byte order mark, which jq counts in no column.
    pub(super) fn start(&mut self) -> Start {
        while self.bom < BOM.len() {
            match self.data.get(self.at) {
                Some(byte) if *byte == BOM[self.bom] => {
                    self.bom += 1;
                    self.at += 1;
                    self.seen = self.at;
                    self.mark = self.at;
                }
                Some(_) => {
                    let broken = self.bom != 0;
                    self.bom = BOM.len();
                    return if broken { Start::BrokenBom } else { Start::Ready };
                }
                None => return if self.last { Start::Ready } else { Start::More },
            }
        }
        Start::Ready
    }

    /// @param to: byte the line and column are to be known at.
    fn move_mark(&mut self, to: usize) {
        let passed = &self.data[self.mark..to];
        match memchr::memrchr(b'\n', passed) {
            Some(last) => {
                self.line += memchr::memchr_iter(b'\n', passed).count();
                self.column = passed.len() - last - 1;
            }
            None => self.column += passed.len(),
        }
        self.mark = to;
    }

    /// @returns jq's words for the place of the byte looked at last.
    pub(super) fn place(&mut self) -> String {
        self.move_mark(self.seen);
        format!("at line {}, column {}", self.line + 1, self.column)
    }
}

/// @param byte: input byte. @param seq: whether a record separator is one. @returns whether it ends a literal.
pub(super) fn ends_literal(byte: u8, seq: bool) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'[' | b']' | b'{' | b'}' | b',' | b':' | b'"') || (seq && byte == super::RS)
}
