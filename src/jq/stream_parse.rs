//! jq's reader for `--stream` and `--stream-errors`: one state machine, with jq's states and messages.

use super::RS;
use super::read::{Read, number};
use super::value::{Map, Val};
use super::window::{Start, Window, ends_literal};

/// The token read last inside the open container.
#[derive(Clone, Copy, PartialEq)]
enum Seen {
    Nothing,
    OpenArray,
    OpenObject,
    Colon,
    Comma,
    Value,
}

/// One path component: an array index, an object key, or an object still waiting for its key.
enum Slot {
    Index(usize),
    Key(Val),
    NoKey,
}

/// A leaf read but not placed yet.
struct Leaf {
    value: Val,
    string: bool,
}

/// Events a separator or close produced: a leaf to emit first, then the path of a closed container.
struct Output {
    path: Val,
    leaf: Option<Val>,
    closes: bool,
}

pub(super) struct Reader {
    pub(super) window: Window,
    /// `--seq`: record separators stand between the values.
    seq: bool,
    /// `--stream-errors`: an error is an event too.
    errors: bool,
    before_rs: bool,
    /// Inside a string; the window then starts after its quote.
    string: bool,
    path: Vec<Slot>,
    seen: Seen,
    next: Option<Leaf>,
    output: Option<Output>,
    /// jq decides between `null` and `nan` by the second byte of its token buffer, which outlives a token.
    second: u8,
    ended: bool,
}

/// @param data: string bytes. @param at: index of four hex digits. @returns the code they write.
fn hex(data: &[u8], at: usize) -> Option<u32> {
    let mut code = 0;
    for byte in data.get(at..at + 4)? {
        code = code * 16 + char::from(*byte).to_digit(16)?;
    }
    Some(code)
}

/// @param out: buffer to add to. @param code: code point, surrogates included, as jq encodes it.
fn push_code(out: &mut Vec<u8>, code: u32) {
    // @param shift: bit offset of the six bits that a continuation byte holds.
    let tail = |shift: u32| 0x80 | ((code >> shift) & 0x3f) as u8;
    match code {
        0..=0x7f => out.push(code as u8),
        0x80..=0x7ff => out.extend([0xc0 | (code >> 6) as u8, tail(0)]),
        0x800..=0xffff => out.extend([0xe0 | (code >> 12) as u8, tail(6), tail(0)]),
        _ => out.extend([0xf0 | (code >> 18) as u8, tail(12), tail(6), tail(0)]),
    }
}

/// @param raw: string bytes between the quotes. @param out: decoded bytes. @returns jq's message for a bad string.
pub(super) fn unescape(raw: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
    let mut i = 0;
    loop {
        let from = i;
        while i < raw.len() && raw[i] != b'\\' && raw[i] >= 0x20 {
            i += 1;
        }
        out.extend_from_slice(&raw[from..i]);
        let Some(&byte) = raw.get(i) else { return Ok(()) };
        if byte != b'\\' {
            return Err("Invalid string: control characters from U+0000 through U+001F must be escaped");
        }
        i += 1;
        let Some(&escape) = raw.get(i) else { return Err("Expected escape character at end of string") };
        i += 1;
        match escape {
            _ if b"\\\"/".contains(&escape) => out.push(escape),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b't' => out.push(b'\t'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b'u' => {
                if i + 4 > raw.len() {
                    return Err("Invalid \\uXXXX escape");
                }
                let Some(mut code) = hex(raw, i) else { return Err("Invalid characters in \\uXXXX escape") };
                i += 4;
                if (0xd800..0xdc00).contains(&code) {
                    let low = if raw.get(i..i + 2) == Some(b"\\u") { hex(raw, i + 2) } else { None };
                    match low {
                        Some(low) if (0xdc00..0xe000).contains(&low) => code = 0x10000 + ((code - 0xd800) << 10 | (low - 0xdc00)),
                        _ => return Err("Invalid \\uXXXX\\uXXXX surrogate pair escape"),
                    }
                    i += 6;
                }
                push_code(out, code);
            }
            _ => return Err("Invalid escape"),
        }
    }
}

/// @param bytes: decoded string. @returns it as text, with one U+FFFD for each sequence jq cannot decode.
pub(super) fn text(bytes: Vec<u8>) -> String {
    let bytes = match String::from_utf8(bytes) {
        Ok(text) => return text,
        Err(error) => error.into_bytes(),
    };
    let mut out = String::with_capacity(bytes.len());
    let mut rest = &bytes[..];
    while let Some(&first) = rest.first() {
        let width = match first {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => 1,
        };
        let mut end = 1;
        if width > rest.len() {
            end = rest.len();
        }
        while end < width && matches!(rest.get(end), Some(0x80..=0xbf)) {
            end += 1;
        }
        match std::str::from_utf8(&rest[..end]) {
            Ok(good) => out.push_str(good),
            Err(_) => out.push(char::REPLACEMENT_CHARACTER),
        }
        rest = &rest[end..];
    }
    out
}

/// @param of: a value. @returns its paths and leaves, as jq reads them from its JSON.
pub(super) fn events(of: &Val) -> Vec<Val> {
    let mut reader = Reader::new(false, false);
    reader.window.feed(of.json().into());
    reader.window.last = true;
    let mut events = Vec::new();
    while let Read::Value(event) = reader.read() {
        events.push(event);
    }
    events
}

impl Reader {
    /// @param seq: `--seq`. @param errors: `--stream-errors`.
    pub(super) fn new(seq: bool, errors: bool) -> Self {
        Reader {
            window: Window::default(),
            seq,
            errors,
            before_rs: seq,
            string: false,
            path: Vec::new(),
            seen: Seen::Nothing,
            next: None,
            output: None,
            second: 0,
            ended: false,
        }
    }

    /// @returns the path so far as a JSON array.
    fn path(&self) -> Val {
        let mut path = Vec::with_capacity(self.path.len());
        for slot in &self.path {
            path.push(match slot {
                Slot::Index(index) => Val::from(*index),
                Slot::Key(key) => key.clone(),
                Slot::NoKey => Val::Null,
            });
        }
        Val::from(path)
    }

    /// @param what: jq's message. @param note: whether jq adds its resync note under `--seq`. @returns the error or its event, after a reset.
    fn error(&mut self, what: &str, note: bool) -> Read {
        let note = if note && self.seq { " (need RS to resync)" } else { "" };
        let message = format!("{what} {}{note}", self.window.place());
        let path = self.path();
        self.reset();
        if self.errors { Read::Fault(Val::from(vec![Val::from(message), path])) } else { Read::Error(message) }
    }

    fn reset(&mut self) {
        self.path.clear();
        self.seen = Seen::Nothing;
        self.next = None;
        self.output = None;
        self.string = false;
    }

    /// @returns the next finished event, if any.
    fn done(&mut self) -> Option<Val> {
        if self.path.is_empty()
            && let Some(leaf) = self.next.take()
        {
            return Some(Val::from(vec![self.path(), leaf.value]));
        }
        let output = self.output.as_mut()?;
        if let Some(leaf) = output.leaf.take() {
            let event = vec![output.path.clone(), leaf];
            if !output.closes {
                self.output = None;
            }
            return Some(Val::from(event));
        }
        let output = self.output.take()?;
        Some(Val::from(vec![output.path]))
    }

    /// @param value: leaf just read. @param string: whether it is a string.
    fn place(&mut self, value: Val, string: bool) -> Result<(), &'static str> {
        if self.next.is_some() || self.seen == Seen::Value {
            return Err("Expected separator between values");
        }
        self.seen = if self.path.is_empty() { Seen::Nothing } else { Seen::Value };
        self.next = Some(Leaf { value, string });
        Ok(())
    }

    /// @param token: literal bytes, or the start of a string cut by a record separator.
    fn literal(&mut self, token: &[u8]) -> Result<(), &'static str> {
        let Some(first) = token.first() else { return Ok(()) };
        if let Some(second) = token.get(1) {
            self.second = *second;
        }
        let word = match first {
            b't' => Some((&b"true"[..], Val::from(true))),
            b'f' => Some((&b"false"[..], Val::from(false))),
            b'n' if self.second == b'u' => Some((&b"null"[..], Val::Null)),
            _ => None,
        };
        if let Some((word, value)) = word {
            return if token == word { self.place(value, false) } else { Err("Invalid literal") };
        }
        if token.len() == 1 {
            self.second = 0;
        }
        self.place(number(token).ok_or("Invalid numeric literal")?, false)
    }

    /// @param raw: string bytes between the quotes.
    fn found_string(&mut self, raw: &[u8]) -> Result<(), &'static str> {
        if let Some(second) = raw.get(1) {
            self.second = *second;
        }
        let mut bytes = Vec::with_capacity(raw.len());
        let read = unescape(raw, &mut bytes);
        if let Some(second) = bytes.get(1) {
            self.second = *second;
        }
        read?;
        self.place(Val::from(text(bytes)), true)
    }

    /// @param object: whether the container opened is an object.
    fn open(&mut self, object: bool) -> Result<(), &'static str> {
        let unseparated = if object { self.seen == Seen::Value } else { self.next.is_some() };
        if unseparated {
            return Err("Expected a separator between values");
        }
        let keyed = !matches!(self.path.last(), Some(Slot::Index(_)));
        match (self.seen, object) {
            (Seen::OpenObject, false) => return Err("Expected string key after '{', not '['"),
            (Seen::OpenObject, true) => return Err("Expected string key after '{', not '{'"),
            (Seen::Comma, false) if keyed => return Err("Expected string key after ',' in object, not '['"),
            (Seen::Comma, true) if keyed => return Err("Expected string key after ',' in object, not '{'"),
            _ => {}
        }
        self.path.push(if object { Slot::NoKey } else { Slot::Index(0) });
        self.seen = if object { Seen::OpenObject } else { Seen::OpenArray };
        Ok(())
    }

    fn colon(&mut self) -> Result<(), &'static str> {
        if matches!(self.path.last(), None | Some(Slot::Index(_))) {
            return Err("':' not as part of an object");
        }
        match self.next.as_ref() {
            None => return Err("Expected string key before ':'"),
            Some(leaf) if !leaf.string => return Err("Object keys must be strings"),
            Some(_) => {}
        }
        if let (Some(leaf), Some(slot)) = (self.next.take(), self.path.last_mut()) {
            *slot = Slot::Key(leaf.value);
        }
        self.seen = Seen::Colon;
        Ok(())
    }

    fn comma(&mut self) -> Result<(), &'static str> {
        if self.seen != Seen::Value {
            return Err("Expected value before ','");
        }
        if matches!(self.path.last(), Some(Slot::NoKey)) {
            return Err("Objects must consist of key:value pairs");
        }
        if let Some(leaf) = self.next.take() {
            self.output = Some(Output { path: self.path(), leaf: Some(leaf.value), closes: false });
        }
        if let Some(slot) = self.path.last_mut() {
            *slot = match slot {
                Slot::Index(index) => Slot::Index(*index + 1),
                _ => Slot::NoKey,
            };
        }
        self.seen = Seen::Comma;
        Ok(())
    }

    /// @param object: whether the bracket closes an object.
    fn close(&mut self, object: bool) -> Result<(), &'static str> {
        let Some(slot) = self.path.last() else {
            return Err(if object { "Unmatched '}' at the top-level" } else { "Unmatched ']' at the top-level" });
        };
        if self.seen == Seen::Comma {
            return Err(if object { "Expected another key:value pair" } else { "Expected another array element" });
        }
        let index = matches!(slot, Slot::Index(_));
        if object && index {
            return Err("Unmatched '}' in the middle of an array");
        }
        if !object && !index {
            return Err("Unmatched ']' in the middle of an object");
        }
        if object && self.next.is_some() && matches!(slot, Slot::NoKey) {
            return Err("Objects must consist of key:value pairs");
        }
        if self.next.is_none() && self.seen == Seen::Colon {
            return Err("Missing value in key:value pair");
        }
        let empty = matches!(self.seen, Seen::OpenArray | Seen::OpenObject);
        let leaf = match self.next.take() {
            Some(leaf) => Some(leaf.value),
            None => None,
        };
        self.output = if empty {
            self.path.pop();
            let value = if object { Val::from(Map::default()) } else { Val::from(Vec::new()) };
            Some(Output { path: self.path(), leaf: Some(value), closes: false })
        } else {
            let path = self.path();
            self.path.pop();
            Some(Output { path, leaf, closes: true })
        };
        self.seen = if self.path.is_empty() { Seen::Nothing } else { Seen::Value };
        Ok(())
    }

    /// @param token: literal or cut string before the record separator just read. @returns the event it finished, if any.
    fn separator(&mut self, token: &[u8]) -> Option<Read> {
        let cut = self.string;
        let read = self.literal(token);
        if !self.path.is_empty() {
            return Some(self.error("Truncated value", false));
        }
        if let Err(what) = read {
            return Some(self.error(what, false));
        }
        if !cut && let Some(event) = self.done() {
            return Some(Read::Value(event));
        }
        self.reset();
        None
    }

    /// @param token: literal the input ends with. @returns the last event, if any.
    fn finish(&mut self, token: &[u8]) -> Read {
        self.ended = true;
        if self.before_rs {
            return self.error("Unfinished abandoned text at EOF", false);
        }
        if self.string {
            return self.error("Unfinished string at EOF", false);
        }
        if let Err(what) = self.literal(token) {
            return self.error(&format!("{what} at EOF"), false);
        }
        if !self.path.is_empty() {
            return self.error("Unfinished JSON term at EOF", false);
        }
        match self.done() {
            Some(event) => Read::Value(event),
            None => Read::End,
        }
    }

    /// @param from: end of the bytes looked at. @returns the end of the token at hand, if the window holds it.
    /// An escaped record separator still cuts a string.
    fn token_end(&mut self, mut from: usize) -> Option<usize> {
        let data = &self.window.data;
        while let Some(&byte) = data.get(from) {
            if self.string {
                let far =
                    if self.seq { memchr::memchr3(b'"', b'\\', RS, &data[from..]) } else { memchr::memchr2(b'"', b'\\', &data[from..]) };
                from = far.map_or(data.len(), |far| from + far);
                match data.get(from) {
                    Some(b'\\') if self.seq && data.get(from + 1) == Some(&RS) => from += 1,
                    Some(b'\\') if from + 1 < data.len() => from += 2,
                    Some(b'\\') => break,
                    Some(_) => return Some(from),
                    None => {}
                }
            } else if ends_literal(byte, self.seq) {
                return Some(from);
            } else {
                from += 1;
            }
        }
        self.window.scanned = from - self.window.at;
        None
    }

    /// @returns the next event, the end, or the need for more bytes.
    pub(super) fn read(&mut self) -> Read {
        if let Some(event) = self.done() {
            return Read::Value(event);
        }
        if self.ended {
            return Read::End;
        }
        match self.window.start() {
            Start::More => return Read::More,
            Start::BrokenBom if !self.seq => {
                self.ended = true;
                return Read::Error("Malformed BOM".to_owned());
            }
            Start::Ready | Start::BrokenBom => {}
        }
        loop {
            let at = self.window.at;
            if self.before_rs {
                self.window.at = match memchr::memchr(RS, &self.window.data[at..]) {
                    Some(far) => {
                        self.before_rs = false;
                        at + far + 1
                    }
                    None => self.window.data.len(),
                };
                self.window.seen = self.window.at;
                if !self.before_rs {
                    continue;
                }
            }
            let at = self.window.at;
            let Some(end) = self.token_end(at + self.window.scanned) else {
                self.window.seen = self.window.data.len();
                if !self.window.last {
                    return Read::More;
                }
                let token = self.window.data.slice(at..);
                self.window.at = self.window.data.len();
                self.window.scanned = 0;
                return self.finish(&token);
            };
            let token = self.window.data.slice(at..end);
            let byte = self.window.data[end];
            self.window.scanned = 0;
            self.window.at = end + 1;
            self.window.seen = end + 1;
            if byte == RS && self.seq {
                match self.separator(&token) {
                    Some(read) => return read,
                    None => continue,
                }
            }
            if self.string {
                if let Err(what) = self.found_string(&token) {
                    return self.error(what, true);
                }
                self.string = false;
                match self.done() {
                    Some(event) => return Read::Value(event),
                    None => continue,
                }
            }
            if let Err(what) = self.literal(&token) {
                return self.error(what, true);
            }
            let ready = self.done();
            let read = match byte {
                b'"' => {
                    self.string = true;
                    Ok(())
                }
                b'[' | b'{' => self.open(byte == b'{'),
                b']' | b'}' => self.close(byte == b'}'),
                b':' => self.colon(),
                b',' => self.comma(),
                _ => Ok(()),
            };
            if let Err(what) = read {
                return self.error(what, true);
            }
            if let Some(event) = ready.or_else(|| self.done()) {
                return Read::Value(event);
            }
        }
    }
}
