//! jq 1.7's reader for JSON texts and `--seq`: its states, messages and places, in one pass over the bytes.

use super::stream_parse::{text, unescape};
use super::value::{Literal, Map, Str, Val};
use super::window::{Start, Window, ends_literal};
use super::{RS, Special, number_token, write};
use bytes::Bytes;
use std::rc::Rc;

/// Containers and pending keys that may be open at once, as in jq 1.8; jq 1.7 stops at 256.
const DEPTH_LIMIT: usize = 10_000;

const UNSEPARATED: &str = "Expected separator between values";
const NOT_PAIRS: &str = "Objects must consist of key:value pairs";

/// What one step of the reader gave.
pub(super) enum Read {
    Value(Val),
    Error(String),
    /// An error that `--stream-errors` makes a value.
    Fault(Val),
    /// The input goes on; the reader needs more of it.
    More,
    End,
}

/// An open container; an object holds the key that waits for its value.
enum Frame {
    Array(Vec<Val>),
    Object(Map, Option<Str>),
}

/// How the string at hand was read so far, for one that spans blocks.
#[derive(Clone, Copy)]
struct Kept {
    ascii: bool,
    /// It holds no escape and no control character.
    plain: bool,
}

const FRESH: Kept = Kept { ascii: true, plain: true };

pub(super) struct Reader {
    pub(super) window: Window,
    seq: bool,
    stack: Vec<Frame>,
    depth: usize,
    next: Option<Val>,
    kept: Kept,
    /// `--seq` skips what stands before the first record separator.
    skipping: bool,
    ended: bool,
}

/// @param word: eight bytes. @param byte: the byte to find. @returns the high bit of the first match, and maybe of later bytes.
fn matches(word: u64, byte: u8) -> u64 {
    let zeros = word ^ (u64::from(byte) * 0x0101_0101_0101_0101);
    zeros.wrapping_sub(0x0101_0101_0101_0101) & !zeros
}

/// @param data: bytes. @param at: a place inside a string. @returns the next quote, backslash or control character, or the end.
/// The flag says whether every byte before it is ASCII.
pub(super) fn plain_run(data: &[u8], mut at: usize) -> (usize, bool) {
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let mut high = 0u64;
    while let Some(chunk) = data.get(at..at + 8) {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(chunk);
        let word = u64::from_le_bytes(bytes);
        let controls = word.wrapping_sub(0x2020_2020_2020_2020) & !word;
        let hits = (matches(word, b'"') | matches(word, b'\\') | controls) & HIGH;
        if hits != 0 {
            let before = hits.trailing_zeros() / 8;
            high |= word & HIGH & ((1u64 << (8 * before)) - 1);
            return (at + before as usize, high == 0);
        }
        high |= word & HIGH;
        at += 8;
    }
    let mut ascii = high == 0;
    while let Some(&byte) = data.get(at) {
        if byte == b'"' || byte == b'\\' || byte < 0x20 {
            break;
        }
        ascii &= byte < 0x80;
        at += 1;
    }
    (at, ascii)
}

/// @param token: a literal. @returns the number in it if its double is written as it stands, as most are.
/// A double keeps 15 digits, so more are not looked at. A zero at the end, or four behind the point, are written otherwise.
fn plain_number(token: &[u8]) -> Option<f64> {
    const POWERS: [f64; 16] = [1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15];
    let digits = token.strip_prefix(b"-").unwrap_or(token);
    if digits.len() > 16 {
        return None;
    }
    let mut value = 0u64;
    let mut dot = None;
    for (at, byte) in digits.iter().enumerate() {
        match byte {
            b'0'..=b'9' => value = value * 10 + u64::from(byte - b'0'),
            b'.' if dot.is_none() => dot = Some(at),
            _ => return None,
        }
    }
    let whole = &digits[..dot.unwrap_or(digits.len())];
    if whole.is_empty() || (whole[0] == b'0' && whole.len() > 1) {
        return None;
    }
    let mut number = value as f64;
    if let Some(dot) = dot {
        let fraction = &digits[dot + 1..];
        if matches!(fraction.last(), None | Some(b'0')) || (whole == b"0" && fraction.starts_with(b"0000")) {
            return None;
        }
        number /= POWERS[fraction.len()];
    } else if digits.len() > 15 {
        return None;
    }
    Some(if token.len() > digits.len() { -number } else { number })
}

/// @param text: a number as jq keeps it. @returns its double, which jq makes of 17 digits at most.
fn double(text: &str) -> f64 {
    /// How many digits a double is read from.
    const KEPT: usize = 17;
    if text.len() <= KEPT {
        return text.parse().unwrap_or(f64::NAN);
    }
    let (sign, rest) = text.strip_prefix('-').map_or(("", text), |rest| ("-", rest));
    let (mantissa, exponent) = rest.split_once('E').unwrap_or((rest, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all: Vec<u8> = whole.bytes().chain(fraction.bytes()).skip_while(|digit| *digit == b'0').collect();
    if all.len() <= KEPT {
        return text.parse().unwrap_or(f64::NAN);
    }
    let (kept, cut) = all.split_at(KEPT);
    let mut number = kept.iter().fold(0u64, |number, digit| number * 10 + u64::from(digit - b'0'));
    let above = cut[0] > b'5' || (cut[0] == b'5' && cut[1..].iter().any(|digit| *digit != b'0'));
    if above || (cut[0] == b'5' && number % 2 == 1) {
        number += 1;
    }
    let power = exponent.parse::<i64>().unwrap_or(0) - fraction.len() as i64 + cut.len() as i64;
    format!("{sign}{number}e{power}").parse().unwrap_or(f64::NAN)
}

/// @param token: a literal that is no keyword. @returns the number jq reads from it. jq's parser stops at a NUL.
/// jq compares literals by all their digits, so more than a double keeps stay as they are.
pub(super) fn number(token: &[u8]) -> Option<Val> {
    let token = &token[..memchr::memchr(0, token).unwrap_or(token.len())];
    if let Some(value) = plain_number(token) {
        return Some(Val::Num(value));
    }
    let (end, read) = number_token(token)?;
    let (text, special) = read.filter(|_| end == token.len())?;
    if let Some(special) = special {
        return Some(Val::Num(match special {
            Special::Nan => f64::NAN,
            Special::Inf(false) => f64::INFINITY,
            Special::Inf(true) => f64::NEG_INFINITY,
        }));
    }
    let value = double(&text);
    let mut written = Vec::new();
    write::float(&mut written, value);
    let same = value.is_finite() && text.len() <= 16 && written == text.as_bytes() && text.bytes().filter(u8::is_ascii_digit).count() <= 15;
    Some(if same { Val::Num(value) } else { Val::Literal(Rc::new(Literal { value, text: text.into() })) })
}

/// @param bytes: a string that may not be UTF-8. @returns it as text, as jq reads it.
pub(super) fn lossy(bytes: &[u8]) -> String {
    text(bytes.to_vec())
}

/// @param token: the bytes of a literal. @returns its value, or jq's message.
fn literal(token: &[u8]) -> Result<Val, &'static str> {
    let (word, value) = match token {
        [b't', ..] => (&b"true"[..], Val::from(true)),
        [b'f', ..] => (&b"false"[..], Val::from(false)),
        [b'n', b'u', ..] => (&b"null"[..], Val::Null),
        _ => return number(token).ok_or("Invalid numeric literal"),
    };
    if token == word { Ok(value) } else { Err("Invalid literal") }
}

impl Reader {
    /// @param seq: whether the input is a JSON text sequence.
    pub(super) fn new(seq: bool) -> Self {
        Reader { window: Window::default(), seq, stack: Vec::new(), depth: 0, next: None, kept: FRESH, skipping: seq, ended: false }
    }

    fn reset(&mut self) {
        self.stack.clear();
        self.depth = 0;
        self.next = None;
    }

    /// @param what: jq's message. @param note: what jq adds after the place.
    fn error(&mut self, what: &str, note: &str) -> Read {
        self.reset();
        Read::Error(format!("{what} {}{note}", self.window.place()))
    }

    /// @param what: jq's message for the byte read last. After asking for a separator jq reads on right behind the error all the same.
    fn fail(&mut self, what: &str) -> Read {
        self.window.at = self.window.seen;
        let resync = self.seq && self.window.previous() != RS;
        self.error(what, if resync { " (need RS to resync)" } else { "" })
    }

    /// @param value: a value just read.
    fn place(&mut self, value: Val) -> Result<(), &'static str> {
        if self.next.is_some() {
            return Err(UNSEPARATED);
        }
        self.next = Some(value);
        Ok(())
    }

    /// @returns the next value or error, the end, or the need for more bytes.
    pub(super) fn read(&mut self) -> Read {
        if self.ended {
            return Read::End;
        }
        match self.window.start() {
            Start::Ready => {}
            Start::More => return Read::More,
            Start::BrokenBom if self.seq => {}
            Start::BrokenBom => {
                self.ended = true;
                return Read::Error("Malformed BOM".to_owned());
            }
        }
        loop {
            if self.skipping {
                self.window.at = match memchr::memchr(RS, &self.window.data[self.window.at..]) {
                    Some(far) => {
                        self.skipping = false;
                        self.window.at + far + 1
                    }
                    None => self.window.data.len(),
                };
            }
            let at = self.window.at;
            let Some(&byte) = self.window.data.get(at) else {
                self.window.seen = at;
                return if self.window.last { self.finish(at) } else { Read::More };
            };
            let step = match byte {
                b' ' | b'\t' | b'\r' | b'\n' => {
                    self.window.at += 1;
                    continue;
                }
                RS if self.seq => {
                    self.window.seen = at + 1;
                    let spaced = b" \t\r\n".contains(&self.window.previous());
                    if !spaced && !self.stack.is_empty() {
                        return self.fail("Truncated value");
                    }
                    self.reset();
                    self.window.at += 1;
                    continue;
                }
                b'"' => match self.string() {
                    Ok(step) => step,
                    Err(read) => return read,
                },
                b'[' | b'{' | b':' | b',' | b']' | b'}' => {
                    self.window.at += 1;
                    self.window.seen = self.window.at;
                    self.token(byte)
                }
                _ => match self.literal() {
                    Ok(step) => step,
                    Err(read) => return read,
                },
            };
            if let Err(what) = step {
                return self.fail(what);
            }
            if self.stack.is_empty()
                && let Some(value) = self.next.take()
            {
                return Read::Value(value);
            }
        }
    }

    /// @returns what placing the literal here gave, or a read that ends the step.
    /// A byte that ends a number at the top and fits nowhere is an error of its own; jq drops the number.
    fn literal(&mut self) -> Result<Result<(), &'static str>, Read> {
        let window = &mut self.window;
        let from = window.at;
        let mut end = from + window.scanned.max(1);
        while let Some(&byte) = window.data.get(end)
            && !ends_literal(byte, self.seq)
        {
            end += 1;
        }
        let Some(&byte) = window.data.get(end) else {
            window.seen = end;
            if window.last {
                window.at = end;
                return Err(self.finish(from));
            }
            window.scanned = end - from;
            return Err(Read::More);
        };
        window.scanned = 0;
        window.at = end;
        window.seen = end + 1;
        if byte == RS && self.seq {
            return Err(self.cut(from, end));
        }
        let placed = literal(&window.data[from..end]).and_then(|value| self.place(value));
        Ok(match placed {
            Ok(()) if self.stack.is_empty() && matches!(byte, b':' | b',' | b']' | b'}') => {
                self.next = None;
                self.token(byte)
            }
            placed => placed,
        })
    }

    /// @param from: start of the token. @param end: the record separator that cut it. @returns jq's error for it.
    fn cut(&mut self, from: usize, end: usize) -> Read {
        let is_number = match literal(&self.window.data[from..end]) {
            Ok(value) => value.number().is_some() && self.place(value).is_ok(),
            Err(_) => false,
        };
        let top = is_number && self.stack.is_empty();
        self.fail(if top { "Potentially truncated top-level numeric value" } else { "Truncated value" })
    }

    /// @returns what placing the string here gave, or a read that ends the step. An escaped record separator still cuts the string.
    fn string(&mut self) -> Result<Result<(), &'static str>, Read> {
        let window = &mut self.window;
        let from = window.at + 1;
        let mut end = window.at + window.scanned.max(1);
        let mut kept = std::mem::replace(&mut self.kept, FRESH);
        loop {
            let (stop, ascii) = plain_run(&window.data, end);
            end = stop;
            kept.ascii &= ascii;
            match window.data.get(end) {
                Some(b'"') => break,
                Some(b'\\') => {
                    kept.plain = false;
                    match window.data.get(end + 1) {
                        Some(&RS) if self.seq => end += 1,
                        Some(_) => end += 2,
                        None if window.last => end += 1,
                        None => {
                            window.scanned = end - window.at;
                            window.seen = end + 1;
                            self.kept = kept;
                            return Err(Read::More);
                        }
                    }
                }
                Some(&RS) if self.seq => {
                    window.at = end + 1;
                    window.seen = end + 1;
                    window.scanned = 0;
                    if end > from {
                        return Err(self.cut(from, end));
                    }
                    if !self.stack.is_empty() || matches!(self.next, Some(Val::Num(_) | Val::Literal(_))) {
                        return Err(self.fail("Truncated value"));
                    }
                    self.reset();
                    return Ok(Ok(()));
                }
                Some(_) => {
                    kept.plain = false;
                    end += 1;
                }
                None => {
                    window.seen = end;
                    if !window.last {
                        window.scanned = end - window.at;
                        self.kept = kept;
                        return Err(Read::More);
                    }
                    window.at = end;
                    self.ended = true;
                    return Err(self.error("Unfinished string at EOF", ""));
                }
            }
        }
        window.scanned = 0;
        window.at = end + 1;
        window.seen = end + 1;
        if kept.plain {
            let raw = &window.data[from..end];
            let read = if kept.ascii {
                // SAFETY: every byte of it was found to be ASCII.
                Val::from(unsafe { std::str::from_utf8_unchecked(raw) })
            } else {
                std::str::from_utf8(raw).map_or_else(|_| Val::from(lossy(raw)), Val::from)
            };
            return Ok(self.place(read));
        }
        let mut bytes = Vec::with_capacity(end - from);
        let read = unescape(&window.data[from..end], &mut bytes);
        Ok(read.and_then(|()| self.place(Val::from(text(bytes)))))
    }

    /// @param frame: container to open.
    fn open(&mut self, frame: Frame) -> Result<(), &'static str> {
        if self.depth >= DEPTH_LIMIT {
            return Err("Exceeds depth limit for parsing");
        }
        if self.next.is_some() {
            return Err(UNSEPARATED);
        }
        self.stack.push(frame);
        self.depth += 1;
        Ok(())
    }

    /// @param byte: a bracket, brace, colon or comma.
    fn token(&mut self, byte: u8) -> Result<(), &'static str> {
        match byte {
            b'[' => return self.open(Frame::Array(Vec::new())),
            b'{' => return self.open(Frame::Object(Map::default(), None)),
            b':' => {
                let Some(key) = self.next.take() else { return Err("Expected string key before ':'") };
                let Some(Frame::Object(_, waiting @ None)) = self.stack.last_mut() else { return Err("':' not as part of an object") };
                let Val::Str(key) = key else { return Err("Object keys must be strings") };
                *waiting = Some(key);
                self.depth += 1;
            }
            b',' => {
                let Some(value) = self.next.take() else { return Err("Expected value before ','") };
                match self.stack.last_mut() {
                    None => return Err("',' not as part of an object or array"),
                    Some(Frame::Array(items)) => items.push(value),
                    Some(Frame::Object(map, waiting)) => {
                        let Some(key) = waiting.take() else { return Err(NOT_PAIRS) };
                        map.insert(key, value);
                        self.depth -= 1;
                    }
                }
            }
            b']' => {
                let Some(Frame::Array(items)) = self.stack.last_mut() else { return Err("Unmatched ']'") };
                match self.next.take() {
                    Some(value) => items.push(value),
                    None if !items.is_empty() => return Err("Expected another array element"),
                    None => {}
                }
                self.next = Some(Val::from(std::mem::take(items)));
                self.stack.pop();
                self.depth -= 1;
            }
            _ => {
                let Some(frame) = self.stack.last_mut() else { return Err("Unmatched '}'") };
                match (self.next.take(), frame) {
                    (Some(value), Frame::Object(map, waiting @ Some(_))) => {
                        if let Some(key) = waiting.take() {
                            map.insert(key, value);
                        }
                        self.depth -= 1;
                        self.next = Some(Val::from(std::mem::take(map)));
                    }
                    (Some(_), _) => return Err(NOT_PAIRS),
                    (None, Frame::Object(map, None)) => {
                        if !map.is_empty() {
                            return Err("Expected another key-value pair");
                        }
                        self.next = Some(Val::from(Map::default()));
                    }
                    (None, _) => return Err("Unmatched '}'"),
                }
                self.stack.pop();
                self.depth -= 1;
            }
        }
        Ok(())
    }

    /// @param from: start of the literal that runs to the end, or the end. @returns what jq gives there.
    fn finish(&mut self, from: usize) -> Read {
        self.ended = true;
        if self.skipping {
            return self.error("Unfinished abandoned text at EOF", "");
        }
        if from < self.window.data.len()
            && let Err(what) = literal(&self.window.data[from..]).and_then(|value| self.place(value))
        {
            return self.error(&format!("{what} at EOF"), "");
        }
        if !self.stack.is_empty() {
            return self.error("Unfinished JSON term at EOF", "");
        }
        match self.next.take() {
            Some(Val::Num(_) | Val::Literal(_)) if self.seq => self.error("Potentially truncated top-level numeric value at EOF", ""),
            Some(value) => Read::Value(value),
            None => Read::End,
        }
    }
}

/// @param data: the whole of a JSON text. @returns a reader of it.
fn whole(data: Bytes) -> Reader {
    let mut reader = Reader::new(false);
    reader.window.feed(data);
    reader.window.last = true;
    reader
}

/// @param data: JSON text. @returns the one value in it, or jq's message.
pub(super) fn single(data: &[u8]) -> Result<Val, String> {
    let mut values = many(Bytes::copy_from_slice(data))?;
    match (values.pop(), values.is_empty()) {
        (Some(value), true) => Ok(value),
        (Some(_), false) => Err("Unexpected extra JSON values".to_owned()),
        (None, _) => Err("Expected JSON value".to_owned()),
    }
}

/// @param data: JSON texts. @returns every value in them, or jq's message for the first error.
pub(super) fn many(data: Bytes) -> Result<Vec<Val>, String> {
    let mut reader = whole(data);
    let mut values = Vec::new();
    loop {
        match reader.read() {
            Read::Value(value) | Read::Fault(value) => values.push(value),
            Read::Error(error) => return Err(error),
            Read::More | Read::End => return Ok(values),
        }
    }
}
