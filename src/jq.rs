//! `jq`: filters JSON as jq does, with the jaq crates (see
//! `docs/commands.md` for the options and exit statuses).

use std::io::Write;

use jaq_core::load::{Arena, File, Loader};
use jaq_core::{Compiler, Ctx, Vars, data};
use jaq_json::Val;

use crate::builtin_io::os_error_text;
use crate::tool::{Io, broken_pipe, tool};

tool!(Jq, "jq", "filter JSON", run);
tool!(Yq, "yq", "filter YAML with jq's language", run_yq);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Action {
    Version,
    Help,
}

/// A usage error, or a `--rawfile` / `--slurpfile` file error.
#[derive(Debug)]
enum ParseError {
    Usage(String),
    BadJson(String),
}

#[derive(Default)]
struct Options {
    null_input: bool,
    slurp: bool,
    raw_output: bool,
    /// `--raw-output0`: raw output ended by a NUL byte, not a newline.
    raw_output0: bool,
    /// `-a`: non-ASCII output escaped as `\uXXXX`, strings quoted.
    ascii_output: bool,
    /// `--unbuffered`: flush after every output.
    unbuffered: bool,
    join: bool,
    compact: bool,
    sort_keys: bool,
    exit_status: bool,
    raw_input: bool,
    /// `yq`: the inputs are YAML.
    yaml: bool,
    /// `yq -y`: the outputs are YAML.
    yaml_output: bool,
    indent: Option<String>,
    action: Option<Action>,
    from_file: bool,
    /// `--arg` / `--argjson` / `--rawfile` / `--slurpfile` values, with `$` names.
    vars: Vec<(String, Val)>,
    /// `--args` / `--jsonargs` values, for `$ARGS.positional`.
    positional: Vec<Val>,
    filter: Option<String>,
    files: Vec<String>,
}

/// Formats jq 1.7 has and jaq does not: `@csv` and `@tsv`, as jq makes them.
const OWN_DEFS: &str = r#"
def @csv: if type != "array" then error("\(type) (\(tojson)) cannot be csv-formatted, only an array can be") else
  map(if type == "string" then "\"" + (split("\"") | join("\"\"")) + "\""
      elif type == "number" or type == "boolean" then tostring
      elif . == null then ""
      else error("\(type) (\(tojson)) is not valid in a csv row") end) | join(",") end;
def @tsv: if type != "array" then error("\(type) (\(tojson)) cannot be tsv-formatted, only an array can be") else
  map(if type == "string" then split("\\") | join("\\\\") | split("\t") | join("\\t") | split("\n") | join("\\n")
        | split("\r") | join("\\r")
      elif type == "number" or type == "boolean" then tostring
      elif . == null then ""
      else error("\(type) (\(tojson)) is not valid in a tsv row") end) | join("\t") end;
"#;

/// @param text: `--indent` argument, a plain integer from -1 to 7.
fn indent_text(text: &str) -> Result<String, String> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("--indent takes a number between -1 and 7".to_owned());
    }
    match text.parse::<i64>() {
        Ok(-1) => Ok("\t".to_owned()),
        Ok(n @ 0..=7) => Ok(" ".repeat(n as usize)),
        _ => Err("--indent takes a number between -1 and 7".to_owned()),
    }
}

/// @param json: written JSON, whose non-ASCII bytes sit inside strings.
/// @returns the same JSON with each non-ASCII character `\uXXXX`-escaped.
fn ascii_escaped(json: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(json.len());
    let mut at = 0;
    while at < json.len() {
        let first = json[at];
        if first.is_ascii() {
            out.push(first);
            at += 1;
            continue;
        }
        let width = if first >= 0xf0 {
            4
        } else if first >= 0xe0 {
            3
        } else if first >= 0xc0 {
            2
        } else {
            1
        };
        let mut ch = None;
        if let Some(bytes) = json.get(at..at + width)
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            ch = text.chars().next();
        }
        match ch {
            Some(ch) if ch.len_utf8() == width => {
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units) {
                    out.extend_from_slice(format!("\\u{unit:04x}").as_bytes());
                }
                at += width;
            }
            _ => {
                out.push(first);
                at += 1;
            }
        }
    }
    out
}

/// @param a: one argument. @returns whether jq treats it as an option.
fn is_option(a: &str) -> bool {
    if !a.starts_with('-') {
        return false;
    }
    match a.as_bytes().get(1) {
        Some(byte) => byte.is_ascii_alphabetic() || *byte == b'-',
        None => false,
    }
}

/// A number jq reads but JSON does not write: `NaN`, or `Infinity` with its sign.
#[derive(Clone, Copy)]
enum Special {
    Nan,
    Inf(bool),
}

/// One rewritten number: where it was, and what stands there now.
struct Rewrite {
    at: usize,
    end: usize,
    text: String,
    special: Option<Special>,
}

/// JSON with jq's loose numbers rewritten, ready for the strict reader.
struct Loose {
    bytes: Vec<u8>,
    specials: Vec<(Special, String)>,
    spans: Vec<(usize, usize, usize, usize)>,
    invalid: Option<(usize, String)>,
}

const SENTINEL: &str = "0.31415926535897932384626433832795028841971693993751058209749445923078164062862089986280348253421170679";

/// @param negative: sign. @param int: integer digits. @param frac: fraction digits. @param exp: written exponent.
/// @returns the number as jq writes it back, clamped as jq clamps it.
fn canonical(negative: bool, int: &[u8], frac: &[u8], exp: i64) -> String {
    let mut coeff: Vec<u8> = int.iter().chain(frac).copied().collect();
    let mut lead = 0;
    while lead < coeff.len() && coeff[lead] == b'0' {
        lead += 1;
    }
    coeff.drain(..lead);
    if coeff.is_empty() {
        coeff.push(b'0');
    }
    let zero = coeff.len() == 1 && coeff[0] == b'0';
    let mut exp = exp - frac.len() as i64;
    if !zero && exp + coeff.len() as i64 - 1 > 999_999_999 {
        return format!("{}1.7976931348623157e+308", if negative { "-" } else { "" });
    }
    if zero {
        exp = exp.clamp(-1_147_483_646, 999_999_999);
    } else if exp < -1_147_483_646 {
        let drop = (-1_147_483_646 - exp) as usize;
        if drop > coeff.len() {
            coeff = vec![b'0'];
        } else {
            let keep = coeff.len() - drop;
            let dropped = &coeff[keep..];
            let round_up = dropped[0] >= b'5';
            coeff.truncate(keep);
            if round_up {
                let mut at = coeff.len();
                loop {
                    if at == 0 {
                        coeff.insert(0, b'1');
                        break;
                    }
                    at -= 1;
                    if coeff[at] == b'9' {
                        coeff[at] = b'0';
                    } else {
                        coeff[at] += 1;
                        break;
                    }
                }
            }
            if coeff.is_empty() {
                coeff.push(b'0');
            }
        }
        exp = -1_147_483_646;
    }
    let adjusted = exp + coeff.len() as i64 - 1;
    let digits = String::from_utf8_lossy(&coeff);
    let mut out = if negative { "-".to_owned() } else { String::new() };
    if exp <= 0 && adjusted >= -6 {
        if exp == 0 {
            out.push_str(&digits);
        } else if adjusted >= 0 {
            let split = (coeff.len() as i64 + exp) as usize;
            out.push_str(&digits[..split]);
            out.push('.');
            out.push_str(&digits[split..]);
        } else {
            out.push_str("0.");
            out.push_str(&"0".repeat((-adjusted - 1) as usize));
            out.push_str(&digits);
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('E');
        if adjusted >= 0 {
            out.push('+');
        }
        out.push_str(&adjusted.to_string());
    }
    out
}

/// @param data: JSON bytes. @param at: index. @returns whether a digit sits there.
fn digit_at(data: &[u8], at: usize) -> bool {
    matches!(data.get(at), Some(byte) if byte.is_ascii_digit())
}

/// @param data: JSON bytes. @param at: index. @param first: one byte. @param second: another byte.
/// @returns whether either byte sits there.
fn either_at(data: &[u8], at: usize, first: u8, second: u8) -> bool {
    matches!(data.get(at), Some(byte) if *byte == first || *byte == second)
}

/// @param data: bytes. @param end: token end. @param filter: whether `+`/`-` after it is an operator.
/// @returns whether a number may end there, as jq allows.
fn boundary(data: &[u8], end: usize, filter: bool) -> bool {
    match data.get(end) {
        None => true,
        Some(byte) => !byte.is_ascii_alphanumeric() && *byte != b'.' && *byte != b'_' && (filter || (*byte != b'+' && *byte != b'-')),
    }
}

/// @param index: special number count. @returns a sentinel number standing for that special alone.
fn sentinel(index: usize) -> String {
    format!("3.{index:06}{}E-1", &SENTINEL[2..])
}

/// A number token: its end, and its rewrite unless it is malformed.
type NumberToken = Option<(usize, Option<(String, Option<Special>)>)>;

/// @param data: bytes. @param at: token start. @param signed: whether a sign or special may start it. @param filter: filter grammar.
/// @returns token end and its rewrite, if jq reads a number there; a rewrite of `None` is a malformed number.
fn number_token(data: &[u8], at: usize, signed: bool, filter: bool) -> NumberToken {
    let mut i = at;
    let mut negative = false;
    if signed && either_at(data, i, b'+', b'-') {
        negative = data[i] == b'-';
        i += 1;
    }
    let rest = &data[i..];
    if signed {
        for (word, special) in [("infinity", Special::Inf(negative)), ("inf", Special::Inf(negative)), ("nan", Special::Nan)] {
            if rest.len() >= word.len() && rest[..word.len()].eq_ignore_ascii_case(word.as_bytes()) {
                let end = i + word.len();
                if boundary(data, end, filter) {
                    return Some((end, Some((String::new(), Some(special)))));
                }
                return Some((end, None));
            }
        }
    }
    let int_at = i;
    while digit_at(data, i) {
        i += 1;
    }
    let int = &data[int_at..i];
    let mut frac: &[u8] = &[];
    if data.get(i) == Some(&b'.') {
        let frac_at = i + 1;
        i = frac_at;
        while digit_at(data, i) {
            i += 1;
        }
        frac = &data[frac_at..i];
    }
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    let mut exp: i64 = 0;
    if either_at(data, i, b'e', b'E') {
        let mut j = i + 1;
        let mut exp_negative = false;
        if either_at(data, j, b'+', b'-') {
            exp_negative = data[j] == b'-';
            j += 1;
        }
        let digits_at = j;
        while digit_at(data, j) {
            exp = (exp * 10 + i64::from(data[j] - b'0')).min(4_000_000_000);
            j += 1;
        }
        if j == digits_at {
            return Some((j, None));
        }
        if exp_negative {
            exp = -exp;
        }
        i = j;
    }
    if boundary(data, i, filter) { Some((i, Some((canonical(negative, int, frac, exp), None)))) } else { Some((i, None)) }
}

/// @param data: JSON bytes. @returns the same JSON with jq's loose numbers rewritten for the strict reader.
fn loose_json(data: &[u8]) -> Loose {
    let mut rewrites: Vec<Rewrite> = Vec::new();
    let mut invalid: Option<(usize, String)> = None;
    let mut special_count = 0usize;
    let mut depth = 0usize;
    let mut value_start = 0usize;
    let mut prev_end: Option<usize> = None;
    let mut prev_literal = false;
    let mut prev_keyword = false;
    let mut i = 0;
    let mut in_string = false;
    while i < data.len() {
        let byte = data[i];
        if in_string {
            match byte {
                b'\\' => i += 1,
                b'"' => {
                    in_string = false;
                    prev_end = Some(i + 1);
                    prev_literal = false;
                }
                _ => {}
            }
            i += 1;
            continue;
        }
        match byte {
            b'"' => {
                if depth == 0 {
                    value_start = i;
                }
                in_string = true;
                i += 1;
                continue;
            }
            b'[' | b'{' => {
                if depth == 0 {
                    value_start = i;
                }
                depth += 1;
                i += 1;
                continue;
            }
            b']' | b'}' => {
                depth = depth.saturating_sub(1);
                prev_end = Some(i + 1);
                prev_literal = false;
                i += 1;
                continue;
            }
            _ => {}
        }
        let mut keyword: Option<&str> = None;
        for word in ["true", "false", "null"] {
            if data[i..].starts_with(word.as_bytes()) {
                keyword = Some(word);
                break;
            }
        }
        let next = data.get(i + 1);
        let candidate = byte.is_ascii_digit()
            || (byte == b'.' && digit_at(data, i + 1))
            || ((byte == b'+' || byte == b'-')
                && matches!(next, Some(next) if next.is_ascii_digit() || *next == b'.' || next.is_ascii_alphabetic()))
            || byte.is_ascii_alphabetic();
        if keyword.is_none() && !candidate {
            i += 1;
            continue;
        }
        let adjacent =
            prev_end == Some(i) && prev_literal && (byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'+' || byte == b'-');
        if depth == 0 && !adjacent {
            value_start = i;
        }
        if adjacent && invalid.is_none() {
            let mut end = i;
            while end < data.len()
                && (data[end].is_ascii_alphanumeric() || data[end] == b'.' || data[end] == b'+' || data[end] == b'-' || data[end] == b'_')
            {
                end += 1;
            }
            let what = if prev_keyword { "Invalid literal" } else { "Invalid numeric literal" };
            let eof = if end == data.len() { " at EOF" } else { "" };
            let offset = if end == data.len() { end } else { end + 1 };
            invalid = Some((value_start, format!("byte offset {offset}: {what}{eof}")));
        }
        if let Some(word) = keyword {
            i += word.len();
            prev_end = Some(i);
            prev_literal = true;
            prev_keyword = true;
            continue;
        }
        match number_token(data, i, true, false) {
            Some((end, rewrite)) => {
                if !adjacent && let Some((text, special)) = rewrite {
                    let text = if special.is_some() {
                        let text = sentinel(special_count);
                        special_count += 1;
                        text
                    } else {
                        text
                    };
                    rewrites.push(Rewrite { at: i, end, text, special });
                }
                prev_end = Some(end);
                prev_literal = true;
                prev_keyword = false;
                i = end;
            }
            None => {
                let mut end = i;
                while end < data.len() && data[end].is_ascii_alphanumeric() {
                    end += 1;
                }
                if end == i {
                    i += 1;
                } else {
                    prev_end = Some(end);
                    prev_literal = true;
                    prev_keyword = false;
                    i = end;
                }
            }
        }
    }
    let mut specials: Vec<(Special, String)> = Vec::new();
    for rewrite in &rewrites {
        if let Some(special) = rewrite.special {
            let written = match jaq_json::read::parse_single(rewrite.text.as_bytes()) {
                Ok(v) => compact_json(&v),
                Err(_) => rewrite.text.clone(),
            };
            specials.push((special, written));
        }
    }
    if rewrites.is_empty() {
        return Loose { bytes: data.to_vec(), specials, spans: Vec::new(), invalid };
    }
    let mut taken: std::collections::HashSet<String> = std::collections::HashSet::new();
    for rewrite in &rewrites {
        if rewrite.special.is_some() {
            taken.insert(rewrite.text.clone());
        }
    }
    for (_, written) in &specials {
        taken.insert(written.clone());
    }
    let mut bytes = Vec::with_capacity(data.len());
    let mut spans = Vec::new();
    let mut from = 0;
    let mut changed = false;
    for rewrite in &rewrites {
        let mut text = rewrite.text.clone();
        if rewrite.special.is_none() {
            while taken.contains(&text) {
                match text.find(['E', 'e']) {
                    Some(at) => text.insert(at, '0'),
                    None => text.push('0'),
                }
            }
        }
        if text.as_bytes() != &data[rewrite.at..rewrite.end] {
            changed = true;
        }
        bytes.extend_from_slice(&data[from..rewrite.at]);
        spans.push((bytes.len(), text.len(), rewrite.at, rewrite.end - rewrite.at));
        bytes.extend_from_slice(text.as_bytes());
        from = rewrite.end;
    }
    bytes.extend_from_slice(&data[from..]);
    if !changed {
        return Loose { bytes: data.to_vec(), specials, spans: Vec::new(), invalid };
    }
    Loose { bytes, specials, spans, invalid }
}

/// @param loose: rewritten JSON. @param offset: byte offset in it. @returns the offset in the original JSON.
fn original_offset(loose: &Loose, offset: usize) -> usize {
    let mut shift: i64 = 0;
    for (new_at, new_len, old_at, old_len) in &loose.spans {
        if offset < *new_at {
            break;
        }
        if offset < new_at + new_len {
            return old_at + (offset - new_at).min(*old_len);
        }
        shift += *old_len as i64 - *new_len as i64;
    }
    (offset as i64 + shift).max(0) as usize
}

/// @param v: a value. @param out: buffer to write compact JSON into.
fn write_compact(v: &Val, out: &mut Vec<u8>) {
    let pp = jaq_json::write::Pp { indent: None, sort_keys: false, styles: jaq_json::write::Styles::default(), sep_space: false };
    let _ = jaq_json::write::write(out, &pp, 0, v);
}

/// @param v: a value. @returns it as compact JSON.
fn compact_json(v: &Val) -> String {
    let mut out = Vec::new();
    write_compact(v, &mut out);
    String::from_utf8_lossy(&out).into_owned()
}

/// How number leaves are replaced: sentinels filled back, or NaN and Infinity as jq prints them.
enum NumberMap<'a> {
    Fill(&'a std::collections::HashMap<&'a str, Special>),
    Print,
}

/// @param v: a value. @param how: replacement rule for number leaves. @returns v with number leaves replaced.
fn map_numbers(v: Val, how: &NumberMap) -> Val {
    let mut buffer: Vec<u8> = Vec::new();
    enum Frame {
        Value(Val),
        Array(usize),
        Object(Vec<Val>),
    }
    let mut stack = vec![Frame::Value(v)];
    let mut done: Vec<Val> = Vec::new();
    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Value(Val::Arr(items)) => {
                stack.push(Frame::Array(items.len()));
                for item in items.iter().rev() {
                    stack.push(Frame::Value(item.clone()));
                }
            }
            Frame::Value(Val::Obj(map)) => {
                let mut entries: Vec<(Val, Val)> = Vec::new();
                let mut keys: Vec<Val> = Vec::new();
                for (key, value) in map.iter() {
                    keys.push(key.clone());
                    entries.push((key.clone(), value.clone()));
                }
                stack.push(Frame::Object(keys));
                for (_, value) in entries.into_iter().rev() {
                    stack.push(Frame::Value(value));
                }
            }
            Frame::Value(other) => {
                let replacement = if matches!(other, Val::Num(_)) {
                    buffer.clear();
                    write_compact(&other, &mut buffer);
                    match how {
                        NumberMap::Fill(lookup) => match std::str::from_utf8(&buffer) {
                            Ok(text) => match lookup.get(text) {
                                Some(Special::Nan) => Some(Val::from(f64::NAN)),
                                Some(Special::Inf(negative)) => Some(clamped(*negative)),
                                None => None,
                            },
                            Err(_) => None,
                        },
                        NumberMap::Print => match buffer.as_slice() {
                            b"NaN" => Some(Val::Null),
                            b"Infinity" => Some(clamped(false)),
                            b"-Infinity" => Some(clamped(true)),
                            _ => None,
                        },
                    }
                } else {
                    None
                };
                done.push(match replacement {
                    Some(replacement) => replacement,
                    None => other,
                });
            }
            Frame::Array(count) => {
                let items = done.split_off(done.len() - count);
                done.push(items.into_iter().collect());
            }
            Frame::Object(keys) => {
                let values = done.split_off(done.len() - keys.len());
                let mut out = jaq_json::Map::default();
                for (key, value) in keys.into_iter().zip(values) {
                    out.insert(key, value);
                }
                done.push(Val::obj(out));
            }
        }
    }
    done.pop().unwrap_or(Val::Null)
}

/// @param v: a value. @param specials: loose numbers with the sentinel text standing for each.
/// @returns v with each sentinel standing for its loose number.
fn fill_specials(v: Val, specials: &[(Special, String)]) -> Val {
    if specials.is_empty() {
        return v;
    }
    let mut lookup: std::collections::HashMap<&str, Special> = std::collections::HashMap::new();
    for (special, written) in specials {
        lookup.insert(written.as_str(), *special);
    }
    map_numbers(v, &NumberMap::Fill(&lookup))
}

/// @param negative: sign. @returns the largest finite number, as jq prints Infinity.
fn clamped(negative: bool) -> Val {
    let text = if negative { "-1.7976931348623157e+308" } else { "1.7976931348623157e+308" };
    match jaq_json::read::parse_single_num(text.as_bytes()) {
        Some(n) => Val::Num(n),
        None => Val::from(if negative { -f64::MAX } else { f64::MAX }),
    }
}

/// @param v: an output value. @returns v as jq prints it, NaN as null and Infinity clamped.
fn print_ready(v: Val) -> Val {
    let mut buffer: Vec<u8> = Vec::new();
    let mut stack: Vec<&Val> = vec![&v];
    let mut needed = false;
    while let Some(value) = stack.pop() {
        match value {
            Val::Arr(items) => stack.extend(items.iter()),
            Val::Obj(map) => {
                for (_, value) in map.iter() {
                    stack.push(value);
                }
            }
            Val::Num(_) => {
                buffer.clear();
                write_compact(value, &mut buffer);
                if buffer == b"NaN" || buffer == b"Infinity" || buffer == b"-Infinity" {
                    needed = true;
                    break;
                }
            }
            _ => {}
        }
    }
    if !needed {
        return v;
    }
    map_numbers(v, &NumberMap::Print)
}

/// @param code: a filter. @returns it with jq's loose number literals written as the strict lexer reads them.
fn loose_filter(code: &str) -> String {
    let data = code.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(data.len());
    let mut stack: Vec<Option<usize>> = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let byte = data[i];
        if stack.last() == Some(&None) {
            if byte == b'\\' && i + 1 < data.len() {
                if data[i + 1] == b'(' {
                    stack.push(Some(0));
                }
                out.extend_from_slice(&data[i..i + 2]);
                i += 2;
                continue;
            }
            if byte == b'"' {
                stack.pop();
            }
            out.push(byte);
            i += 1;
            continue;
        }
        match byte {
            b'"' => {
                stack.push(None);
                out.push(byte);
                i += 1;
            }
            b'#' => {
                while i < data.len() && data[i] != b'\n' {
                    out.push(data[i]);
                    i += 1;
                }
            }
            b'(' => {
                if let Some(Some(depth)) = stack.last_mut() {
                    *depth += 1;
                }
                out.push(byte);
                i += 1;
            }
            b')' => {
                let mut close = false;
                if let Some(Some(depth)) = stack.last_mut() {
                    if *depth == 0 {
                        close = true;
                    } else {
                        *depth -= 1;
                    }
                }
                if close {
                    stack.pop();
                }
                out.push(byte);
                i += 1;
            }
            _ => {
                let prev = if i == 0 { 0 } else { data[i - 1] };
                let prev_ok = !(prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'$' || prev == b'.');
                let candidate = prev_ok && (byte.is_ascii_digit() || (byte == b'.' && digit_at(data, i + 1)));
                if candidate && let Some((end, rewrite)) = number_token(data, i, false, true) {
                    match rewrite {
                        Some((text, _)) => out.extend_from_slice(text.as_bytes()),
                        None => out.extend_from_slice(&data[i..end]),
                    }
                    i = end;
                } else {
                    out.push(byte);
                    i += 1;
                }
            }
        }
    }
    match String::from_utf8(out) {
        Ok(text) => text,
        Err(_) => code.to_owned(),
    }
}

/// @param data: JSON bytes. @returns the one value jq reads from them.
fn parse_json_single(data: &[u8]) -> Result<Val, String> {
    let loose = loose_json(data);
    if let Some((_, error)) = &loose.invalid {
        return Err(error.clone());
    }
    match jaq_json::read::parse_single(&loose.bytes) {
        Ok(v) => Ok(fill_specials(v, &loose.specials)),
        Err(e) => Err(e.to_string()),
    }
}

/// @param loose: rewritten JSON. @param error: strict reader error. @returns the error at the original offset.
fn mapped_error(loose: &Loose, error: &str) -> String {
    if let Some(rest) = error.strip_prefix("byte offset ")
        && let Some((head, tail)) = rest.split_once(':')
        && let Ok(offset) = head.parse::<usize>()
    {
        return format!("byte offset {}:{tail}", original_offset(loose, offset));
    }
    error.to_owned()
}

/// @param data: JSON bytes. @returns each value jq reads from them, or the first error.
fn parse_json_many(data: &[u8]) -> Vec<Result<Val, String>> {
    let loose = loose_json(data);
    let (bytes, invalid) = match &loose.invalid {
        Some((truncate, error)) => {
            let mut shift: i64 = 0;
            for (_, new_len, old_at, old_len) in &loose.spans {
                if *old_at + *old_len <= *truncate {
                    shift += *new_len as i64 - *old_len as i64;
                }
            }
            let cut = (*truncate as i64 + shift).max(0) as usize;
            (&loose.bytes[..cut.min(loose.bytes.len())], Some(error.clone()))
        }
        None => (&loose.bytes[..], None),
    };
    let mut out = Vec::new();
    for v in jaq_json::read::parse_many(bytes) {
        match v {
            Ok(v) => out.push(Ok(fill_specials(v, &loose.specials))),
            Err(e) => {
                out.push(Err(mapped_error(&loose, &e.to_string())));
                return out;
            }
        }
    }
    if let Some(error) = invalid {
        out.push(Err(error));
    }
    out
}

/// @param option: `--rawfile` or `--slurpfile`. @param name: variable name. @param file: file name. @param why: reason text.
fn could_not_open(option: &str, name: &str, file: &str, why: &str) -> ParseError {
    ParseError::BadJson(format!("Bad JSON in {option} {name} {file}: Could not open {file}: {why}"))
}

/// @param args: command-line arguments. @param yaml: `yq` mode. @param read: file reader, reason text on error.
fn parse(args: &[&str], yaml: bool, read: &mut dyn FnMut(&str) -> Result<Vec<u8>, String>) -> Result<Options, ParseError> {
    let mut o = Options { yaml, ..Options::default() };
    let mut i = 0;
    let mut options_end = false;
    let mut positional_json: Option<bool> = None;
    while i < args.len() {
        let a = args[i];
        i += 1;
        if options_end || !is_option(a) {
            if o.filter.is_none() {
                o.filter = Some(a.to_owned());
            } else if let Some(json) = positional_json {
                let value = if json {
                    match parse_json_single(a.as_bytes()) {
                        Ok(parsed) => parsed,
                        Err(_) => return Err(ParseError::Usage("invalid JSON text passed to --jsonargs".to_owned())),
                    }
                } else {
                    Val::from(a.to_owned())
                };
                o.positional.push(value);
            } else {
                o.files.push(a.to_owned());
            }
            continue;
        }
        match a {
            "--" => options_end = true,
            "--version" => {
                o.action = Some(Action::Version);
                return Ok(o);
            }
            "--help" => {
                o.action = Some(Action::Help);
                return Ok(o);
            }
            "--from-file" => o.from_file = true,
            "--args" => positional_json = Some(false),
            "--jsonargs" => positional_json = Some(true),
            "--null-input" => o.null_input = true,
            "--slurp" => o.slurp = true,
            "--raw-output" => o.raw_output = true,
            "--raw-output0" => (o.raw_output, o.raw_output0) = (true, true),
            "--ascii-output" => o.ascii_output = true,
            "--unbuffered" => o.unbuffered = true,
            "--join-output" => (o.raw_output, o.join) = (true, true),
            "--compact-output" => (o.compact, o.indent) = (true, None),
            "--sort-keys" => o.sort_keys = true,
            "--exit-status" => o.exit_status = true,
            "--raw-input" => o.raw_input = true,
            "--yaml-output" if yaml => o.yaml_output = true,
            "--tab" => (o.indent, o.compact) = (Some("\t".to_owned()), false),
            "--color-output" | "--monochrome-output" | "--seq" | "--stream-errors" => {}
            "--indent" => {
                let text = args.get(i).ok_or_else(|| ParseError::Usage("--indent takes one parameter".to_owned()))?;
                i += 1;
                o.indent = Some(indent_text(text).map_err(ParseError::Usage)?);
                o.compact = false;
            }
            "--arg" | "--argjson" | "--rawfile" | "--slurpfile" => {
                let (Some(name), Some(value)) = (args.get(i), args.get(i + 1)) else {
                    let what = if a.ends_with("file") { "varname filename" } else { "varname value" };
                    return Err(ParseError::Usage(format!("{a} takes two parameters (e.g. {a} {what})")));
                };
                i += 2;
                let var = format!("${name}");
                let mut seen = false;
                for (existing, _) in &o.vars {
                    if existing == &var {
                        seen = true;
                    }
                }
                if !seen {
                    let parsed = match a {
                        "--arg" => Val::from((*value).to_owned()),
                        "--argjson" => match parse_json_single(value.as_bytes()) {
                            Ok(parsed) => parsed,
                            Err(_) => return Err(ParseError::Usage("invalid JSON text passed to --argjson".to_owned())),
                        },
                        "--rawfile" => match read(value) {
                            Ok(data) => Val::from(String::from_utf8_lossy(&data).into_owned()),
                            Err(why) => return Err(could_not_open("--rawfile", name, value, &why)),
                        },
                        _ => match read(value) {
                            Ok(data) => {
                                let mut values = Vec::new();
                                for item in parse_json_many(&data) {
                                    match item {
                                        Ok(item) => values.push(item),
                                        Err(e) => {
                                            let why = parse_message(&e, &data, 0);
                                            let why = why.strip_prefix("parse error: ").unwrap_or(&why);
                                            return Err(ParseError::BadJson(format!("Bad JSON in --slurpfile {name} {value}: {why}")));
                                        }
                                    }
                                }
                                values.into_iter().collect()
                            }
                            Err(why) => return Err(could_not_open("--slurpfile", name, value, &why)),
                        },
                    };
                    o.vars.push((var, parsed));
                }
            }
            _ if a.starts_with("--") => return Err(ParseError::Usage(format!("Unknown option {a}"))),
            _ => {
                if a[1..].contains('h') {
                    o.action = Some(Action::Help);
                    return Ok(o);
                }
                if a[1..].contains('V') {
                    o.action = Some(Action::Version);
                    return Ok(o);
                }
                let chars: Vec<char> = a[1..].chars().collect();
                let mut k = 0;
                while k < chars.len() {
                    let c = chars[k];
                    k += 1;
                    match c {
                        'n' => o.null_input = true,
                        's' => o.slurp = true,
                        'r' => o.raw_output = true,
                        'j' => (o.raw_output, o.join) = (true, true),
                        'c' => (o.compact, o.indent) = (true, None),
                        'S' => o.sort_keys = true,
                        'e' => o.exit_status = true,
                        'R' => o.raw_input = true,
                        'y' if yaml => o.yaml_output = true,
                        'a' => o.ascii_output = true,
                        'M' | 'C' => {}
                        'f' => o.from_file = true,
                        _ => return Err(ParseError::Usage(format!("Unknown option {a}"))),
                    }
                }
            }
        }
    }
    Ok(o)
}

/// @param o: parsed options. @returns `$ARGS` as jq defines it.
fn args_value(o: &Options) -> Val {
    let mut named = jaq_json::Map::default();
    let mut seen: Vec<&str> = Vec::new();
    for (name, value) in &o.vars {
        if !seen.contains(&name.as_str()) {
            seen.push(name);
            named.insert(Val::from(name.trim_start_matches('$').to_owned()), value.clone());
        }
    }
    let mut args = jaq_json::Map::default();
    args.insert(Val::from("positional".to_owned()), o.positional.clone().into_iter().collect());
    args.insert(Val::from("named".to_owned()), Val::obj(named));
    Val::obj(args)
}

/// @param io: streams. @param message: error text.
fn usage(io: &mut Io, message: &str) -> u8 {
    let _ = writeln!(io.err, "jq: {message}");
    let _ = writeln!(io.err, "Use jq --help for help with command-line options,");
    let _ = writeln!(io.err, "or see the jq manpage, or online docs  at https://jqlang.org");
    2
}

/// @param io: streams and files. @param o: parsed options.
fn inputs(io: &mut Io, o: &Options) -> (Vec<Val>, Vec<(String, u8)>) {
    let mut failures: Vec<(String, u8)> = Vec::new();
    let mut values = Vec::new();
    if o.null_input {
        return (vec![Val::Null], failures);
    }
    let names: Vec<String> = if o.files.is_empty() { vec!["-".to_owned()] } else { o.files.clone() };
    let mut lines_before = 0usize;
    let mut raw_slurp = String::new();
    for name in &names {
        let data = match io.read_all(name) {
            Ok(data) => data,
            Err(e) => {
                let text = os_error_text(&e);
                if name == "-" && o.files.is_empty() {
                    failures.push((format!("<stdin>: {text}"), 2));
                } else if text == "Is a directory" {
                    failures.push(("error: Is a directory".to_owned(), 2));
                } else {
                    failures.push((format!("error: Could not open file {name}: {text}"), 2));
                }
                continue;
            }
        };
        if o.raw_input {
            let text = String::from_utf8_lossy(&data).into_owned();
            if o.slurp {
                raw_slurp.push_str(&text);
            } else {
                values.extend(text.lines().map(|l| Val::from(l.to_owned())));
            }
            continue;
        }
        if o.yaml {
            let text = String::from_utf8_lossy(&data);
            match crate::yaml::read(&text) {
                Ok(read) => values.extend(read),
                Err(e) => {
                    failures.push((format!("{e} (while parsing {name})"), 2));
                    break;
                }
            }
            continue;
        }
        let mut parse_failed = false;
        for v in parse_json_many(&data) {
            match v {
                Ok(v) => values.push(v),
                Err(e) => {
                    failures.push((parse_message(&e, &data, lines_before), 5));
                    parse_failed = true;
                    break;
                }
            }
        }
        if parse_failed {
            if o.slurp {
                values.clear();
            }
            break;
        }
        for byte in data.iter() {
            if *byte == 10 {
                lines_before += 1;
            }
        }
    }
    if o.raw_input && o.slurp {
        values.push(Val::from(raw_slurp));
    }
    if o.slurp && !o.raw_input {
        let mut parse_code = false;
        for failure in &failures {
            if failure.1 == 5 {
                parse_code = true;
            }
        }
        if parse_code {
            return (Vec::new(), failures);
        }
        return (vec![values.into_iter().collect()], failures);
    }
    (values, failures)
}

/// @param error: jaq parse error. @param data: input bytes. @param lines_before: newlines in earlier files.
fn parse_message(error: &str, data: &[u8], lines_before: usize) -> String {
    if let Some((head, what)) = error.split_once(": ")
        && what.starts_with("Invalid ")
        && let Some(offset) = head.strip_prefix("byte offset ").map(str::parse::<usize>).and_then(Result::ok)
    {
        let upto = &data[..offset.min(data.len())];
        let mut line = 1 + lines_before;
        let mut column = offset;
        for (at, byte) in upto.iter().enumerate() {
            if *byte == 10 {
                line += 1;
                column = offset - at - 1;
            }
        }
        return format!("parse error: {what} at line {line}, column {column}");
    }
    let mut offset = 0usize;
    if let Some(rest) = error.strip_prefix("byte offset ")
        && let Some(head) = rest.split(':').next()
        && let Ok(parsed) = head.parse()
    {
        offset = parsed;
    }
    if error.contains("value expected") {
        let mut end = offset.min(data.len());
        while end < data.len() && !matches!(data[end], b' ' | b'\t' | b'\r' | b'\n' | b']' | b'}' | b',' | b':') {
            end += 1;
        }
        if end > offset {
            let (pos, eof) = if end == data.len() { (end, " at EOF") } else { (end + 1, "") };
            let mut line = 1 + lines_before;
            let mut column = pos;
            for (index, byte) in data[..pos].iter().enumerate() {
                if *byte == 10 {
                    line += 1;
                    column = pos - index - 1;
                }
            }
            return format!("parse error: Invalid numeric literal{eof} at line {line}, column {column}");
        }
    }
    let upto = &data[..offset.min(data.len())];
    let mut line = 2 + lines_before;
    let mut column = offset;
    for (index, byte) in upto.iter().enumerate() {
        if *byte == 10 {
            line += 1;
            column = offset - index - 1;
        }
    }
    let what = if error.contains("value expected") { "Invalid numeric literal" } else { error };
    format!("parse error: {what} at line {line}, column {column}")
}

const HELP: &str = "Usage:\tjq [options] <jq filter> [file...]\n\
\n\
Options:\n\
  -n, --null-input          use `null` as the single input value\n\
  -R, --raw-input           read each line as string instead of JSON\n\
  -s, --slurp               read all inputs into an array\n\
  -c, --compact-output      compact instead of pretty-printed output\n\
  -r, --raw-output          output strings without escapes and quotes\n\
      --raw-output0         implies -r and output NUL after each output\n\
  -j, --join-output         implies -r and output without newline\n\
  -a, --ascii-output        output strings by only ASCII characters\n\
      --unbuffered          flush output stream after each output\n\
  -S, --sort-keys           sort keys of objects on output\n\
  -e, --exit-status         set the exit status from the last output\n\
  -f, --from-file FILE      read the filter from FILE\n\
      --arg NAME VALUE      set $NAME to the string VALUE\n\
      --argjson NAME JSON   set $NAME to the JSON value\n\
      --slurpfile NAME FILE set $NAME to an array of JSON values in FILE\n\
      --rawfile NAME FILE   set $NAME to the string contents of FILE\n\
      --args                remaining arguments are positional strings\n\
      --jsonargs            remaining arguments are positional JSON\n\
      --tab                 use tabs for indentation\n\
      --indent N            use N spaces for indentation\n\
  -V, --version             display version information and exit\n\
  -h, --help                display this help text and exit\n";

fn run(io: &mut Io, args: &[&str]) -> u8 {
    run_as(io, args, false)
}

fn run_yq(io: &mut Io, args: &[&str]) -> u8 {
    run_as(io, args, true)
}

/// @param io: streams and files. @param args: arguments. @param yaml: `yq` mode.
fn run_as(io: &mut Io, args: &[&str], yaml: bool) -> u8 {
    let name = if yaml { "yq" } else { "jq" };
    let parsed = {
        // @param name: file to read for a variable; `-` is a literal file name.
        let mut read = |name: &str| -> Result<Vec<u8>, String> {
            let data = if name == "-" { std::fs::read(io.path(name)) } else { io.read_all(name) };
            match data {
                Ok(data) => Ok(data),
                Err(e) => {
                    let text = os_error_text(&e);
                    Err(if text == "Is a directory" { "It's a directory".to_owned() } else { text })
                }
            }
        };
        parse(args, yaml, &mut read)
    };
    let o = match parsed {
        Ok(o) => o,
        Err(ParseError::Usage(message)) => return usage(io, &message),
        Err(ParseError::BadJson(message)) => {
            let _ = writeln!(io.err, "{name}: {message}");
            return 2;
        }
    };
    match o.action {
        Some(Action::Version) => {
            let _ = writeln!(io.out, "{name} (lajush) {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        Some(Action::Help) => {
            let _ = write!(io.out, "{}", HELP.replace("jq", name));
            return 0;
        }
        None => {}
    }
    let code = if o.from_file {
        let file = o.filter.as_deref().unwrap_or(".");
        if file == "-" {
            let _ = writeln!(io.err, "{name}: Could not open -: No such file or directory");
            return 2;
        }
        match io.read_all(file) {
            Ok(data) => String::from_utf8_lossy(&data).into_owned(),
            Err(e) => {
                let why = if e.raw_os_error() == Some(21) || os_error_text(&e) == "Is a directory" {
                    "It's a directory".to_owned()
                } else {
                    os_error_text(&e)
                };
                let _ = writeln!(io.err, "{name}: Could not open {file}: {why}");
                return 2;
            }
        }
    } else {
        match &o.filter {
            Some(code) => code.clone(),
            None => {
                let _ = writeln!(io.err, "Usage:\t{name} [OPTIONS] FILTER [FILES...]");
                return 2;
            }
        }
    };
    let code = loose_filter(&code);
    let own = jaq_core::load::parse(OWN_DEFS, |p| p.defs()).unwrap_or_default();
    let defs = jaq_core::defs().chain(jaq_std::defs()).chain(jaq_json::defs()).chain(own);
    let funs = jaq_core::funs().chain(jaq_std::funs()).chain(jaq_json::funs());
    let loader = Loader::new(defs);
    let arena = Arena::default();
    let modules = match loader.load(&arena, File { code: code.as_str(), path: () }) {
        Ok(m) => m,
        Err(errors) => {
            let mut n = 0;
            for (_, e) in errors {
                match e {
                    jaq_core::load::Error::Io(list) => {
                        for (path, why) in list {
                            let _ = writeln!(io.err, "jq: error: {path}: {why}");
                            n += 1;
                        }
                    }
                    jaq_core::load::Error::Lex(list) => {
                        for (expect, at) in list {
                            let _ = writeln!(io.err, "jq: error: syntax error, expected {} at {}", expect.as_str(), shown(at));
                            n += 1;
                        }
                    }
                    jaq_core::load::Error::Parse(list) => {
                        for (expect, at) in list {
                            let _ = writeln!(io.err, "jq: error: syntax error, expected {} at {}", expect.as_str(), shown(at));
                            n += 1;
                        }
                    }
                }
            }
            let _ = writeln!(io.err, "jq: {n} compile error{}", if n == 1 { "" } else { "s" });
            return 3;
        }
    };
    let mut names: Vec<&str> = Vec::new();
    for (name, _) in &o.vars {
        if name != "$ARGS" {
            names.push(name);
        }
    }
    names.push("$ARGS");
    let filter = match Compiler::default().with_funs(funs).with_global_vars(names).compile(modules) {
        Ok(f) => f,
        Err(errors) => {
            let mut n = 0;
            for (_, list) in errors {
                for (name, undefined) in list {
                    let _ = writeln!(io.err, "jq: error: {} {name} is not defined", undefined.as_str());
                    n += 1;
                }
            }
            let _ = writeln!(io.err, "jq: {n} compile error{}", if n == 1 { "" } else { "s" });
            return 3;
        }
    };
    let (values, input_failures) = inputs(io, &o);
    let flat = o.compact;
    let pp = jaq_json::write::Pp {
        indent: if flat { None } else { Some(o.indent.clone().unwrap_or_else(|| "  ".to_owned())) },
        sort_keys: o.sort_keys,
        styles: jaq_json::write::Styles::default(),
        sep_space: !flat,
    };
    let mut vars: Vec<Val> = Vec::new();
    for (name, value) in &o.vars {
        if name != "$ARGS" {
            vars.push(value.clone());
        }
    }
    vars.push(args_value(&o));
    let mut last: Option<bool> = None;
    // `yq -y`: a `---` line between documents.
    let mut documents = 0;
    for input in values {
        let ctx = Ctx::<data::JustLut<Val>>::new(&filter.lut, Vars::new(vars.clone()));
        for out in filter.id.run((ctx, input)) {
            let v = match out {
                Ok(v) => v,
                Err(exn) => match exn.get_err() {
                    Ok(e) => {
                        let _ = io.out.flush();
                        let _ = writeln!(io.err, "jq: error (at <unknown>): {e}");
                        return 5;
                    }
                    Err(exn) => {
                        let _ = io.out.flush();
                        return exn.get_halt().map_or(5, |code| u8::try_from(code).unwrap_or(5));
                    }
                },
            };
            last = Some(!matches!(v, Val::Null | Val::Bool(false)));
            let v = print_ready(v);
            let ending: &[u8] = if o.raw_output0 {
                b"\0"
            } else if o.join {
                b""
            } else {
                b"\n"
            };
            let written = match (&v, o.raw_output && !o.ascii_output) {
                (Val::TStr(s), true) => io.out.write_all(s).and_then(|()| io.out.write_all(ending)),
                _ if o.yaml_output => {
                    documents += 1;
                    let start = if documents > 1 { "---\n" } else { "" };
                    io.out.write_all(format!("{start}{}", crate::yaml::write(&v)).as_bytes())
                }
                _ if o.ascii_output => {
                    let mut json = Vec::new();
                    jaq_json::write::write(&mut json, &pp, 0, &v)
                        .and_then(|()| io.out.write_all(&ascii_escaped(&json)))
                        .and_then(|()| io.out.write_all(ending))
                }
                _ => jaq_json::write::write(&mut io.out, &pp, 0, &v).and_then(|()| io.out.write_all(ending)),
            };
            let written = written.and_then(|()| if o.unbuffered { io.out.flush() } else { Ok(()) });
            if let Err(e) = written {
                return if broken_pipe(&e) { crate::builtin_io::BROKEN_PIPE_STATUS } else { 2 };
            }
        }
    }
    if !input_failures.is_empty() {
        let status = input_failures[0].1;
        for (message, _) in &input_failures {
            if !message.is_empty() {
                let _ = writeln!(io.err, "jq: {message}");
            }
        }
        return status;
    }
    match (o.exit_status, last) {
        (true, Some(false)) => 1,
        (true, None) => 4,
        _ => 0,
    }
}

/// Where a syntax error is: the rest of the program, or its end.
fn shown(rest: &str) -> String {
    if rest.is_empty() { "end of file".to_owned() } else { format!("'{}'", rest.chars().take(20).collect::<String>()) }
}

#[cfg(test)]
mod tests {
    /// @param args: arguments. @returns options parsed with no files present.
    fn parse(args: &[&str]) -> Result<super::Options, super::ParseError> {
        // @param name: file name.
        let mut read = |name: &str| Err(name.to_owned());
        super::parse(args, false, &mut read)
    }

    #[test]
    fn version_help_and_filter_file_parse() {
        assert_eq!(parse(&["--version"]).unwrap().action, Some(super::Action::Version));
        assert_eq!(parse(&["-V"]).unwrap().action, Some(super::Action::Version));
        assert_eq!(parse(&["--help"]).unwrap().action, Some(super::Action::Help));
        assert_eq!(parse(&["-hV"]).unwrap().action, Some(super::Action::Help));
        assert_eq!(parse(&["-xV"]).unwrap().action, Some(super::Action::Version));
        assert_eq!(parse(&["--version", "--bogus"]).unwrap().action, Some(super::Action::Version));
        assert!(parse(&["--bogus", "--version"]).is_err());
        let o = parse(&["-f", "f.jq", "in.json"]).unwrap();
        assert_eq!((o.from_file, o.filter.as_deref(), o.files), (true, Some("f.jq"), vec!["in.json".to_owned()]));
        let o = parse(&[".", "-f", "f.jq", "in.json"]).unwrap();
        assert_eq!((o.from_file, o.filter.as_deref(), o.files), (true, Some("."), vec!["f.jq".to_owned(), "in.json".to_owned()]));
        assert_eq!(parse(&["--indent", "-1", "."]).unwrap().indent.as_deref(), Some("\t"));
        assert!(parse(&["--indent", "8", "."]).is_err());
        assert!(parse(&["--indent", " 3", "."]).is_err());
        assert!(parse(&["--indent", "99999999999999999999999999", "."]).is_err());
        assert_eq!(parse(&["--indent", "0", "."]).unwrap().indent.as_deref(), Some(""));
        let o = parse(&["-rf", "f.jq", "in.json"]).unwrap();
        assert!(o.raw_output && o.from_file && o.filter.as_deref() == Some("f.jq"));
        assert!(parse(&["-fa.jq", "in.json"]).is_err());
        assert!(parse(&["-ff", "f.jq", "in.json"]).unwrap().from_file);
        assert!(parse(&["-f", "-f", "f.jq", "in.json"]).unwrap().from_file);
    }

    #[test]
    fn output_modes_parse_and_escape() {
        let o = parse(&["--raw-output0", ".a"]).unwrap();
        assert!(o.raw_output && o.raw_output0 && !o.join);
        let o = parse(&["-aj", ".a"]).unwrap();
        assert!(o.ascii_output && o.raw_output && o.join && !o.raw_output0);
        assert!(parse(&["--unbuffered", "."]).unwrap().unbuffered);
        assert_eq!(super::ascii_escaped("{\"hé\":\"😀\"}".as_bytes()), b"{\"h\\u00e9\":\"\\ud83d\\ude00\"}");
        assert_eq!(super::ascii_escaped(b"plain"), b"plain");
    }

    #[test]
    fn args_and_jsonargs_parse() {
        let o = parse(&["-n", "$ARGS", "--args", "a", "b"]).unwrap();
        assert_eq!(o.positional.len(), 2);
        assert!(o.files.is_empty());
        let o = parse(&["$ARGS.positional", "in.json", "--args", "z"]).unwrap();
        assert_eq!(o.files, vec!["in.json".to_owned()]);
        assert_eq!(o.positional.len(), 1);
        let o = parse(&["-n", "$ARGS", "--jsonargs", "1", "--args", "a"]).unwrap();
        assert_eq!(o.positional.len(), 2);
        assert!(parse(&["-n", "$ARGS", "--jsonargs", "notjson"]).is_err());
        let o = parse(&["-n", "--arg", "x", "1", "$ARGS", "--args", "a"]).unwrap();
        let text = format!("{:?}", super::args_value(&o));
        assert!(text.contains("positional") && text.contains("named"), "{text}");
        let o = parse(&["-n", "$ARGS", "--jsonargs", "-1", "-1.5", "-1e3"]).unwrap();
        assert_eq!(o.positional.len(), 3);
        assert!(o.files.is_empty());
        let o = parse(&["-n", "$ARGS", "--args", "-1", "-.5", "-9x"]).unwrap();
        assert_eq!(o.positional.len(), 3);
        let o = parse(&["-n", "-1"]).unwrap();
        assert_eq!(o.filter.as_deref(), Some("-1"));
        let o = parse(&[".", "-1"]).unwrap();
        assert_eq!(o.files, vec!["-1".to_owned()]);
        let o = parse(&["-n", "$ARGS", "--args", "-1", "--arg", "y", "z", "-2"]).unwrap();
        assert_eq!(o.positional.len(), 2);
        assert!(parse(&["-n", "$ARGS", "--args", "-1", "-x"]).is_err());
        assert!(parse(&["-n", "$ARGS", "--jsonargs", "-1x"]).is_err());
        let o = parse(&["-n", "--arg", "x", "1", "--arg", "x", "2", "[$x,$ARGS]"]).unwrap();
        assert_eq!(o.vars.len(), 1);
    }

    #[test]
    fn rawfile_and_slurpfile_parse() {
        // @param name: file name.
        let mut read = |name: &str| match name {
            "raw.txt" => Ok(b"hi\n".to_vec()),
            "vals.json" => Ok(b"1 {\"a\":2}".to_vec()),
            "bad.json" => Ok(b"x\n".to_vec()),
            _ => Err("No such file or directory".to_owned()),
        };
        let args = ["-n", "--rawfile", "x", "raw.txt", "--slurpfile", "y", "vals.json", "[$x,$y,$ARGS]"];
        let o = super::parse(&args, false, &mut read).unwrap();
        assert_eq!(o.vars.len(), 2);
        assert_eq!(super::compact_json(&o.vars[0].1), "\"hi\\n\"");
        assert_eq!(super::compact_json(&o.vars[1].1), "[1,{\"a\":2}]");
        let o = super::parse(&["-n", "--arg", "x", "first", "--rawfile", "x", "missing", "$x"], false, &mut read).unwrap();
        assert_eq!(o.vars.len(), 1);
        match super::parse(&["-n", "--rawfile", "x", "missing", "$x"], false, &mut read) {
            Err(super::ParseError::BadJson(m)) => {
                assert_eq!(m, "Bad JSON in --rawfile x missing: Could not open missing: No such file or directory")
            }
            _ => panic!("rawfile missing"),
        }
        match super::parse(&["-n", "--slurpfile", "x", "bad.json", "$x"], false, &mut read) {
            Err(super::ParseError::BadJson(m)) => {
                assert!(m.starts_with("Bad JSON in --slurpfile x bad.json: Invalid numeric literal"), "{m}")
            }
            _ => panic!("slurpfile bad"),
        }
        assert!(super::parse(&["-n", "--rawfile", "x"], false, &mut read).is_err());
        assert!(super::parse(&["-n", "--rawfile", "x", "missing", "--help"], false, &mut read).is_err());
    }

    #[test]
    fn loose_numbers_parse_as_jq() {
        for (input, want) in [
            ("-.5", "-0.5"),
            (".5", "0.5"),
            ("01", "1"),
            ("+1", "1"),
            ("1.", "1"),
            ("1.e3", "1E+3"),
            (".5e2", "5E+1"),
            ("-1e3", "-1E+3"),
            ("1e3", "1E+3"),
            ("01.500", "1.500"),
            ("00.50", "0.50"),
            ("-0.0", "-0.0"),
            ("1e-5", "0.00001"),
            ("1e999", "1E+999"),
            ("123456789012345678901234567890", "123456789012345678901234567890"),
            ("[01,.5,1.,+1]", "[1,0.5,1,1]"),
            ("{\"a\":-.5}", "{\"a\":-0.5}"),
            ("NaN", "null"),
            ("nan", "null"),
            ("Infinity", "1.7976931348623157e+308"),
            ("-Infinity", "-1.7976931348623157e+308"),
            ("+inf", "1.7976931348623157e+308"),
            ("[NaN,Infinity,-Infinity]", "[null,1.7976931348623157e+308,-1.7976931348623157e+308]"),
            ("{\"b\":NaN,\"a\":Infinity}", "{\"b\":null,\"a\":1.7976931348623157e+308}"),
            ("{\"a\":NaN,\"a\":Infinity}", "{\"a\":1.7976931348623157e+308}"),
            ("{\"a\":Infinity,\"a\":NaN}", "{\"a\":null}"),
            ("{\"a\":NaN,\"a\":1,\"b\":Infinity}", "{\"a\":1,\"b\":1.7976931348623157e+308}"),
            ("{\"b\":Infinity,\"a\":NaN,\"b\":1}", "{\"b\":1,\"a\":null}"),
            ("1e-9999999999", "0E-1147483646"),
            ("0e-9999999999", "0E-1147483646"),
            ("-1e-9999999999", "-0E-1147483646"),
            ("0e-1000000000", "0E-1000000000"),
            ("1e-1147483646", "1E-1147483646"),
            ("12e-1147483647", "1E-1147483646"),
            ("123e-1147483647", "1.2E-1147483645"),
            ("999e-1147483647", "1.00E-1147483644"),
            ("5e-1147483647", "1E-1147483646"),
            ("499e-1147483649", "0E-1147483646"),
            ("\"-.5 01 NaN\"", "\"-.5 01 NaN\""),
            ("true", "true"),
            ("null", "null"),
        ] {
            let value = super::parse_json_single(input.as_bytes()).expect(input);
            assert_eq!(super::compact_json(&super::print_ready(value)), want, "{input}");
        }
        assert!(matches!(super::parse_json_single(b"NaN").unwrap(), jaq_json::Val::Num(_)));
        assert!(matches!(super::parse_json_single(b"Infinity").unwrap(), jaq_json::Val::Num(_)));
        for input in ["1e", "0x10", "0X1p4", "1a", "Infinityy", "infinit", "-.e3", ".e3", "1..2", "--1", "+", "-.", "[1,]", "{a:1}"] {
            assert!(super::parse_json_single(input.as_bytes()).is_err(), "{input}");
        }
        for input in ["[1+.5]", "{\"a\":1+2}", "1+.5", "1NaN", "trueNaN", "nullInfinity", "1-2", "1true", "NaN-1", "[1-2]", "01NaN"] {
            assert!(super::parse_json_single(input.as_bytes()).is_err(), "{input}");
        }
        for input in ["01x", "1e+", "nanx", "1 2"] {
            assert!(super::parse_json_single(input.as_bytes()).is_err(), "{input}");
        }
        let many = super::parse_json_many(b"-.5 01 NaN -1e3");
        let mut text: Vec<String> = Vec::new();
        for v in many {
            text.push(super::compact_json(&super::print_ready(v.expect("value"))));
        }
        assert_eq!(text, ["-0.5", "1", "null", "-1E+3"]);
        let many = super::parse_json_many(b"01 x");
        assert_eq!(many.len(), 2);
        assert!(many[1].is_err());
        let many_cases = [
            ("2 1-2", vec!["2"]),
            ("1-2", vec![]),
            ("2 trueNaN", vec!["2"]),
            ("[1]NaN", vec!["[1]", "null"]),
            ("\"a\"NaN", vec!["\"a\"", "null"]),
            ("1 -.5", vec!["1", "-0.5"]),
        ];
        for (input, want) in many_cases {
            let many = super::parse_json_many(input.as_bytes());
            let mut text: Vec<String> = Vec::new();
            for v in many.iter().flatten() {
                text.push(super::compact_json(&super::print_ready(v.clone())));
            }
            assert_eq!(text, want, "{input}");
            let mut errors = 0;
            for v in &many {
                if v.is_err() {
                    errors += 1;
                }
            }
            assert_eq!(errors, if input.starts_with('2') || input == "1-2" { 1 } else { 0 }, "{input}");
        }
        assert!(parse(&["-n", "--argjson", "x", "1+.5", "$x"]).is_err());
        assert!(parse(&["-n", "--argjson", "x", "1NaN", "$x"]).is_err());
        assert!(parse(&["-n", "$ARGS", "--jsonargs", "--", "trueNaN"]).is_err());
        let sentinel = super::sentinel(0);
        let input = format!("[{sentinel},NaN]");
        let value = super::parse_json_single(input.as_bytes()).expect("sentinel neighbour");
        let plain = format!("0.3{:06}{}", 0, &super::SENTINEL[2..]);
        assert_eq!(super::compact_json(&super::print_ready(value)), format!("[{plain},null]"));
        let mut deep = jaq_json::Val::from(f64::NAN);
        for _ in 0..600 {
            deep = vec![deep].into_iter().collect();
        }
        let printed = super::print_ready(deep);
        let mut leaf = &printed;
        for _ in 0..600 {
            match leaf {
                jaq_json::Val::Arr(items) => leaf = &items[0],
                _ => panic!("deep array"),
            }
        }
        assert!(matches!(leaf, jaq_json::Val::Null));
        std::mem::forget(printed);
        let o = parse(&["-n", "--argjson", "x", "-.5", "$x"]).unwrap();
        assert_eq!(super::compact_json(&o.vars[0].1), "-0.5");
        let o = parse(&["-n", "$ARGS.positional", "--jsonargs", "--", "-.5", "+1", "01", "NaN", "-1e3"]).unwrap();
        let mut text: Vec<String> = Vec::new();
        for v in &o.positional {
            text.push(super::compact_json(&super::print_ready(v.clone())));
        }
        assert_eq!(text, ["-0.5", "1", "1", "null", "-1E+3"]);
        assert!(parse(&["-n", "--argjson", "x", "1e", "$x"]).is_err());
        assert!(parse(&["-n", "$ARGS", "--jsonargs", "--", "0x10"]).is_err());
        for (filter, want) in [
            (".5", "0.5"),
            ("-.5", "-0.5"),
            ("1.", "1"),
            ("[.5,01,1.]", "[0.5,1,1]"),
            ("1e3", "1E+3"),
            ("-1e3", "-1E+3"),
            (".a", ".a"),
            ("..", ".."),
            (".[0]", ".[0]"),
            ("+1", "+1"),
            ("NaN", "NaN"),
            ("0x10", "0x10"),
            ("1e", "1e"),
            ("\".5\"", "\".5\""),
            ("\"\\(.5)\"", "\"\\(0.5)\""),
            ("# .5\n.5", "# .5\n0.5"),
            (".5+1", "0.5+1"),
            (".5-.5", "0.5-0.5"),
            ("-.5+1", "-0.5+1"),
            ("[.5+1]", "[0.5+1]"),
            ("1+.5", "1+0.5"),
            ("01+1", "1+1"),
            ("1.-1", "1-1"),
            ("1e3-1", "1E+3-1"),
        ] {
            assert_eq!(super::loose_filter(filter), want, "{filter}");
        }
    }

    #[test]
    fn own_formats_parse() {
        let defs = jaq_core::load::parse(super::OWN_DEFS, |p| p.defs()).expect("OWN_DEFS parse");
        assert_eq!(defs.len(), 2);
    }
}
