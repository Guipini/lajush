//! JSON as jq writes it, into a buffer; depth is no concern, since nothing recurses.

use super::read::plain_run;
use super::value::{Pairs, Str, Val};

/// How the text is laid out.
#[derive(Default)]
pub(super) struct Layout {
    /// What a level is indented by; without it everything stands on one line.
    pub(super) indent: Option<String>,
    pub(super) sort_keys: bool,
    /// Writes characters beyond ASCII as `\uXXXX`.
    pub(super) ascii: bool,
    /// Leaves `NaN` and `Infinity` for the colouring, which marks them.
    pub(super) marks: bool,
}

/// A container that is being written.
enum Open<'a> {
    Array(std::slice::Iter<'a, Val>),
    Object(Pairs<'a>),
    Sorted(std::vec::IntoIter<(&'a Str, &'a Val)>),
}

/// @param out: buffer to add to. @param n: integer.
fn integer(out: &mut Vec<u8>, n: i64) {
    let mut digits = [0; 20];
    let mut at = digits.len();
    let mut rest = n.unsigned_abs();
    loop {
        at -= 1;
        digits[at] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    if n < 0 {
        out.push(b'-');
    }
    out.extend_from_slice(&digits[at..]);
}

/// @param out: buffer to add to. @param n: finite number, written with jq's shortest digits and choice of exponent.
/// Most are whole and small, and those have their shortest digits as integers.
pub(super) fn float(out: &mut Vec<u8>, n: f64) {
    if n.abs() < 1e15 && n == n.trunc() && (n != 0.0 || n.is_sign_positive()) {
        return integer(out, n as i64);
    }
    let shortest = format!("{n:e}");
    let (digits, exponent) = shortest.split_once('e').unwrap_or((&shortest, "0"));
    let (sign, digits) = digits.strip_prefix('-').map_or(("", digits), |digits| ("-", digits));
    let digits = digits.replace('.', "");
    let point = exponent.parse::<i32>().unwrap_or(0) + 1;
    let count = digits.len() as i32;
    out.extend_from_slice(sign.as_bytes());
    if point <= -4 || point > count + 15 {
        let dot = if count > 1 { "." } else { "" };
        let sign = if point < 1 { '-' } else { '+' };
        out.extend_from_slice(format!("{}{dot}{}e{sign}{:02}", &digits[..1], &digits[1..], (point - 1).abs()).as_bytes());
    } else if point <= 0 {
        out.extend_from_slice(b"0.");
        out.resize(out.len() + point.unsigned_abs() as usize, b'0');
        out.extend_from_slice(digits.as_bytes());
    } else if point >= count {
        out.extend_from_slice(digits.as_bytes());
        out.resize(out.len() + (point - count) as usize, b'0');
    } else {
        let (whole, fraction) = digits.split_at(point as usize);
        out.extend_from_slice(whole.as_bytes());
        out.push(b'.');
        out.extend_from_slice(fraction.as_bytes());
    }
}

/// @param out: buffer to add to. @param unit: code to write as `\uXXXX`.
fn escape(out: &mut Vec<u8>, unit: u16) {
    out.extend_from_slice(format!("\\u{unit:04x}").as_bytes());
}

/// @param out: buffer to add to. @param text: string bytes. @param ascii: escape what is not ASCII.
fn string(out: &mut Vec<u8>, text: &[u8], ascii: bool) {
    out.push(b'"');
    let mut at = 0;
    loop {
        let (end, plain) = plain_run(text, at);
        let run = &text[at..end];
        if (plain || !ascii) && memchr::memchr(0x7f, run).is_none() {
            out.extend_from_slice(run);
        } else {
            for part in run.utf8_chunks() {
                for character in part.valid().chars() {
                    if character == '\x7f' || (ascii && !character.is_ascii()) {
                        for unit in character.encode_utf16(&mut [0; 2]) {
                            escape(out, *unit);
                        }
                    } else {
                        out.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
                    }
                }
                out.extend_from_slice(part.invalid());
            }
        }
        let Some(&byte) = text.get(end) else { break };
        match byte {
            b'"' | b'\\' => out.extend_from_slice(&[b'\\', byte]),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\r' => out.extend_from_slice(b"\\r"),
            8 => out.extend_from_slice(b"\\b"),
            12 => out.extend_from_slice(b"\\f"),
            _ => escape(out, byte.into()),
        }
        at = end + 1;
    }
    out.push(b'"');
}

/// @param out: buffer to add to. @param layout: how to write. @param value: a value that holds no others.
fn leaf(out: &mut Vec<u8>, layout: &Layout, value: &Val) {
    match value {
        Val::Null => out.extend_from_slice(b"null"),
        Val::Bool(true) => out.extend_from_slice(b"true"),
        Val::Bool(false) => out.extend_from_slice(b"false"),
        Val::Num(n) if n.is_finite() => float(out, *n),
        Val::Num(n) => out.extend_from_slice(match (layout.marks, n.is_nan(), *n < 0.0) {
            (true, true, _) => b"NaN",
            (true, _, true) => b"-Infinity",
            (true, ..) => b"Infinity",
            (_, true, _) => b"null",
            (.., true) => b"-1.7976931348623157e+308",
            _ => b"1.7976931348623157e+308",
        }),
        Val::Literal(literal) => out.extend_from_slice(literal.text.as_bytes()),
        Val::Str(text) => string(out, text.as_str().as_bytes(), layout.ascii),
        Val::Arr(_) => out.extend_from_slice(b"[]"),
        Val::Obj(_) => out.extend_from_slice(b"{}"),
    }
}

/// @param out: buffer to add to. @param indent: what a level is indented by, if lines are broken. @param level: open containers.
fn new_line(out: &mut Vec<u8>, indent: Option<&str>, level: usize) {
    if let Some(indent) = indent {
        out.push(b'\n');
        for _ in 0..level {
            out.extend_from_slice(indent.as_bytes());
        }
    }
}

/// @param out: buffer to add to. @param layout: how to write. @param value: what to write.
pub(super) fn json(out: &mut Vec<u8>, layout: &Layout, value: &Val) {
    let indent = layout.indent.as_deref();
    let mut stack: Vec<Open> = Vec::new();
    let mut value = value;
    loop {
        let mut first = true;
        match value {
            Val::Arr(items) if !items.is_empty() => {
                out.push(b'[');
                stack.push(Open::Array(items.iter()));
            }
            Val::Obj(map) if !map.is_empty() => {
                out.push(b'{');
                stack.push(if layout.sort_keys { Open::Sorted(map.sorted().into_iter()) } else { Open::Object(map.iter()) });
            }
            other => {
                leaf(out, layout, other);
                first = false;
            }
        }
        value = loop {
            let level = stack.len();
            let Some(open) = stack.last_mut() else { return };
            let (next, close) = match open {
                Open::Array(items) => (items.next().map(|item| (None, item)), b']'),
                Open::Object(pairs) => (pairs.next().map(|(key, item)| (Some(key), item)), b'}'),
                Open::Sorted(pairs) => (pairs.next().map(|(key, item)| (Some(key), item)), b'}'),
            };
            let Some((key, item)) = next else {
                stack.pop();
                new_line(out, indent, level - 1);
                out.push(close);
                continue;
            };
            if !first {
                out.push(b',');
            }
            new_line(out, indent, level);
            if let Some(key) = key {
                string(out, key.as_str().as_bytes(), layout.ascii);
                out.push(b':');
                if indent.is_some() {
                    out.push(b' ');
                }
            }
            break item;
        };
    }
}
