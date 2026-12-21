//! jq 1.7's streaming reader for `--seq --stream-errors`: one state machine, with jq's states and messages.

use super::{SeqValues, number_token, parse_json_single, seq_hex, sorted_before, stream_reads::Parsed};
use jaq_json::Val;

/// The record separator of a JSON text sequence.
const RS: u8 = 0x1e;
const BOM: &[u8] = b"\xef\xbb\xbf";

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

/// What one read step gave: an event, a separator without a value, or the end of the input.
enum Step {
    Event(Val),
    Pause,
    End,
}

struct Reader<'a> {
    data: &'a [u8],
    lines: &'a [usize],
    bom: usize,
    at: usize,
    before_rs: bool,
    string: Option<usize>,
    path: Vec<Slot>,
    seen: Seen,
    next: Option<Leaf>,
    output: Option<Output>,
    /// jq decides between `null` and `nan` by the second byte of its token buffer, which outlives a token.
    second: u8,
    ended: bool,
}

/// @param byte: input byte. @returns whether it ends a literal.
fn ends_literal(byte: u8) -> bool {
    b" \t\r\n\x1e[]{},:\"".contains(&byte)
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
fn unescape(raw: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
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
                let Some(mut code) = seq_hex(raw, i) else { return Err("Invalid characters in \\uXXXX escape") };
                i += 4;
                if (0xd800..0xdc00).contains(&code) {
                    let low = if raw.get(i..i + 2) == Some(b"\\u") { seq_hex(raw, i + 2) } else { None };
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
fn text(bytes: Vec<u8>) -> String {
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

impl Reader<'_> {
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
        path.into_iter().collect()
    }

    /// @param what: jq's message. @param note: whether jq adds its resync note. @returns the error event, after a reset.
    fn error(&mut self, what: &str, note: bool) -> Step {
        let before = sorted_before(self.lines, self.at);
        let line_start = if before == 0 { self.bom } else { self.lines[before - 1] + 1 };
        let note = if note { " (need RS to resync)" } else { "" };
        let message = format!("{what} at line {}, column {}{note}", before + 1, self.at - line_start);
        let event = vec![Val::from(message), self.path()];
        self.reset();
        Step::Event(event.into_iter().collect())
    }

    fn reset(&mut self) {
        self.path.clear();
        self.seen = Seen::Nothing;
        self.next = None;
        self.output = None;
        self.string = None;
    }

    /// @returns the next finished event, if any.
    fn done(&mut self) -> Option<Val> {
        if self.path.is_empty()
            && let Some(leaf) = self.next.take()
        {
            return Some(vec![self.path(), leaf.value].into_iter().collect());
        }
        let output = self.output.as_mut()?;
        if let Some(leaf) = output.leaf.take() {
            let event = vec![output.path.clone(), leaf];
            if !output.closes {
                self.output = None;
            }
            return Some(event.into_iter().collect());
        }
        let output = self.output.take()?;
        Some(vec![output.path].into_iter().collect())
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
        let mut len = 0;
        while len < token.len() && token[len] != 0 {
            len += 1;
        }
        let number = &token[..len];
        match number_token(number, 0, true, false) {
            Some((end, Some(_))) if end == len => match parse_json_single(number) {
                Ok(value) => self.place(value, false),
                Err(_) => Err("Invalid numeric literal"),
            },
            _ => Err("Invalid numeric literal"),
        }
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
            let value: Val = if object { Val::obj(jaq_json::Map::default()) } else { Vec::<Val>::new().into_iter().collect() };
            Some(Output { path: self.path(), leaf: Some(value), closes: false })
        } else {
            let path = self.path();
            self.path.pop();
            Some(Output { path, leaf, closes: true })
        };
        self.seen = if self.path.is_empty() { Seen::Nothing } else { Seen::Value };
        Ok(())
    }

    /// @param token: literal or cut string before the record separator just read.
    fn separator(&mut self, token: &[u8]) -> Step {
        let cut = self.string.is_some();
        let read = self.literal(token);
        if !self.path.is_empty() {
            return self.error("Truncated value", false);
        }
        if let Err(what) = read {
            return self.error(what, false);
        }
        if !cut && let Some(event) = self.done() {
            return Step::Event(event);
        }
        self.reset();
        Step::Pause
    }

    /// @param token: literal the input ends with. @returns the last event, if any.
    fn finish(&mut self, token: &[u8]) -> Step {
        self.ended = true;
        if self.before_rs {
            return self.error("Unfinished abandoned text at EOF", false);
        }
        if self.string.is_some() {
            return self.error("Unfinished string at EOF", false);
        }
        if let Err(what) = self.literal(token) {
            return self.error(&format!("{what} at EOF"), false);
        }
        if !self.path.is_empty() {
            return self.error("Unfinished JSON term at EOF", false);
        }
        match self.done() {
            Some(event) => Step::Event(event),
            None => Step::End,
        }
    }

    /// @param start: index just past the opening quote. @returns the event that closes or cuts the string, if any.
    fn read_string(&mut self, start: usize) -> Option<Step> {
        let data = self.data;
        let mut escaped = false;
        while let Some(&byte) = data.get(self.at) {
            self.at += 1;
            if byte == RS {
                return Some(self.separator(&data[start..self.at - 1]));
            }
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                if let Err(what) = self.found_string(&data[start..self.at - 1]) {
                    return Some(self.error(what, true));
                }
                self.string = None;
                return self.done().map(Step::Event);
            }
        }
        Some(self.finish(&[]))
    }

    /// @returns what jq's reader returns next.
    fn step(&mut self) -> Step {
        let data = self.data;
        if let Some(event) = self.done() {
            return Step::Event(event);
        }
        while self.before_rs {
            let Some(&byte) = data.get(self.at) else { return self.finish(&[]) };
            self.at += 1;
            self.before_rs = byte != RS;
        }
        loop {
            if let Some(start) = self.string {
                if let Some(step) = self.read_string(start) {
                    return step;
                }
                continue;
            }
            let from = self.at;
            while self.at < data.len() && !ends_literal(data[self.at]) {
                self.at += 1;
            }
            let token = &data[from..self.at];
            let Some(&byte) = data.get(self.at) else { return self.finish(token) };
            self.at += 1;
            if byte == RS {
                return self.separator(token);
            }
            if let Err(what) = self.literal(token) {
                return self.error(what, true);
            }
            let ready = self.done();
            let read = match byte {
                b'"' => {
                    self.string = Some(self.at);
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
                return Step::Event(event);
            }
        }
    }
}

/// @param data: json-seq input bytes. @param lines: newline indexes in it. @returns the stream values and how they were read.
pub(super) fn parse(data: &[u8], lines: &[usize]) -> Parsed {
    let bom = if data.starts_with(BOM) { BOM.len() } else { 0 };
    let mut reader = Reader {
        data,
        lines,
        bom,
        at: bom,
        before_rs: true,
        string: None,
        path: Vec::new(),
        seen: Seen::Nothing,
        next: None,
        output: None,
        second: 0,
        ended: false,
    };
    let mut values: SeqValues = Vec::new();
    let mut pauses = Vec::new();
    let mut before_eof = 0;
    while !reader.ended {
        before_eof = values.len();
        match reader.step() {
            Step::Event(event) => values.push((reader.at, event)),
            Step::Pause => pauses.push((values.len(), reader.at)),
            Step::End => {}
        }
    }
    Parsed { values, before_eof, pauses }
}
