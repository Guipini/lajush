//! `jq`: filters JSON as jq does, with the jaq crates (see
//! `docs/commands.md` for the options and exit statuses).

mod stream_reads;

use std::io::Write;

use jaq_core::load::{Arena, File, Loader};
use jaq_core::{Compiler, Ctx, Vars, data};
use jaq_json::Val;
use jaq_std::ValT as _;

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
    /// `--seq`: application/json-seq input and output.
    seq: bool,
    /// `--stream-errors`: with `--seq`, stream values and the input queue.
    stream_errors: bool,
    /// `-C`: colour JSON output even when stdout is not a terminal.
    color_output: bool,
    /// `-M`: never colour output; wins over `-C` in either order, as in jq.
    monochrome_output: bool,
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

/// Formats jq 1.7 has and jaq does not, and `halt_error` through a native filter below.
const OWN_DEFS: &str = r#"
def halt_error($exit_code): __lajush_halt_error($exit_code);
def halt_error: halt_error(5);
def debug: __lajush_debug;
def stderr: __lajush_stderr;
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

/// Colour styles in `JQ_COLORS` order: null, false, true, number, string, array, object, key.
const DEFAULT_STYLES: [&str; 8] = ["0;90", "0;39", "0;39", "0;39", "0;32", "1;39", "1;39", "1;34"];

/// @param env: `JQ_COLORS` value, if set. @returns styles and whether the value was rejected.
fn color_styles(env: Option<&str>) -> ([String; 8], bool) {
    let mut styles: [String; 8] = DEFAULT_STYLES.map(str::to_owned);
    let env = match env {
        Some(env) if !env.is_empty() => env,
        _ => return (styles, false),
    };
    let mut fields: Vec<&str> = env.split(':').collect();
    if fields.last() == Some(&"") {
        fields.pop();
    }
    for (at, field) in fields.iter().take(8).enumerate() {
        let mut field_ok = true;
        for byte in field.bytes() {
            field_ok = field_ok && (byte.is_ascii_digit() || byte == b';');
        }
        if !field_ok {
            return (DEFAULT_STYLES.map(str::to_owned), true);
        }
        styles[at] = (*field).to_owned();
    }
    (styles, false)
}

/// @param out: coloured bytes. @param styles: colour styles. @param at: style index.
fn style_start(out: &mut Vec<u8>, styles: &[String; 8], at: usize) {
    out.extend_from_slice(b"\x1b[");
    out.extend_from_slice(styles[at].as_bytes());
    out.push(b'm');
}

/// @param json: plain JSON. @param at: token start. @returns the offset past the token.
fn json_token_end(json: &[u8], at: usize) -> usize {
    if json.get(at) == Some(&b'"') {
        let mut i = at + 1;
        while i < json.len() {
            match json[i] {
                b'\\' => i += 2,
                b'"' => return i + 1,
                _ => i += 1,
            }
        }
        return json.len();
    }
    let mut i = at;
    while i < json.len()
        && json[i] != b','
        && json[i] != b']'
        && json[i] != b'}'
        && json[i] != b' '
        && json[i] != b'\t'
        && json[i] != b'\n'
        && json[i] != b'\r'
    {
        i += 1;
    }
    i
}

/// @param json: plain JSON. @param at: offset. @returns the offset past any whitespace.
fn json_ws_end(json: &[u8], at: usize) -> usize {
    let mut i = at;
    while i < json.len() && (json[i] == b' ' || json[i] == b'\t' || json[i] == b'\n' || json[i] == b'\r') {
        i += 1;
    }
    i
}

/// @param json: plain JSON. @param styles: colour styles. @returns JSON coloured as jq colours it.
fn colorize(json: &[u8], styles: &[String; 8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(json.len() + 64);
    let mut stack: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < json.len() {
        let byte = json[i];
        if byte == b'{' || byte == b'[' {
            let close = if byte == b'{' { b'}' } else { b']' };
            let at = if byte == b'{' { 6 } else { 5 };
            let next = json_ws_end(json, i + 1);
            style_start(&mut out, styles, at);
            out.push(byte);
            if json.get(next) == Some(&close) {
                out.push(close);
                i = next + 1;
            } else {
                stack.push(byte);
                i += 1;
            }
            out.extend_from_slice(b"\x1b[0m");
        } else if byte == b'}' || byte == b']' || byte == b',' || byte == b':' {
            let at = if byte == b'}' || byte == b':' || stack.last() == Some(&b'{') { 6 } else { 5 };
            style_start(&mut out, styles, at);
            out.push(byte);
            out.extend_from_slice(b"\x1b[0m");
            if byte == b'}' || byte == b']' {
                stack.pop();
            }
            i += 1;
        } else if byte == b' ' || byte == b'\t' || byte == b'\n' || byte == b'\r' {
            let next = json_ws_end(json, i);
            out.extend_from_slice(&json[i..next]);
            i = next;
        } else {
            let end = json_token_end(json, i);
            let token = &json[i..end];
            let key = stack.last() == Some(&b'{') && json.get(json_ws_end(json, end)) == Some(&b':');
            let at = match token {
                b"null" => 0,
                b"false" => 1,
                b"true" => 2,
                _ if token.first() == Some(&b'"') => {
                    if key {
                        7
                    } else {
                        4
                    }
                }
                _ => 3,
            };
            style_start(&mut out, styles, at);
            match token {
                b"NaN" => {
                    style_start(&mut out, styles, 0);
                    out.extend_from_slice(b"null\x1b[0m\x1b[0m");
                }
                b"Infinity" => out.extend_from_slice(b"1.7976931348623157e+308\x1b[0m"),
                b"-Infinity" => out.extend_from_slice(b"-1.7976931348623157e+308\x1b[0m"),
                _ => {
                    out.extend_from_slice(token);
                    out.extend_from_slice(b"\x1b[0m");
                }
            }
            i = end;
        }
    }
    out
}

/// @param v: a value. @returns its jq type name.
fn type_name(v: &Val) -> &'static str {
    match v {
        Val::Null => "null",
        Val::Bool(_) => "boolean",
        Val::Num(_) => "number",
        Val::TStr(_) => "string",
        Val::BStr(_) => "string",
        Val::Arr(_) => "array",
        Val::Obj(_) => "object",
    }
}

/// @param code: a `halt_error` exit code. @returns the process status jq exits with.
fn halt_status(code: f64) -> i32 {
    if (1.0..2_147_483_648.0).contains(&code) { (code as i64 % 256) as i32 } else { 0 }
}

thread_local! {
    /// The value `halt_error` was called on, for `run_as` to print to stderr.
    static HALT_VALUE: std::cell::RefCell<Option<Val>> = const { std::cell::RefCell::new(None) };
}

/// Where `debug` and `stderr` write as the filter evaluates them, as in jq.
struct SideSink {
    /// The error writer, lent by `run_as` while the filter evaluates.
    err: Option<Box<dyn Write>>,
    sort_keys: bool,
    ascii_output: bool,
    color: bool,
    styles: [String; 8],
}

thread_local! {
    /// The side-effect sink of the filter now running on this thread.
    static SIDE_SINK: std::cell::RefCell<Option<SideSink>> = const { std::cell::RefCell::new(None) };
}

/// @param sink: the sink to install, or None. @returns the sink it replaced.
fn set_side_sink(sink: Option<SideSink>) -> Option<SideSink> {
    // @param slot: side sink slot.
    let set = |slot: &std::cell::RefCell<Option<SideSink>>| std::mem::replace(&mut *slot.borrow_mut(), sink);
    SIDE_SINK.with(set)
}

/// Restores the side sink it replaced when dropped.
struct SideGuard(Option<SideSink>);

impl Drop for SideGuard {
    fn drop(&mut self) {
        set_side_sink(self.0.take());
    }
}

/// @param io: streams whose error writer the sink borrows while evaluating.
fn lend_err(io: &mut Io) {
    // @param slot: side sink slot.
    let lend = |slot: &std::cell::RefCell<Option<SideSink>>| {
        if let Some(sink) = slot.borrow_mut().as_mut() {
            sink.err = Some(std::mem::replace(&mut io.err, Box::new(std::io::sink())));
        }
    };
    SIDE_SINK.with(lend);
}

/// @param io: streams whose error writer the sink gives back.
fn reclaim_err(io: &mut Io) {
    // @param slot: side sink slot.
    let reclaim = |slot: &std::cell::RefCell<Option<SideSink>>| {
        let mut slot = slot.borrow_mut();
        if let Some(sink) = slot.as_mut()
            && let Some(err) = sink.err.take()
        {
            io.err = err;
        }
    };
    SIDE_SINK.with(reclaim);
}

impl SideSink {
    /// @param debug: whether the call was `debug`. @param value: the value called on.
    fn write(&mut self, debug: bool, value: &Val) {
        let Some(err) = self.err.as_mut() else { return };
        if debug {
            let shown: Val = [Val::from("DEBUG:".to_owned()), value.clone()].into_iter().collect();
            let shown = if self.color { shown } else { print_ready(shown) };
            let pp = jaq_json::write::Pp {
                indent: None,
                sort_keys: self.sort_keys,
                styles: jaq_json::write::Styles::default(),
                sep_space: false,
            };
            let mut json = Vec::new();
            let _ = jaq_json::write::write(&mut json, &pp, 0, &shown);
            if self.ascii_output {
                json = ascii_escaped(&json);
            }
            if self.color {
                json = colorize(&json, &self.styles);
            }
            let _ = err.write_all(&json);
            let _ = writeln!(err);
        } else {
            match value {
                Val::TStr(text) | Val::BStr(text) => {
                    let _ = err.write_all(text);
                }
                other => {
                    let _ = write!(err, "{}", compact_json(&print_ready(other.clone())));
                }
            }
        }
        let _ = err.flush();
    }
}

/// @param debug: whether the call was `debug`. @param value: the value called on.
fn write_side(debug: bool, value: &Val) {
    // @param slot: side sink slot.
    let write = |slot: &std::cell::RefCell<Option<SideSink>>| {
        if let Some(sink) = slot.borrow_mut().as_mut() {
            sink.write(debug, value);
        }
    };
    SIDE_SINK.with(write);
}

/// @param cv: context and the value `debug` was called on.
fn debug_value(cv: jaq_core::Cv<data::JustLut<Val>>) -> jaq_core::ValXs<Val> {
    write_side(true, &cv.1);
    jaq_core::box_iter::box_once(Ok(cv.1))
}

/// @param cv: context and the value `stderr` was called on.
fn stderr_value(cv: jaq_core::Cv<data::JustLut<Val>>) -> jaq_core::ValXs<Val> {
    write_side(false, &cv.1);
    jaq_core::box_iter::box_once(Ok(cv.1))
}

/// @param value: the value `halt_error` was called on, or None to clear it.
fn set_halt_value(value: Option<Val>) {
    // @param slot: halt value slot.
    let set = |slot: &std::cell::RefCell<Option<Val>>| *slot.borrow_mut() = value;
    HALT_VALUE.with(set);
}

/// @returns the value `halt_error` was called on, if any.
fn take_halt_value() -> Option<Val> {
    // @param slot: halt value slot.
    let take = |slot: &std::cell::RefCell<Option<Val>>| slot.borrow_mut().take();
    HALT_VALUE.with(take)
}

/// @param cv: context and the value `halt_error` was called on.
fn halt_error(mut cv: jaq_core::Cv<data::JustLut<Val>>) -> jaq_core::ValXs<Val> {
    let code = cv.0.pop_var();
    let Some(code) = code.as_f64() else {
        let shown = compact_json(&print_ready(cv.1.clone()));
        let shown = if shown.len() > 14 { format!("{}...", String::from_utf8_lossy(&shown.as_bytes()[..11])) } else { shown };
        let message = format!("{} ({shown}) halt_error/1: number required", type_name(&cv.1));
        return jaq_core::box_iter::box_once(Err(jaq_core::Exn::from(jaq_core::Error::str(message))));
    };
    set_halt_value(Some(cv.1));
    jaq_core::box_iter::box_once(Err(jaq_core::Exn::halt(halt_status(code))))
}

/// One located input value waiting for `input` / `inputs` in stream mode.
struct QueuedInput {
    index: usize,
    value: Val,
    filename: Option<String>,
    line: usize,
}

/// File errors for a streaming top-level invocation, in the order its reads encounter them.
struct StreamFileErrors {
    tail: stream_reads::Tail,
    items: Failures,
    next: usize,
    status: u8,
}

/// Located inputs not yet consumed, the location last read, and the end location.
struct InputQueue {
    waiting: std::collections::VecDeque<QueuedInput>,
    total: usize,
    filename: Option<String>,
    line: usize,
    end_filename: Option<String>,
    end_line: usize,
    end_seen: bool,
    slurp: bool,
    file_errors: Option<Box<StreamFileErrors>>,
}

thread_local! {
    /// The input queue of the filter now running on this thread.
    static INPUT_QUEUE: std::cell::RefCell<Option<InputQueue>> = const { std::cell::RefCell::new(None) };
}

/// @param queue: the queue to install, or None. @returns the queue it replaced.
fn set_input_queue(queue: Option<InputQueue>) -> Option<InputQueue> {
    // @param slot: input queue slot.
    let set = |slot: &std::cell::RefCell<Option<InputQueue>>| std::mem::replace(&mut *slot.borrow_mut(), queue);
    INPUT_QUEUE.with(set)
}

/// Restores the input queue it replaced when dropped.
struct InputQueueGuard(Option<InputQueue>);

impl Drop for InputQueueGuard {
    fn drop(&mut self) {
        set_input_queue(self.0.take());
    }
}

/// @param o: parsed options. @returns whether `--seq --stream-errors` stream mode is active.
fn stream_mode(o: &Options) -> bool {
    o.seq && o.stream_errors && !o.raw_input && !o.yaml
}

/// @param shown: a `file:line` location or `<unknown>` (no location read yet, as jq's null / 0).
/// @returns its filename and line; a filename may contain `:`, only a numeric suffix is the line.
fn split_location(shown: &str) -> (Option<String>, usize) {
    if shown == "<unknown>" {
        return (None, 0);
    }
    match shown.rsplit_once(':') {
        Some((name, line)) => match line.parse() {
            Ok(line) => (Some(name.to_owned()), line),
            Err(_) => (Some(shown.to_owned()), 0),
        },
        None => (Some(shown.to_owned()), 0),
    }
}

/// @returns the next queued input as index, value and shown location, recording its location.
fn pop_queued_current() -> Option<(usize, Val, String)> {
    // @param slot: input queue slot.
    let pop = |slot: &std::cell::RefCell<Option<InputQueue>>| {
        let mut slot = slot.borrow_mut();
        let queue = slot.as_mut()?;
        if let Some(errors) = queue.file_errors.as_mut() {
            let index = match queue.waiting.front() {
                Some(item) => item.index,
                None => queue.total.saturating_add(usize::from(queue.end_seen)),
            };
            if matches!(errors.items.get(errors.next), Some((position, _, _)) if *position <= index) {
                // @param sink: diagnostic sink for this filter.
                let report = |sink: &mut Option<SideSink>| {
                    if let Some(sink) = sink
                        && let Some(err) = sink.err.as_mut()
                    {
                        print_failures(err.as_mut(), &errors.items, &mut errors.next, index, &mut errors.status);
                    }
                };
                SIDE_SINK.with_borrow_mut(report);
            }
        }
        let Some(next) = queue.waiting.pop_front() else {
            if let Some(errors) = queue.file_errors.as_ref() {
                if queue.end_seen {
                    queue.filename = errors.tail.repeat.0.clone();
                    queue.line = errors.tail.repeat.1;
                } else {
                    queue.filename = queue.end_filename.clone();
                    queue.line = queue.end_line;
                    queue.end_seen = true;
                }
            } else if queue.slurp || queue.end_seen {
                queue.filename = None;
                queue.line = 0;
            } else {
                queue.end_seen = true;
                queue.filename = queue.end_filename.clone();
                queue.line = queue.end_line;
            }
            return None;
        };
        queue.filename = next.filename.clone();
        queue.line = next.line;
        if let Some(errors) = queue.file_errors.as_mut()
            && errors.tail.pauses.front() == Some(&next.index)
        {
            errors.tail.pauses.pop_front();
            return None;
        }
        let shown = match &next.filename {
            Some(name) => format!("{name}:{}", next.line),
            None => "<unknown>".to_owned(),
        };
        Some((next.index, next.value, shown))
    };
    INPUT_QUEUE.with(pop)
}

/// @returns the status of file errors actually encountered by the streaming filter.
fn queued_file_status() -> u8 {
    // @param queue: current filter input queue.
    let status = |queue: &Option<InputQueue>| match queue {
        Some(InputQueue { file_errors: Some(errors), .. }) => errors.status,
        _ => 0,
    };
    INPUT_QUEUE.with_borrow(status)
}

/// @returns the next queued value for `input` / `inputs`, recording its location.
fn take_queued_input() -> Option<Val> {
    // @param current: queued index, value and shown location.
    pop_queued_current().map(|current| current.1)
}

/// @returns the filename and line last read, or None and 0 before any input.
fn queued_location() -> (Option<String>, usize) {
    // @param slot: input queue slot.
    let read = |slot: &std::cell::RefCell<Option<InputQueue>>| match &*slot.borrow() {
        Some(queue) => (queue.filename.clone(), queue.line),
        None => (None, 0),
    };
    INPUT_QUEUE.with(read)
}

/// @returns the shown location last read, as runtime errors report it.
fn queued_shown() -> String {
    match queued_location() {
        (Some(name), line) => format!("{name}:{line}"),
        (None, _) => "<unknown>".to_owned(),
    }
}

/// @returns the index of the next unconsumed input, or the input count when drained.
fn queued_next_index() -> usize {
    // @param slot: input queue slot.
    let read = |slot: &std::cell::RefCell<Option<InputQueue>>| match &*slot.borrow() {
        Some(queue) => {
            // @param next: next queued input.
            queue.waiting.front().map_or(queue.total, |next| next.index)
        }
        None => 0,
    };
    INPUT_QUEUE.with(read)
}

/// @param cv: context and the value `input` was called on.
fn input_value(cv: jaq_core::Cv<data::JustLut<Val>>) -> jaq_core::ValXs<Val> {
    let _ = cv;
    match take_queued_input() {
        Some(value) => jaq_core::box_iter::box_once(Ok(value)),
        None => jaq_core::box_iter::box_once(Err(jaq_core::Exn::from(jaq_core::Error::str("break")))),
    }
}

/// @param cv: context and the value `inputs` was called on.
fn inputs_value(cv: jaq_core::Cv<data::JustLut<Val>>) -> jaq_core::ValXs<Val> {
    let _ = cv;
    Box::new(std::iter::from_fn(take_queued_input).map(Ok))
}

/// @param cv: context and the value `input_filename` was called on.
fn input_filename_value(cv: jaq_core::Cv<data::JustLut<Val>>) -> jaq_core::ValXs<Val> {
    let _ = cv;
    let value = match queued_location().0 {
        Some(name) => Val::from(name),
        None => Val::Null,
    };
    jaq_core::box_iter::box_once(Ok(value))
}

/// @param line: a line number. @returns it as an integer JSON number, as jq prints it.
fn line_value(line: usize) -> Val {
    Val::from(line)
}

/// @param cv: context and the value `input_line_number` was called on.
fn input_line_number_value(cv: jaq_core::Cv<data::JustLut<Val>>) -> jaq_core::ValXs<Val> {
    let _ = cv;
    jaq_core::box_iter::box_once(Ok(line_value(queued_location().1)))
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

#[derive(Clone, Copy, PartialEq)]
enum SeqFrame {
    ArrFirst,
    ArrValue,
    ArrSep,
    ObjFirst,
    ObjKey,
    ObjColon(bool),
    ObjValue,
    ObjSep,
}

/// Values read from json-seq, by end index, and failures by preceding value count.
type SeqValues = Vec<(usize, Val)>;
type Failures = Vec<(usize, String, u8)>;

/// @param sorted: ascending indexes. @param bound: exclusive bound. @returns how many indexes are below it.
fn sorted_before(sorted: &[usize], bound: usize) -> usize {
    let mut low = 0;
    let mut high = sorted.len();
    while low < high {
        let mid = low + (high - low) / 2;
        if sorted[mid] < bound {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    low
}

/// @param lines: newline indexes in the input. @param pos: index just past the error.
/// @param what: error text. @param resync: add jq's resync note. @returns the error text with its place.
fn seq_message(lines: &[usize], pos: usize, what: &str, resync: bool) -> String {
    let before = sorted_before(lines, pos);
    let line = before + 1;
    let column = if before == 0 { pos } else { pos - lines[before - 1] - 1 };
    let note = if resync { " (need RS to resync)" } else { "" };
    format!("{what} at line {line}, column {column}{note}")
}

/// @param lines: newline indexes in the input. @param pos: index just past the error.
/// @param what: error text. @param resync: add jq's resync note. @param errors: errors to add to.
fn seq_error(lines: &[usize], pos: usize, what: &str, resync: bool, errors: &mut Vec<(usize, String)>) {
    errors.push((pos, format!("ignoring parse error: {}", seq_message(lines, pos, what, resync))));
}

/// @param stack: open containers. @param start: top-level value start.
fn seq_reset(stack: &mut Vec<SeqFrame>, start: &mut Option<usize>) {
    stack.clear();
    *start = None;
}

/// @param lines: newline indexes. @param pos: index just past the error. @param what: error text.
/// @param stack: open containers. @param start: top-level value start. @param errors: errors to add to.
fn seq_fail(
    lines: &[usize],
    pos: usize,
    what: &str,
    stack: &mut Vec<SeqFrame>,
    start: &mut Option<usize>,
    errors: &mut Vec<(usize, String)>,
) {
    seq_error(lines, pos, what, true, errors);
    seq_reset(stack, start);
}

enum SeqString {
    Ok(usize),
    Bad(usize, &'static str),
    Cut(usize),
}

/// @param data: input bytes. @param at: first hex digit index. @returns the four-digit hex value there, if present.
fn seq_hex(data: &[u8], at: usize) -> Option<u32> {
    let digits = data.get(at..at + 4)?;
    let mut value = 0u32;
    for digit in digits {
        value = value * 16 + char::from(*digit).to_digit(16)?;
    }
    Some(value)
}

/// @param data: input bytes. @param start: opening quote index. @returns how the string scan ended.
fn seq_string(data: &[u8], start: usize) -> SeqString {
    let mut bad: Option<&'static str> = None;
    let mut i = start + 1;
    while i < data.len() {
        match data[i] {
            0x1e => return SeqString::Cut(i),
            b'"' => {
                return match bad {
                    Some(what) => SeqString::Bad(i + 1, what),
                    None => SeqString::Ok(i + 1),
                };
            }
            b'\\' => {
                let Some(esc) = data.get(i + 1) else {
                    return SeqString::Cut(data.len());
                };
                if *esc == 0x1e {
                    return SeqString::Cut(i + 1);
                }
                match *esc {
                    b'"' => i += 2,
                    b'\\' => i += 2,
                    b'/' => i += 2,
                    b'b' => i += 2,
                    b'f' => i += 2,
                    b'n' => i += 2,
                    b'r' => i += 2,
                    b't' => i += 2,
                    b'u' => match seq_hex(data, i + 2) {
                        Some(value) => {
                            if (0xd800..0xdc00).contains(&value) {
                                let low = if data.get(i + 6) == Some(&b'\\') && data.get(i + 7) == Some(&b'u') {
                                    seq_hex(data, i + 8)
                                } else {
                                    None
                                };
                                match low {
                                    Some(low) if (0xdc00..0xe000).contains(&low) => i += 12,
                                    _ => {
                                        if bad.is_none() {
                                            bad = Some("Invalid \\uXXXX\\uXXXX surrogate pair escape");
                                        }
                                        i += 6;
                                    }
                                }
                            } else {
                                i += 6;
                            }
                        }
                        None => {
                            let mut at = i + 2;
                            while at < data.len() && at < i + 6 && data[at] != b'"' && data[at] != 0x1e {
                                at += 1;
                            }
                            if at >= data.len() || data[at] == 0x1e {
                                return SeqString::Cut(at);
                            }
                            if at < i + 6 {
                                return SeqString::Bad(at + 1, bad.unwrap_or("Invalid \\uXXXX escape"));
                            }
                            if bad.is_none() {
                                bad = Some("Invalid characters in \\uXXXX escape");
                            }
                            i += 6;
                        }
                    },
                    _ => {
                        if bad.is_none() {
                            bad = Some("Invalid escape");
                        }
                        i += 2;
                    }
                }
            }
            0..=0x1f => {
                if bad.is_none() {
                    bad = Some("Invalid string: control characters from U+0000 through U+001F must be escaped");
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    SeqString::Cut(data.len())
}

#[derive(Clone, Copy, PartialEq)]
enum SeqScalar {
    Number,
    Literal,
    BadLiteral,
    BadNumeric,
}

/// @param token: scalar token bytes. @returns how jq reads the token.
fn seq_scalar(token: &[u8]) -> SeqScalar {
    let mut nul = None;
    for (at, byte) in token.iter().enumerate() {
        if *byte == 0 {
            nul = Some(at);
            break;
        }
    }
    if let Some(nul) = nul
        && seq_scalar(&token[..nul]) == SeqScalar::Number
    {
        return SeqScalar::Number;
    }
    if token == b"true".as_slice() || token == b"false".as_slice() || token == b"null".as_slice() {
        return SeqScalar::Literal;
    }
    if let Some((end, Some(_))) = number_token(token, 0, true, false)
        && end == token.len()
    {
        return SeqScalar::Number;
    }
    if token.first() == Some(&b't') || token.first() == Some(&b'f') || token.starts_with(b"nu") {
        SeqScalar::BadLiteral
    } else {
        SeqScalar::BadNumeric
    }
}

/// @param frame: innermost open container, if any. @returns whether a value there needs a separator first.
fn seq_separator(frame: Option<SeqFrame>) -> bool {
    matches!(frame, Some(SeqFrame::ArrSep)) || matches!(frame, Some(SeqFrame::ObjSep)) || matches!(frame, Some(SeqFrame::ObjColon(_)))
}

/// @param span: value bytes. @returns whether cleaning could change the span.
fn seq_needs_clean(span: &[u8]) -> bool {
    for byte in span {
        if *byte == 0 || *byte >= 0x80 {
            return true;
        }
    }
    for window in span.windows(6) {
        if window[0] == b'\\' && window[1] == b'u' && matches!(seq_hex(window, 2), Some(value) if (0xdc00..0xe000).contains(&value)) {
            return true;
        }
    }
    false
}

/// @param span: value bytes. @param at: lead byte index. @param width: sequence width.
/// @returns whether every byte after the lead is a UTF-8 continuation byte.
fn seq_continuations(span: &[u8], at: usize, width: usize) -> bool {
    for next in &span[at + 1..at + width] {
        if !(0x80..0xc0).contains(next) {
            return false;
        }
    }
    true
}

/// @param span: value bytes. @param at: lead byte index. @param end: string content end. @param width: sequence width.
/// @returns whether the decoded string remainder from the lead byte is shorter than the sequence width.
fn seq_truncated(span: &[u8], at: usize, end: usize, width: usize) -> bool {
    let mut decoded = 0;
    let mut i = at;
    while i < end && decoded < width {
        if span[i] == b'\\' && i + 1 < end {
            if span[i + 1] == b'u' {
                let value = match seq_hex(span, i + 2) {
                    Some(value) if i + 6 <= end => value,
                    _ => return false,
                };
                if (0xd800..0xdc00).contains(&value)
                    && i + 12 <= end
                    && span[i + 6] == b'\\'
                    && span[i + 7] == b'u'
                    && matches!(seq_hex(span, i + 8), Some(low) if (0xdc00..0xe000).contains(&low))
                {
                    decoded += 4;
                    i += 12;
                } else {
                    decoded += match value {
                        0..=0x7f => 1,
                        0x80..=0x7ff => 2,
                        _ => 3,
                    };
                    i += 6;
                }
            } else {
                decoded += 1;
                i += 2;
            }
        } else {
            decoded += 1;
            i += 1;
        }
    }
    decoded < width
}

/// @param span: value bytes. @returns the span as jq reads it: a NUL token tail removed, and a lone
/// low surrogate or a byte sequence that is not UTF-8 in a string replaced by U+FFFD.
fn seq_clean(span: &[u8]) -> Vec<u8> {
    const REPLACEMENT: &[u8] = "\u{fffd}".as_bytes();
    let mut out = Vec::with_capacity(span.len());
    let mut i = 0;
    while i < span.len() {
        let byte = span[i];
        if byte == b'"' {
            let mut end = i + 1;
            while end < span.len() {
                match span[end] {
                    b'\\' => end += 2,
                    b'"' => break,
                    _ => end += 1,
                }
            }
            let end = end.min(span.len());
            out.push(b'"');
            i += 1;
            while i < end {
                let byte = span[i];
                if byte == b'\\' {
                    if span.get(i + 1) == Some(&b'u')
                        && let Some(value) = seq_hex(span, i + 2)
                    {
                        if (0xd800..0xdc00).contains(&value)
                            && span.get(i + 6) == Some(&b'\\')
                            && span.get(i + 7) == Some(&b'u')
                            && matches!(seq_hex(span, i + 8), Some(low) if (0xdc00..0xe000).contains(&low))
                        {
                            out.extend_from_slice(&span[i..i + 12]);
                            i += 12;
                            continue;
                        }
                        if (0xdc00..0xe000).contains(&value) {
                            out.extend_from_slice(b"\\ufffd");
                            i += 6;
                            continue;
                        }
                    }
                    let take = if i + 1 < end { 2 } else { 1 };
                    out.extend_from_slice(&span[i..i + take]);
                    i += take;
                } else if byte < 0x80 {
                    out.push(byte);
                    i += 1;
                } else {
                    let width = match byte {
                        0xc2..=0xdf => 2,
                        0xe0..=0xef => 3,
                        0xf0..=0xf4 => 4,
                        _ => 0,
                    };
                    if width == 0 {
                        out.extend_from_slice(REPLACEMENT);
                        i += 1;
                    } else if seq_truncated(span, i, end, width) {
                        out.extend_from_slice(REPLACEMENT);
                        i = end;
                    } else if seq_continuations(span, i, width) {
                        let mut point = u32::from(byte & (0x7f >> width));
                        for next in &span[i + 1..i + width] {
                            point = (point << 6) | u32::from(next & 0x3f);
                        }
                        let least = match width {
                            2 => 0x80,
                            3 => 0x800,
                            _ => 0x10000,
                        };
                        if point >= least && point <= 0x10ffff && !(0xd800..0xe000).contains(&point) {
                            out.extend_from_slice(&span[i..i + width]);
                        } else {
                            out.extend_from_slice(REPLACEMENT);
                        }
                        i += width;
                    } else {
                        let mut take = 1;
                        while take < width && (0x80..0xc0).contains(&span[i + take]) {
                            take += 1;
                        }
                        out.extend_from_slice(REPLACEMENT);
                        i += take;
                    }
                }
            }
            if end < span.len() {
                out.push(b'"');
                i = end + 1;
            } else {
                i = end;
            }
        } else if byte == 0 {
            while i < span.len() && !b" \t\r\n\x1e[]{},:\"".contains(&span[i]) {
                i += 1;
            }
        } else {
            out.push(byte);
            i += 1;
        }
    }
    out
}

/// @param data: input bytes. @param stack: open containers. @param start: top-level value start.
/// @param values: values read, by end index. @param errors: errors read. @param end: value end index. @param key_string: value is a string.
fn seq_place(
    data: &[u8],
    stack: &mut [SeqFrame],
    start: &mut Option<usize>,
    values: &mut SeqValues,
    errors: &mut Vec<(usize, String)>,
    end: usize,
    key_string: bool,
) {
    match stack.last_mut() {
        None => {
            if let Some(from) = start.take() {
                let span = &data[from..end];
                let cleaned;
                let span = if seq_needs_clean(span) {
                    cleaned = seq_clean(span);
                    &cleaned[..]
                } else {
                    span
                };
                match parse_json_single(span) {
                    Ok(value) => values.push((end, value)),
                    Err(error) => {
                        let message = parse_message(&error, span, 0);
                        let what = message.strip_prefix("parse error: ").unwrap_or(&message);
                        errors.push((end, format!("ignoring parse error: {what}")));
                    }
                }
            }
        }
        Some(frame) => {
            *frame = match *frame {
                SeqFrame::ArrFirst => SeqFrame::ArrSep,
                SeqFrame::ArrValue => SeqFrame::ArrSep,
                SeqFrame::ObjValue => SeqFrame::ObjSep,
                SeqFrame::ObjFirst => SeqFrame::ObjColon(key_string),
                SeqFrame::ObjKey => SeqFrame::ObjColon(key_string),
                other => other,
            };
        }
    }
}

/// @param data: json-seq input bytes. @returns the values jq reads and its ignored parse errors, by stream position.
fn seq_parse(data: &[u8]) -> (SeqValues, Vec<(usize, String)>) {
    let mut values = Vec::new();
    let mut errors = Vec::new();
    let mut lines = Vec::new();
    for (index, byte) in data.iter().enumerate() {
        if *byte == 10 {
            lines.push(index);
        }
    }
    let mut first = None;
    for (index, byte) in data.iter().enumerate() {
        if *byte == 0x1e {
            first = Some(index);
            break;
        }
    }
    let Some(first) = first else {
        seq_error(&lines, data.len(), "Unfinished abandoned text at EOF", false, &mut errors);
        return (values, errors);
    };
    let mut i = first + 1;
    let mut stack: Vec<SeqFrame> = Vec::new();
    let mut start: Option<usize> = None;
    while i < data.len() {
        let byte = data[i];
        if byte == b' ' || byte == b'\t' || byte == b'\r' || byte == b'\n' {
            i += 1;
            continue;
        }
        let top = stack.last().copied();
        match byte {
            0x1e => {
                let before = data[i - 1];
                if !stack.is_empty() && before != b' ' && before != b'\t' && before != b'\r' && before != b'\n' {
                    seq_error(&lines, i + 1, "Truncated value", false, &mut errors);
                }
                seq_reset(&mut stack, &mut start);
                i += 1;
            }
            b'[' | b'{' => {
                if seq_separator(top) {
                    seq_fail(&lines, i + 1, "Expected separator between values", &mut stack, &mut start, &mut errors);
                } else {
                    if stack.is_empty() {
                        start = Some(i);
                    }
                    stack.push(if byte == b'[' { SeqFrame::ArrFirst } else { SeqFrame::ObjFirst });
                }
                i += 1;
            }
            b']' => {
                match top {
                    Some(SeqFrame::ArrFirst) | Some(SeqFrame::ArrSep) => {
                        stack.pop();
                        seq_place(data, &mut stack, &mut start, &mut values, &mut errors, i + 1, false);
                    }
                    Some(SeqFrame::ArrValue) => {
                        seq_fail(&lines, i + 1, "Expected another array element", &mut stack, &mut start, &mut errors);
                    }
                    _ => {
                        seq_fail(&lines, i + 1, "Unmatched ']'", &mut stack, &mut start, &mut errors);
                    }
                }
                i += 1;
            }
            b'}' => {
                match top {
                    Some(SeqFrame::ObjFirst) | Some(SeqFrame::ObjSep) => {
                        stack.pop();
                        seq_place(data, &mut stack, &mut start, &mut values, &mut errors, i + 1, false);
                    }
                    Some(SeqFrame::ObjKey) => {
                        seq_fail(&lines, i + 1, "Expected another key-value pair", &mut stack, &mut start, &mut errors);
                    }
                    Some(SeqFrame::ObjColon(_)) | Some(SeqFrame::ArrSep) => {
                        seq_fail(&lines, i + 1, "Objects must consist of key:value pairs", &mut stack, &mut start, &mut errors);
                    }
                    _ => {
                        seq_fail(&lines, i + 1, "Unmatched '}'", &mut stack, &mut start, &mut errors);
                    }
                }
                i += 1;
            }
            b',' => {
                match top {
                    Some(SeqFrame::ArrSep) => {
                        if let Some(frame) = stack.last_mut() {
                            *frame = SeqFrame::ArrValue;
                        }
                    }
                    Some(SeqFrame::ObjSep) => {
                        if let Some(frame) = stack.last_mut() {
                            *frame = SeqFrame::ObjKey;
                        }
                    }
                    Some(SeqFrame::ObjColon(_)) => {
                        seq_fail(&lines, i + 1, "Objects must consist of key:value pairs", &mut stack, &mut start, &mut errors);
                    }
                    _ => {
                        seq_fail(&lines, i + 1, "Expected value before ','", &mut stack, &mut start, &mut errors);
                    }
                }
                i += 1;
            }
            b':' => {
                match top {
                    Some(SeqFrame::ObjColon(true)) => {
                        if let Some(frame) = stack.last_mut() {
                            *frame = SeqFrame::ObjValue;
                        }
                    }
                    Some(SeqFrame::ObjColon(false)) => {
                        seq_fail(&lines, i + 1, "Object keys must be strings", &mut stack, &mut start, &mut errors);
                    }
                    Some(SeqFrame::ArrSep) | Some(SeqFrame::ObjSep) => {
                        seq_fail(&lines, i + 1, "':' not as part of an object", &mut stack, &mut start, &mut errors);
                    }
                    _ => {
                        seq_fail(&lines, i + 1, "Expected string key before ':'", &mut stack, &mut start, &mut errors);
                    }
                }
                i += 1;
            }
            b'"' => match seq_string(data, i) {
                SeqString::Cut(at) if at < data.len() => {
                    seq_error(&lines, at + 1, "Truncated value", false, &mut errors);
                    seq_reset(&mut stack, &mut start);
                    i = at + 1;
                }
                SeqString::Cut(_) => {
                    seq_error(&lines, data.len(), "Unfinished string at EOF", false, &mut errors);
                    seq_reset(&mut stack, &mut start);
                    i = data.len();
                }
                SeqString::Bad(end, what) => {
                    seq_error(&lines, end, what, true, &mut errors);
                    seq_reset(&mut stack, &mut start);
                    i = end;
                }
                SeqString::Ok(end) => {
                    if seq_separator(top) {
                        seq_fail(&lines, end, "Expected separator between values", &mut stack, &mut start, &mut errors);
                    } else {
                        if stack.is_empty() {
                            start = Some(i);
                        }
                        seq_place(data, &mut stack, &mut start, &mut values, &mut errors, end, true);
                    }
                    i = end;
                }
            },
            _ => {
                let mut end = i;
                while end < data.len() {
                    let next = data[end];
                    if next == b' '
                        || next == b'\t'
                        || next == b'\r'
                        || next == b'\n'
                        || next == 0x1e
                        || next == b'['
                        || next == b']'
                        || next == b'{'
                        || next == b'}'
                        || next == b','
                        || next == b':'
                        || next == b'"'
                    {
                        break;
                    }
                    end += 1;
                }
                let kind = seq_scalar(&data[i..end]);
                if kind == SeqScalar::BadLiteral || kind == SeqScalar::BadNumeric {
                    let what = if kind == SeqScalar::BadLiteral { "Invalid literal" } else { "Invalid numeric literal" };
                    match data.get(end) {
                        None => {
                            seq_error(&lines, data.len(), &format!("{what} at EOF"), false, &mut errors);
                            seq_reset(&mut stack, &mut start);
                            i = data.len();
                        }
                        Some(0x1e) => {
                            seq_error(&lines, end + 1, "Truncated value", false, &mut errors);
                            seq_reset(&mut stack, &mut start);
                            i = end + 1;
                        }
                        Some(_) => {
                            seq_error(&lines, end + 1, what, true, &mut errors);
                            seq_reset(&mut stack, &mut start);
                            i = end + 1;
                        }
                    }
                    continue;
                }
                if seq_separator(top) {
                    match data.get(end) {
                        None => {
                            seq_error(&lines, data.len(), "Expected separator between values at EOF", false, &mut errors);
                            seq_reset(&mut stack, &mut start);
                            i = data.len();
                        }
                        Some(0x1e) => {
                            seq_error(&lines, end + 1, "Truncated value", false, &mut errors);
                            seq_reset(&mut stack, &mut start);
                            i = end + 1;
                        }
                        Some(_) => {
                            seq_fail(&lines, end + 1, "Expected separator between values", &mut stack, &mut start, &mut errors);
                            i = end + 1;
                        }
                    }
                    continue;
                }
                match data.get(end) {
                    None => {
                        if !stack.is_empty() {
                            seq_error(&lines, data.len(), "Unfinished JSON term at EOF", false, &mut errors);
                        } else if kind == SeqScalar::Number {
                            let what = "Potentially truncated top-level numeric value at EOF";
                            seq_error(&lines, data.len(), what, false, &mut errors);
                        } else {
                            start = Some(i);
                            seq_place(data, &mut stack, &mut start, &mut values, &mut errors, end, false);
                        }
                        seq_reset(&mut stack, &mut start);
                        i = data.len();
                    }
                    Some(0x1e) => {
                        let what = if stack.is_empty() && kind == SeqScalar::Number {
                            "Potentially truncated top-level numeric value"
                        } else {
                            "Truncated value"
                        };
                        seq_error(&lines, end + 1, what, false, &mut errors);
                        seq_reset(&mut stack, &mut start);
                        i = end + 1;
                    }
                    Some(b',') => {
                        match top {
                            Some(SeqFrame::ArrFirst) | Some(SeqFrame::ArrValue) => {
                                seq_place(data, &mut stack, &mut start, &mut values, &mut errors, end, false);
                                if let Some(frame) = stack.last_mut() {
                                    *frame = SeqFrame::ArrValue;
                                }
                            }
                            Some(SeqFrame::ObjValue) => {
                                seq_place(data, &mut stack, &mut start, &mut values, &mut errors, end, false);
                                if let Some(frame) = stack.last_mut() {
                                    *frame = SeqFrame::ObjKey;
                                }
                            }
                            Some(SeqFrame::ObjFirst) | Some(SeqFrame::ObjKey) => {
                                seq_fail(&lines, end + 1, "Objects must consist of key:value pairs", &mut stack, &mut start, &mut errors);
                            }
                            _ => {
                                seq_fail(&lines, end + 1, "Expected value before ','", &mut stack, &mut start, &mut errors);
                            }
                        }
                        i = end + 1;
                    }
                    Some(b':') => {
                        match top {
                            Some(SeqFrame::ObjFirst) | Some(SeqFrame::ObjKey) => {
                                seq_error(&lines, end + 1, "Object keys must be strings", true, &mut errors);
                            }
                            Some(SeqFrame::ArrFirst) => {
                                seq_error(&lines, end + 1, "':' not as part of an object", true, &mut errors);
                            }
                            Some(SeqFrame::ArrValue) => {
                                seq_error(&lines, end + 1, "':' not as part of an object", true, &mut errors);
                            }
                            Some(SeqFrame::ObjValue) => {
                                seq_error(&lines, end + 1, "':' not as part of an object", true, &mut errors);
                            }
                            _ => {
                                seq_error(&lines, end + 1, "Expected string key before ':'", true, &mut errors);
                            }
                        }
                        seq_reset(&mut stack, &mut start);
                        i = end + 1;
                    }
                    Some(b']') => {
                        match top {
                            Some(SeqFrame::ArrFirst) | Some(SeqFrame::ArrValue) => {
                                seq_place(data, &mut stack, &mut start, &mut values, &mut errors, end, false);
                                stack.pop();
                                seq_place(data, &mut stack, &mut start, &mut values, &mut errors, end + 1, false);
                            }
                            _ => {
                                seq_fail(&lines, end + 1, "Unmatched ']'", &mut stack, &mut start, &mut errors);
                            }
                        }
                        i = end + 1;
                    }
                    Some(b'}') => {
                        match top {
                            Some(SeqFrame::ObjValue) => {
                                seq_place(data, &mut stack, &mut start, &mut values, &mut errors, end, false);
                                stack.pop();
                                seq_place(data, &mut stack, &mut start, &mut values, &mut errors, end + 1, false);
                            }
                            Some(SeqFrame::ArrFirst) => {
                                seq_fail(&lines, end + 1, "Objects must consist of key:value pairs", &mut stack, &mut start, &mut errors);
                            }
                            Some(SeqFrame::ArrValue) => {
                                seq_fail(&lines, end + 1, "Objects must consist of key:value pairs", &mut stack, &mut start, &mut errors);
                            }
                            Some(SeqFrame::ObjFirst) => {
                                seq_fail(&lines, end + 1, "Objects must consist of key:value pairs", &mut stack, &mut start, &mut errors);
                            }
                            Some(SeqFrame::ObjKey) => {
                                seq_fail(&lines, end + 1, "Objects must consist of key:value pairs", &mut stack, &mut start, &mut errors);
                            }
                            _ => {
                                seq_fail(&lines, end + 1, "Unmatched '}'", &mut stack, &mut start, &mut errors);
                            }
                        }
                        i = end + 1;
                    }
                    Some(_) => {
                        if stack.is_empty() {
                            start = Some(i);
                        }
                        seq_place(data, &mut stack, &mut start, &mut values, &mut errors, end, false);
                        i = end;
                    }
                }
            }
        }
    }
    if !stack.is_empty() {
        seq_error(&lines, data.len(), "Unfinished JSON term at EOF", false, &mut errors);
    }
    (values, errors)
}

#[derive(Clone, Copy, PartialEq)]
enum StreamState {
    First,
    AfterComma,
    Colon,
    ObjValue,
    Sep,
}

#[derive(Clone, Copy, PartialEq)]
enum StreamExpect {
    Top,
    Value,
    Key,
    Colon,
    Sep,
}

/// One open container in stream mode, with its path and last leaf path.
struct StreamFrame {
    object: bool,
    path: Vec<Val>,
    state: StreamState,
    index: usize,
    key: Option<Val>,
    pending_key: Option<Val>,
    pending_key_string: bool,
    nonempty: bool,
    last_leaf: Vec<Val>,
}

/// A scalar or string leaf not yet confirmed by a separator or close.
struct StreamPending {
    value: Val,
    path: Vec<Val>,
    string: bool,
}

/// Stream generator state: events by end index, open frames and pending leaf.
struct StreamGen {
    events: SeqValues,
    lookahead: Option<Vec<usize>>,
    pauses: Vec<(usize, usize)>,
    resync: bool,
    frames: Vec<StreamFrame>,
    pending: Option<StreamPending>,
    lines: Vec<usize>,
    eof_error: bool,
    last_scalar_null: bool,
}

/// @param path: path components. @returns the path as a JSON array value.
fn stream_path(path: &[Val]) -> Val {
    path.iter().cloned().collect()
}

/// @param span: scalar or string bytes. @returns the leaf value jq reads, if any.
fn stream_leaf(span: &[u8]) -> Option<Val> {
    let cleaned;
    let span = if seq_needs_clean(span) {
        cleaned = seq_clean(span);
        &cleaned[..]
    } else {
        span
    };
    parse_json_single(span).ok()
}

/// @param machine: generator. @returns the path of the slot now being filled.
fn stream_slot(machine: &StreamGen) -> Vec<Val> {
    let Some(frame) = machine.frames.last() else { return Vec::new() };
    let mut path = frame.path.clone();
    if frame.object {
        path.push(match frame.state {
            StreamState::ObjValue | StreamState::Sep => frame.key.clone().unwrap_or(Val::Null),
            _ => Val::Null,
        });
    } else {
        path.push(Val::from(frame.index));
    }
    path
}

/// @param machine: generator. @returns what the next token must be.
fn stream_expect(machine: &StreamGen) -> StreamExpect {
    let Some(frame) = machine.frames.last() else { return StreamExpect::Top };
    if frame.object {
        match frame.state {
            StreamState::First | StreamState::AfterComma => StreamExpect::Key,
            StreamState::Colon => StreamExpect::Colon,
            StreamState::ObjValue => StreamExpect::Value,
            StreamState::Sep => StreamExpect::Sep,
        }
    } else if frame.state == StreamState::Sep {
        StreamExpect::Sep
    } else {
        StreamExpect::Value
    }
}

/// @param machine: generator. @param pos: index just past the error. @param what: error text.
/// @param resync: add jq's resync note. @param path: error path.
fn stream_error(machine: &mut StreamGen, pos: usize, what: &str, resync: bool, path: Vec<Val>) {
    let message = seq_message(&machine.lines, pos, what, resync);
    if resync {
        machine.resync = true;
    }
    machine.events.push((pos, vec![Val::from(message), stream_path(&path)].into_iter().collect()));
}

/// @param machine: generator. @param path: leaf path. @param value: leaf value. @param pos: end index.
fn stream_emit(machine: &mut StreamGen, path: Vec<Val>, value: Val, pos: usize) {
    machine.events.push((pos, vec![stream_path(&path), value].into_iter().collect()));
    for frame in &mut machine.frames {
        frame.last_leaf = path.clone();
    }
    if let Some(frame) = machine.frames.last_mut() {
        frame.nonempty = true;
    }
}

/// @param machine: generator. @param pos: end index for a pending top-level leaf. @param ahead: an additional byte triggered this value.
fn stream_flush_top(machine: &mut StreamGen, pos: usize, ahead: bool) {
    if machine.frames.is_empty()
        && let Some(pending) = machine.pending.take()
    {
        if ahead && let Some(indices) = machine.lookahead.as_mut() {
            indices.push(machine.events.len());
        }
        stream_emit(machine, pending.path, pending.value, pos);
    }
}

/// @param machine: generator.
fn stream_reset(machine: &mut StreamGen) {
    machine.frames.clear();
    machine.pending = None;
}

/// @param machine: generator. @param pos: index just past the closing bracket.
fn stream_close(machine: &mut StreamGen, pos: usize) {
    let Some(frame) = machine.frames.pop() else { return };
    let last = if frame.nonempty {
        let closer: Vec<Val> = frame.last_leaf.iter().take(frame.path.len() + 1).cloned().collect();
        machine.events.push((pos, vec![stream_path(&closer)].into_iter().collect()));
        frame.last_leaf.clone()
    } else {
        let empty: Val = if frame.object { Val::obj(jaq_json::Map::default()) } else { Vec::<Val>::new().into_iter().collect() };
        machine.events.push((pos, vec![stream_path(&frame.path), empty].into_iter().collect()));
        frame.path.clone()
    };
    machine.pending = None;
    if let Some(parent) = machine.frames.last_mut() {
        parent.state = StreamState::Sep;
        parent.nonempty = true;
        parent.last_leaf = last;
    }
}

/// @param data: json-seq input bytes. @param track_reads: record lookahead triggers for recovering file-read order.
fn seq_stream_parse(data: &[u8], track_reads: bool) -> stream_reads::Parsed {
    let mut lines = Vec::new();
    for (index, byte) in data.iter().enumerate() {
        if *byte == 10 {
            lines.push(index);
        }
    }
    let mut machine = StreamGen {
        events: Vec::new(),
        lookahead: track_reads.then(Vec::new),
        pauses: Vec::new(),
        resync: false,
        frames: Vec::new(),
        pending: None,
        lines,
        eof_error: false,
        last_scalar_null: false,
    };
    let mut first = None;
    for (index, byte) in data.iter().enumerate() {
        if *byte == 0x1e {
            first = Some(index);
            break;
        }
    }
    let Some(first) = first else {
        machine.eof_error = true;
        stream_error(&mut machine, data.len(), "Unfinished abandoned text at EOF", false, Vec::new());
        return stream_reads::Parsed { values: machine.events, eof_error: true, before_eof: 0, lookahead: Vec::new(), pauses: Vec::new() };
    };
    let mut before_eof = None;
    let mut i = first + 1;
    while i < data.len() {
        let byte = data[i];
        if byte == b' ' || byte == b'\t' || byte == b'\r' || byte == b'\n' {
            i += 1;
            continue;
        }
        if byte == 0x1e {
            if machine.frames.is_empty() {
                let count = machine.events.len();
                stream_flush_top(&mut machine, i + 1, false);
                if track_reads && !machine.resync && machine.events.len() == count {
                    machine.pauses.push((count, i + 1));
                }
                machine.resync = false;
            } else {
                let path = stream_slot(&machine);
                stream_error(&mut machine, i + 1, "Truncated value", false, path);
                stream_reset(&mut machine);
            }
            i += 1;
            continue;
        }
        if byte == b'[' || byte == b'{' {
            let object = byte == b'{';
            match stream_expect(&machine) {
                StreamExpect::Key => {
                    let after = match machine.frames.last() {
                        Some(frame) if frame.state == StreamState::First => "'{'",
                        _ => "',' in object",
                    };
                    let what = format!("Expected string key after {after}, not '{}'", char::from(byte));
                    let path = stream_slot(&machine);
                    stream_error(&mut machine, i + 1, &what, true, path);
                    stream_reset(&mut machine);
                }
                StreamExpect::Colon => {
                    let path = stream_slot(&machine);
                    stream_error(&mut machine, i + 1, "Expected a separator between values", true, path);
                    stream_reset(&mut machine);
                }
                StreamExpect::Sep if machine.pending.is_some() || object => {
                    let path = stream_slot(&machine);
                    stream_error(&mut machine, i + 1, "Expected a separator between values", true, path);
                    stream_reset(&mut machine);
                }
                _ => {
                    stream_flush_top(&mut machine, i, true);
                    let path = stream_slot(&machine);
                    let path = if machine.frames.is_empty() { Vec::new() } else { path };
                    machine.frames.push(StreamFrame {
                        object,
                        path,
                        state: StreamState::First,
                        index: 0,
                        key: None,
                        pending_key: None,
                        pending_key_string: false,
                        nonempty: false,
                        last_leaf: Vec::new(),
                    });
                }
            }
            i += 1;
            continue;
        }
        if byte == b']' || byte == b'}' {
            let object = byte == b'}';
            let Some(frame) = machine.frames.last() else {
                let what = format!("Unmatched '{}' at the top-level", char::from(byte));
                stream_error(&mut machine, i + 1, &what, true, Vec::new());
                machine.pending = None;
                i += 1;
                continue;
            };
            let (same, state) = (frame.object == object, frame.state);
            if same && state == StreamState::First {
                stream_close(&mut machine, i + 1);
            } else if same && state == StreamState::Sep {
                if let Some(pending) = machine.pending.take() {
                    stream_emit(&mut machine, pending.path, pending.value, i + 1);
                }
                stream_close(&mut machine, i + 1);
            } else {
                let what = match (object, frame.object, state) {
                    (false, false, StreamState::AfterComma) => "Expected another array element",
                    (true, true, StreamState::AfterComma) => "Expected another key:value pair",
                    (true, true, StreamState::Colon) => "Objects must consist of key:value pairs",
                    (true, true, StreamState::ObjValue) => "Missing value in key:value pair",
                    (true, false, StreamState::AfterComma) => "Expected another key:value pair",
                    (false, true, StreamState::AfterComma) => "Expected another array element",
                    (true, false, _) => "Unmatched '}' in the middle of an array",
                    _ => "Unmatched ']' in the middle of an object",
                };
                let path = stream_slot(&machine);
                stream_error(&mut machine, i + 1, what, true, path);
                stream_reset(&mut machine);
            }
            i += 1;
            continue;
        }
        if byte == b',' {
            if machine.frames.is_empty() {
                stream_error(&mut machine, i + 1, "Expected value before ','", true, Vec::new());
                machine.pending = None;
            } else if matches!(machine.frames.last(), Some(frame) if frame.state == StreamState::Sep) {
                if let Some(pending) = machine.pending.take() {
                    stream_emit(&mut machine, pending.path, pending.value, i + 1);
                }
                if let Some(frame) = machine.frames.last_mut() {
                    if frame.object {
                        frame.key = None;
                        frame.state = StreamState::AfterComma;
                    } else {
                        frame.index += 1;
                        frame.state = StreamState::AfterComma;
                    }
                }
            } else if matches!(machine.frames.last(), Some(frame) if frame.object && frame.state == StreamState::Colon) {
                let path = stream_slot(&machine);
                stream_error(&mut machine, i + 1, "Objects must consist of key:value pairs", true, path);
                stream_reset(&mut machine);
            } else {
                let path = stream_slot(&machine);
                stream_error(&mut machine, i + 1, "Expected value before ','", true, path);
                stream_reset(&mut machine);
            }
            i += 1;
            continue;
        }
        if byte == b':' {
            if machine.frames.is_empty() {
                stream_error(&mut machine, i + 1, "':' not as part of an object", true, Vec::new());
                machine.pending = None;
                i += 1;
                continue;
            }
            let (object, state, key_string) = match machine.frames.last() {
                Some(frame) => (frame.object, frame.state, frame.pending_key_string),
                None => (false, StreamState::First, false),
            };
            if object && state == StreamState::Colon && key_string {
                if let Some(frame) = machine.frames.last_mut() {
                    frame.key = frame.pending_key.take();
                    frame.state = StreamState::ObjValue;
                }
            } else if object && state == StreamState::Sep && matches!(machine.pending.as_ref(), Some(pending) if pending.string) {
                if let Some(pending) = machine.pending.take()
                    && let Some(frame) = machine.frames.last_mut()
                {
                    frame.key = Some(pending.value);
                    frame.state = StreamState::ObjValue;
                }
            } else if object && (state == StreamState::Colon || (state == StreamState::Sep && machine.pending.is_some())) {
                let path = stream_slot(&machine);
                stream_error(&mut machine, i + 1, "Object keys must be strings", true, path);
                stream_reset(&mut machine);
            } else if object {
                let path = stream_slot(&machine);
                stream_error(&mut machine, i + 1, "Expected string key before ':'", true, path);
                stream_reset(&mut machine);
            } else {
                let path = stream_slot(&machine);
                stream_error(&mut machine, i + 1, "':' not as part of an object", true, path);
                stream_reset(&mut machine);
            }
            i += 1;
            continue;
        }
        if byte == b'"' {
            match seq_string(data, i) {
                SeqString::Cut(at) if at < data.len() => {
                    if machine.frames.is_empty() {
                        stream_error(&mut machine, at + 1, "Invalid numeric literal", false, Vec::new());
                    } else {
                        let path = stream_slot(&machine);
                        stream_error(&mut machine, at + 1, "Truncated value", false, path);
                    }
                    stream_reset(&mut machine);
                    i = at + 1;
                }
                SeqString::Cut(_) => {
                    before_eof = Some(machine.events.len());
                    machine.eof_error = true;
                    let path = stream_slot(&machine);
                    stream_error(&mut machine, data.len(), "Unfinished string at EOF", false, path);
                    stream_reset(&mut machine);
                    i = data.len();
                }
                SeqString::Bad(end, what) => {
                    stream_flush_top(&mut machine, i, true);
                    let path = stream_slot(&machine);
                    stream_error(&mut machine, end, what, true, path);
                    stream_reset(&mut machine);
                    i = end;
                }
                SeqString::Ok(end) => {
                    let Some(value) = stream_leaf(&data[i..end]) else {
                        stream_flush_top(&mut machine, i, true);
                        let path = stream_slot(&machine);
                        stream_error(&mut machine, end, "Invalid numeric literal", true, path);
                        stream_reset(&mut machine);
                        i = end;
                        continue;
                    };
                    match stream_expect(&machine) {
                        StreamExpect::Sep | StreamExpect::Colon => {
                            let path = stream_slot(&machine);
                            stream_error(&mut machine, end, "Expected separator between values", true, path);
                            stream_reset(&mut machine);
                        }
                        StreamExpect::Key => {
                            if let Some(frame) = machine.frames.last_mut() {
                                frame.pending_key = Some(value);
                                frame.pending_key_string = true;
                                frame.state = StreamState::Colon;
                            }
                        }
                        StreamExpect::Top => {
                            stream_flush_top(&mut machine, i, true);
                            stream_emit(&mut machine, Vec::new(), value, end);
                        }
                        StreamExpect::Value => {
                            let path = stream_slot(&machine);
                            machine.pending = Some(StreamPending { value, path, string: true });
                            if let Some(frame) = machine.frames.last_mut() {
                                frame.state = StreamState::Sep;
                            }
                        }
                    }
                    i = end;
                }
            }
            continue;
        }
        let mut end = i;
        while end < data.len() {
            let next = data[end];
            if next == b' ' || next == b'\t' || next == b'\r' || next == b'\n' || next == 0x1e || b"[]{},:\"".contains(&next) {
                break;
            }
            end += 1;
        }
        let token = &data[i..end];
        let mut kind = seq_scalar(token);
        if token == b"n" && machine.last_scalar_null {
            kind = SeqScalar::BadLiteral;
        }
        machine.last_scalar_null = token == b"null";
        let term = data.get(end).copied();
        if term.is_none() {
            before_eof = Some(machine.events.len());
        }
        if kind == SeqScalar::BadLiteral || kind == SeqScalar::BadNumeric {
            stream_flush_top(&mut machine, i, true);
            let what = if kind == SeqScalar::BadLiteral { "Invalid literal" } else { "Invalid numeric literal" };
            let path = stream_slot(&machine);
            match term {
                None => {
                    machine.eof_error = true;
                    stream_error(&mut machine, data.len(), &format!("{what} at EOF"), false, path);
                    i = data.len();
                }
                Some(0x1e) => {
                    stream_error(&mut machine, end + 1, what, false, path);
                    i = end + 1;
                }
                Some(_) => {
                    stream_error(&mut machine, end + 1, what, true, path);
                    i = end + 1;
                }
            }
            stream_reset(&mut machine);
            continue;
        }
        if matches!(stream_expect(&machine), StreamExpect::Sep | StreamExpect::Colon) {
            let path = stream_slot(&machine);
            match term {
                None => {
                    machine.eof_error = true;
                    stream_error(&mut machine, data.len(), "Expected separator between values at EOF", false, path);
                    i = data.len();
                }
                Some(0x1e) => {
                    stream_error(&mut machine, end + 1, "Truncated value", false, path);
                    i = end + 1;
                }
                Some(_) => {
                    stream_error(&mut machine, end + 1, "Expected separator between values", true, path);
                    i = end + 1;
                }
            }
            stream_reset(&mut machine);
            continue;
        }
        let Some(value) = stream_leaf(token) else {
            stream_flush_top(&mut machine, i, true);
            let path = stream_slot(&machine);
            stream_error(&mut machine, end + 1, "Invalid numeric literal", true, path);
            stream_reset(&mut machine);
            i = end + 1;
            continue;
        };
        match stream_expect(&machine) {
            StreamExpect::Key => {
                if let Some(frame) = machine.frames.last_mut() {
                    frame.pending_key = Some(value);
                    frame.pending_key_string = false;
                    frame.state = StreamState::Colon;
                }
            }
            StreamExpect::Top => {
                stream_flush_top(&mut machine, i, true);
                if matches!(term, Some(32 | 9 | 13 | 10)) {
                    stream_emit(&mut machine, Vec::new(), value, end + 1);
                } else {
                    machine.pending = Some(StreamPending { value, path: Vec::new(), string: false });
                }
            }
            _ => {
                let path = stream_slot(&machine);
                machine.pending = Some(StreamPending { value, path, string: false });
                if let Some(frame) = machine.frames.last_mut() {
                    frame.state = StreamState::Sep;
                }
            }
        }
        i = end;
    }
    let before_eof = before_eof.unwrap_or(machine.events.len());
    if machine.frames.is_empty() {
        stream_flush_top(&mut machine, data.len(), false);
    } else {
        machine.eof_error = true;
        let path = stream_slot(&machine);
        stream_error(&mut machine, data.len(), "Unfinished JSON term at EOF", false, path);
        stream_reset(&mut machine);
    }
    stream_reads::Parsed {
        values: machine.events,
        eof_error: machine.eof_error,
        before_eof,
        lookahead: machine.lookahead.unwrap_or_default(),
        pauses: machine.pauses,
    }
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
            "--seq" => o.seq = true,
            "--color-output" => o.color_output = true,
            "--monochrome-output" => o.monochrome_output = true,
            "--stream-errors" => o.stream_errors = true,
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
                        'C' => o.color_output = true,
                        'M' => o.monochrome_output = true,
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

/// @param err: diagnostic writer. @param failures: failures by preceding value count. @param at: next failure.
/// @param upto: print failures preceding at most this many values. @param status: first failure status.
fn print_failures(err: &mut dyn Write, failures: &Failures, at: &mut usize, upto: usize, status: &mut u8) {
    while *at < failures.len() && failures[*at].0 <= upto {
        let (_, message, code) = &failures[*at];
        if *status == 0 {
            *status = *code;
        }
        if !message.is_empty() {
            let _ = writeln!(err, "jq: {message}");
        }
        *at += 1;
    }
}

/// @param io: streams. @param message: error text.
fn usage(io: &mut Io, message: &str) -> u8 {
    let _ = writeln!(io.err, "jq: {message}");
    let _ = writeln!(io.err, "Use jq --help for help with command-line options,");
    let _ = writeln!(io.err, "or see the jq manpage, or online docs  at https://jqlang.org");
    2
}

/// @param data: concatenated stream bytes. @param segments: segment starts and names.
/// @param end: event end index. @param fallback: name when no segment was read. @returns shown location.
fn stream_location(data: &[u8], segments: &[(usize, String)], end: usize, fallback: &str) -> String {
    let mut chosen = None;
    for (at, segment) in segments.iter().enumerate() {
        if segment.0 < end || (end == 0 && at == 0) {
            chosen = Some(at);
        }
    }
    let Some(at) = chosen else { return format!("{fallback}:0") };
    let (from, shown) = &segments[at];
    let upto = match segments.get(at + 1) {
        Some(next) => next.0,
        None => data.len(),
    };
    let mut line = 0;
    for byte in &data[*from..end.min(upto)] {
        if *byte == 10 {
            line += 1;
        }
    }
    let future = end > *from && end <= upto && data.get(end - 1) != Some(&10) && data[end.min(upto)..upto].contains(&10);
    format!("{shown}:{}", line + usize::from(future))
}

/// An input filename and its current line.
type InputEnd = (Option<String>, usize);
/// Located values, failures by logical read, first EOF location and optional stream-read continuation state.
type LocatedInputs = (Vec<(Val, String)>, Failures, InputEnd, Option<stream_reads::Tail>);

/// @param io: streams and files. @param o: parsed options. @returns located inputs.
fn inputs(io: &mut Io, o: &Options) -> LocatedInputs {
    let mut failures: Failures = Vec::new();
    let mut values: Vec<(Val, String)> = Vec::new();
    if o.null_input && !stream_mode(o) {
        return (vec![(Val::Null, "<unknown>".to_owned())], failures, (None, 0), None);
    }
    let mut end = (None, 0);
    let names: Vec<String> = if o.files.is_empty() { vec!["-".to_owned()] } else { o.files.clone() };
    let mut lines_before = 0usize;
    let mut raw_slurp = String::new();
    let seq_json = o.seq && !o.raw_input && !o.yaml;
    let mut stream: Vec<u8> = Vec::new();
    let mut marks: Vec<(usize, String, u8)> = Vec::new();
    let track_reads = stream_mode(o) && !o.null_input;
    let mut file_reads = Vec::new();
    let mut segments: Vec<(usize, String)> = Vec::new();
    let mut raw_last = "<unknown>".to_owned();
    for (name_at, name) in names.iter().enumerate() {
        let data = match io.read_all(name) {
            Ok(data) => data,
            Err(e) => {
                let text = os_error_text(&e);
                let message = if name == "-" && o.files.is_empty() {
                    format!("<stdin>: {text}")
                } else if text == "Is a directory" && seq_json && name_at + 1 == names.len() {
                    String::new()
                } else if text == "Is a directory" {
                    "error: Is a directory".to_owned()
                } else {
                    format!("error: Could not open file {name}: {text}")
                };
                if seq_json {
                    if track_reads {
                        file_reads.push(stream_reads::FileRead { end: stream.len(), error: Some((marks.len(), text == "Is a directory")) });
                    }
                    marks.push((stream.len(), message, 2));
                } else {
                    failures.push((values.len(), message, 2));
                }
                end = (Some(if name == "-" { "<stdin>".to_owned() } else { name.clone() }), 0);
                continue;
            }
        };
        if seq_json {
            let shown = if name == "-" { "<stdin>".to_owned() } else { name.clone() };
            end = (Some(shown.clone()), 0);
            segments.push((stream.len(), shown));
            stream.extend_from_slice(&data);
            if track_reads {
                file_reads.push(stream_reads::FileRead { end: stream.len(), error: None });
            }
            continue;
        }
        if o.raw_input {
            let text = String::from_utf8_lossy(&data).into_owned();
            let shown = if name == "-" { "<stdin>" } else { name.as_str() };
            if o.slurp {
                raw_last = format!("{shown}:{}", text.lines().count());
                raw_slurp.push_str(&text);
            } else {
                for (at, line) in text.lines().enumerate() {
                    values.push((Val::from(line.to_owned()), format!("{shown}:{}", at + 1)));
                }
            }
            continue;
        }
        if o.yaml {
            let text = String::from_utf8_lossy(&data);
            match crate::yaml::read(&text) {
                Ok(read) => {
                    for value in read {
                        values.push((value, "<unknown>".to_owned()));
                    }
                }
                Err(e) => {
                    failures.push((values.len(), format!("{e} (while parsing {name})"), 2));
                    break;
                }
            }
            continue;
        }
        let mut parse_failed = false;
        for v in parse_json_many(&data) {
            match v {
                Ok(v) => values.push((v, "<unknown>".to_owned())),
                Err(e) => {
                    failures.push((values.len(), parse_message(&e, &data, lines_before), 5));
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
    if seq_json {
        let streaming = stream_mode(o);
        let (read, errors, eof_error) = if streaming {
            let model = track_reads && !marks.is_empty();
            let parsed = seq_stream_parse(&stream, model);
            if model {
                return stream_reads::locate(&stream, &names, &file_reads, &marks, parsed, o.slurp);
            }
            (parsed.values, Vec::new(), parsed.eof_error)
        } else {
            let (read, errors) = seq_parse(&stream);
            (read, errors, false)
        };
        let mut lines = Vec::new();
        for (index, byte) in stream.iter().enumerate() {
            if *byte == 10 {
                lines.push(index);
            }
        }
        let fallback = end.0.clone().unwrap_or_else(|| "<stdin>".to_owned());
        let mut ends = Vec::new();
        let mut segment_at = 0;
        let mut from = 0;
        let mut shown = "<stdin>";
        for (at, value) in read {
            ends.push(at);
            if streaming {
                values.push((value, stream_location(&stream, &segments, at, &fallback)));
                continue;
            }
            while segment_at < segments.len() && segments[segment_at].0 < at {
                from = segments[segment_at].0;
                shown = segments[segment_at].1.as_str();
                segment_at += 1;
            }
            let line = sorted_before(&lines, at) - sorted_before(&lines, from) + 1;
            values.push((value, format!("{shown}:{line}")));
        }
        if streaming {
            end = if eof_error {
                if segments.is_empty() && !o.files.is_empty() { (Some(fallback), 0) } else { (None, 0) }
            } else if let Some((from, shown)) = segments.last() {
                let mut line = 0;
                for byte in &stream[*from..] {
                    if *byte == 10 {
                        line += 1;
                    }
                }
                (Some(shown.clone()), line)
            } else {
                (Some(fallback), 0)
            };
        } else if let Some((_, shown)) = values.last()
            && end.0.as_deref() == split_location(shown).0.as_deref()
        {
            end = split_location(shown);
        }
        let mut m = 0;
        let mut e = 0;
        while m < marks.len() || e < errors.len() {
            let (pos, message, code) = if e == errors.len() || (m < marks.len() && marks[m].0 <= errors[e].0) {
                let mark = &marks[m];
                m += 1;
                (mark.0, mark.1.clone(), mark.2)
            } else {
                let error = &errors[e];
                e += 1;
                (error.0, error.1.clone(), 0)
            };
            let before = sorted_before(&ends, pos + 1);
            failures.push((before, message, code));
        }
    }
    if o.raw_input && o.slurp {
        values.push((Val::from(raw_slurp), raw_last));
    }
    if o.slurp {
        for failure in &mut failures {
            failure.0 = 0;
        }
    }
    if o.slurp && !o.raw_input {
        let mut parse_code = false;
        for failure in &failures {
            if failure.2 == 5 {
                parse_code = true;
            }
        }
        if parse_code {
            return (Vec::new(), failures, end, None);
        }
        let mut shown = "<unknown>".to_owned();
        let mut items = Vec::new();
        for (value, at) in values {
            shown = at;
            items.push(value);
        }
        let slurped: Val = items.into_iter().collect();
        return (vec![(slurped, shown)], failures, end, None);
    }
    (values, failures, end, None)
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
        while end < data.len() && !b" \t\r\n]},:".contains(&data[end]) {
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
      --seq                 parse input/output as application/json-seq\n\
      --stream-errors       with --seq, read stream values and errors as inputs\n\
  -C, --color-output        colorize JSON output\n\
  -M, --monochrome-output   disable colored output\n\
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

/// @param io: streams. @param args: arguments.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    run_as(io, args, false)
}

/// @param io: streams. @param args: arguments.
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
    let (styles, bad_colors) = color_styles(io.env("JQ_COLORS").as_deref());
    if bad_colors {
        let _ = writeln!(io.err, "Failed to set $JQ_COLORS");
    }
    let no_color = match io.env("NO_COLOR") {
        Some(value) => !value.is_empty(),
        None => false,
    };
    let color = !o.monochrome_output && (o.color_output || (io.out_is_tty && !no_color));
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
    let mut own_funs = vec![
        jaq_core::native::run::<data::JustLut<Val>>(("__lajush_halt_error", jaq_core::native::v(1), halt_error)),
        jaq_core::native::run::<data::JustLut<Val>>(("__lajush_debug", jaq_core::native::v(0), debug_value)),
        jaq_core::native::run::<data::JustLut<Val>>(("__lajush_stderr", jaq_core::native::v(0), stderr_value)),
    ];
    if stream_mode(&o) {
        own_funs.push(jaq_core::native::run::<data::JustLut<Val>>(("input", jaq_core::native::v(0), input_value)));
        own_funs.push(jaq_core::native::run::<data::JustLut<Val>>(("inputs", jaq_core::native::v(0), inputs_value)));
        own_funs.push(jaq_core::native::run::<data::JustLut<Val>>(("input_filename", jaq_core::native::v(0), input_filename_value)));
        own_funs.push(jaq_core::native::run::<data::JustLut<Val>>(("input_line_number", jaq_core::native::v(0), input_line_number_value)));
    }
    let funs = jaq_core::funs().chain(jaq_std::funs()).chain(jaq_json::funs()).chain(own_funs);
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
    let (values, mut input_failures, end, tail) = inputs(io, &o);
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
    set_halt_value(None);
    let sink = SideSink { err: None, sort_keys: o.sort_keys, ascii_output: o.ascii_output, color, styles: styles.clone() };
    let _side_guard = SideGuard(set_side_sink(Some(sink)));
    let mut last: Option<bool> = None;
    // `yq -y`: a `---` line between documents.
    let mut documents = 0;
    let mut failure_at = 0;
    let mut failure_status = 0;
    let mut runtime = false;
    let stream = stream_mode(&o);
    let total = values.len();
    let mut waiting = std::collections::VecDeque::new();
    for (index, (value, shown)) in values.into_iter().enumerate() {
        let (filename, line) = split_location(&shown);
        waiting.push_back(QueuedInput { index, value, filename, line });
    }
    let track_file_reads = tail.is_some();
    // @param tail: terminal location and pending pauses in the stream.
    let make_file_errors = |tail| Box::new(StreamFileErrors { items: std::mem::take(&mut input_failures), next: 0, status: 0, tail });
    let queue = InputQueue {
        file_errors: tail.map(make_file_errors),
        waiting,
        total,
        filename: None,
        line: 0,
        end_filename: end.0,
        end_line: end.1,
        end_seen: false,
        slurp: stream && o.slurp,
    };
    let _queue_guard = InputQueueGuard(set_input_queue(Some(queue)));
    let mut null_pending = o.null_input && stream;
    loop {
        let current = if null_pending {
            null_pending = false;
            Some((0, Val::Null, "<unknown>".to_owned()))
        } else if o.null_input && stream {
            None
        } else if track_file_reads {
            if queued_file_status() != 0 {
                break;
            }
            lend_err(io);
            let value = pop_queued_current();
            reclaim_err(io);
            value
        } else {
            pop_queued_current()
        };
        let Some((at, input, shown)) = current else { break };
        print_failures(io.err.as_mut(), &input_failures, &mut failure_at, at, &mut failure_status);
        let mut failed = false;
        let ctx = Ctx::<data::JustLut<Val>>::new(&filter.lut, Vars::new(vars.clone()));
        lend_err(io);
        let mut outputs = filter.id.run((ctx, input));
        reclaim_err(io);
        loop {
            lend_err(io);
            let out = outputs.next();
            reclaim_err(io);
            let Some(out) = out else { break };
            let v = match out {
                Ok(v) => v,
                Err(exn) => match exn.get_err() {
                    Ok(e) => {
                        let shown = if stream { queued_shown() } else { shown.clone() };
                        let _ = io.out.flush();
                        match e.into_val() {
                            Val::TStr(text) | Val::BStr(text) => {
                                let _ = write!(io.err, "jq: error (at {shown}): ");
                                let _ = io.err.write_all(&text);
                                let _ = writeln!(io.err);
                            }
                            other => {
                                let _ = writeln!(io.err, "jq: error (at {shown}) (not a string): {}", compact_json(&other));
                            }
                        }
                        failed = true;
                        break;
                    }
                    Err(exn) => {
                        let _ = io.out.flush();
                        if let Some(value) = take_halt_value() {
                            match value {
                                Val::Null => {}
                                Val::TStr(text) => {
                                    let _ = io.err.write_all(&text);
                                }
                                Val::BStr(text) => {
                                    let _ = io.err.write_all(&text);
                                }
                                other => {
                                    let _ = writeln!(io.err, "{}", compact_json(&print_ready(other)));
                                }
                            }
                        }
                        if track_file_reads {
                            let status = queued_file_status();
                            if status != 0 {
                                return status;
                            }
                        }
                        return exn.get_halt().map_or(5, |code| u8::try_from(code).unwrap_or(5));
                    }
                },
            };
            last = Some(!matches!(v, Val::Null | Val::Bool(false)));
            let raw_string = matches!(v, Val::TStr(_));
            let v = if color { v } else { print_ready(v) };
            let ending: &[u8] = if o.raw_output0 {
                b"\0"
            } else if o.join {
                b""
            } else {
                b"\n"
            };
            let prefix: &[u8] = if o.seq && !o.yaml_output && !(o.raw_output && raw_string) { b"\x1e" } else { b"" };
            let mut written = io.out.write_all(prefix);
            if written.is_ok() {
                written = match (&v, o.raw_output && !o.ascii_output) {
                    (Val::TStr(s), true) => io.out.write_all(s).and_then(|()| io.out.write_all(ending)),
                    _ if o.yaml_output => {
                        documents += 1;
                        let start = if documents > 1 { "---\n" } else { "" };
                        io.out.write_all(format!("{start}{}", crate::yaml::write(&v)).as_bytes())
                    }
                    _ => {
                        let mut json = Vec::new();
                        let written = jaq_json::write::write(&mut json, &pp, 0, &v);
                        match written {
                            Ok(()) => {
                                if o.ascii_output {
                                    json = ascii_escaped(&json);
                                }
                                if color && !(o.raw_output && raw_string) {
                                    json = colorize(&json, &styles);
                                }
                                io.out.write_all(&json).and_then(|()| io.out.write_all(ending))
                            }
                            Err(e) => Err(e),
                        }
                    }
                };
            }
            let written = written.and_then(|()| if o.unbuffered { io.out.flush() } else { Ok(()) });
            if let Err(e) = written {
                return if broken_pipe(&e) { crate::builtin_io::BROKEN_PIPE_STATUS } else { 2 };
            }
        }
        runtime = failed;
        let next = queued_next_index();
        if next > 0 {
            print_failures(io.err.as_mut(), &input_failures, &mut failure_at, next - 1, &mut failure_status);
        }
    }
    print_failures(io.err.as_mut(), &input_failures, &mut failure_at, usize::MAX, &mut failure_status);
    if track_file_reads {
        let status = queued_file_status();
        if status != 0 {
            return status;
        }
    }
    if failure_status != 0 {
        return failure_status;
    }
    if runtime {
        return 5;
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

    /// @param data: json-seq input. @returns compact values and error messages.
    fn seq(data: &[u8]) -> (Vec<String>, Vec<String>) {
        let (values, errors) = super::seq_parse(data);
        let mut shown = Vec::new();
        for (_, value) in &values {
            shown.push(super::compact_json(value));
        }
        let mut messages = Vec::new();
        for (_, message) in errors {
            messages.push(message);
        }
        (shown, messages)
    }

    #[test]
    fn seq_parse_recovers_as_jq() {
        assert!(parse(&["--seq", "."]).unwrap().seq);
        let (values, errors) = seq(b"\x1e1\n\x1e{\"a\":2}\n\x1e\"hi\"\n");
        assert_eq!(values, ["1", "{\"a\":2}", "\"hi\""]);
        assert!(errors.is_empty(), "{errors:?}");
        let (values, errors) = seq(b"1\n");
        assert!(values.is_empty());
        assert_eq!(errors, ["ignoring parse error: Unfinished abandoned text at EOF at line 2, column 0"]);
        let (values, errors) = seq(b"\x1e1 2 bad 3\n\x1e} 4\n\x1e[1,,2]\n\x1e5\n");
        assert_eq!(values, ["1", "2", "3", "4", "5"]);
        assert_eq!(errors.len(), 4, "{errors:?}");
        assert!(errors[0].contains("Invalid numeric literal at line 1, column 9"), "{errors:?}");
        assert!(errors[1].contains("Unmatched '}' at line 2, column 2"), "{errors:?}");
        let (values, errors) = seq(b"\x1e[1,\n\x1e2\n\x1e\"abc\n\x1e3\n\x1e1\x1e4\n");
        assert_eq!(values, ["2", "3", "4"]);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("Truncated value at line 4, column 1"), "{errors:?}");
        assert!(errors[1].contains("Potentially truncated top-level numeric value at line 5, column 3"), "{errors:?}");
        let (values, errors) = seq(b"\x1etrue");
        assert_eq!(values, ["true"]);
        assert!(errors.is_empty(), "{errors:?}");
        let (values, errors) = seq(b"\x1e{\"a\":");
        assert!(values.is_empty());
        assert_eq!(errors, ["ignoring parse error: Unfinished JSON term at EOF at line 1, column 6"]);
    }

    #[test]
    fn halt_error_status_follows_jq() {
        assert_eq!(super::halt_status(5.0), 5);
        assert_eq!(super::halt_status(2.9), 2);
        assert_eq!(super::halt_status(300.0), 44);
        assert_eq!(super::halt_status(-1.0), 0);
        assert_eq!(super::halt_status(f64::NAN), 0);
        assert_eq!(super::halt_status(f64::INFINITY), 0);
        assert_eq!(super::halt_status(2_147_483_648.0), 0);
    }

    #[test]
    fn seq_nul_after_number_and_many_errors() {
        let (values, errors) = seq(b"\x1e1\x002\n\x1e[1\x00,2]\n\x1e1\x00 2\n");
        assert_eq!(values, ["1", "[1,2]", "1", "2"]);
        assert!(errors.is_empty(), "{errors:?}");
        let (values, errors) = seq(b"\x1etrue\x00false\n");
        assert!(values.is_empty());
        assert_eq!(errors, ["ignoring parse error: Invalid literal at line 2, column 0 (need RS to resync)"]);
        let mut data = Vec::new();
        for _ in 0..50_000 {
            data.extend_from_slice(b"\x1ebad\n");
        }
        data.extend_from_slice(b"\x1e6\n");
        let (values, errors) = seq(&data);
        assert_eq!(values, ["6"]);
        assert_eq!(errors.len(), 50_000);
        assert_eq!(errors[49_999], "ignoring parse error: Invalid numeric literal at line 50001, column 0 (need RS to resync)");
    }

    #[test]
    fn seq_utf8_and_lone_low_surrogate_follow_jq() {
        let (values, errors) = seq(b"\x1e\"\\udc00\"\n\x1e{\"k\\udfff\":1}\n\x1e\"\\ud83d\\ude00\"\n");
        assert_eq!(values, ["\"\u{fffd}\"", "{\"k\u{fffd}\":1}", "\"\u{1f600}\""]);
        assert!(errors.is_empty(), "{errors:?}");
        let (values, errors) = seq(
            b"\x1e\"a\xffb\"\n\x1e\"\xc3(\"\n\x1e\"\xed\xa0\x80\"\n\x1e\"\xc0\xaf\"\n\x1e\"\xe2\x82\"\n\x1e\"\xf0\x9f(\"\n\x1e\"\xc3\xa9\"\n",
        );
        assert_eq!(
            values,
            ["\"a\u{fffd}b\"", "\"\u{fffd}(\"", "\"\u{fffd}\"", "\"\u{fffd}\u{fffd}\"", "\"\u{fffd}\"", "\"\u{fffd}\"", "\"\u{e9}\""]
        );
        assert!(errors.is_empty(), "{errors:?}");
        let (values, errors) = seq(
            b"\x1e\"\xe2\\n\"\n\x1e\"\xf0\x9f\\n\"\n\x1e\"\xf0\\u00e9\"\n\x1e\"\xf0\\na\"\n\x1e\"\xf0\\nab\"\n\x1e\"\xe2\\u00e9\"\n\x1e\"\xc2\\n\"\n\x1e\"\xf0\\udc00\"\n",
        );
        assert_eq!(
            values,
            [
                "\"\u{fffd}\"",
                "\"\u{fffd}\"",
                "\"\u{fffd}\"",
                "\"\u{fffd}\"",
                "\"\u{fffd}\\nab\"",
                "\"\u{fffd}\u{e9}\"",
                "\"\u{fffd}\\n\"",
                "\"\u{fffd}\u{fffd}\""
            ]
        );
        assert!(errors.is_empty(), "{errors:?}");
        let (values, errors) = seq(b"\x1e\"\xf0\\u0041\"\n\x1e\"\xf0\\u0800\"\n\x1e\"\xf0\\ud83d\\ude00\"\n\x1e\"\xe2\\\\\"\n");
        assert_eq!(values, ["\"\u{fffd}\"", "\"\u{fffd}\u{800}\"", "\"\u{fffd}\u{1f600}\"", "\"\u{fffd}\""]);
        assert!(errors.is_empty(), "{errors:?}");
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
    fn color_options_and_styles_parse() {
        assert!(parse(&["-C", "."]).unwrap().color_output);
        assert!(parse(&["--monochrome-output", "."]).unwrap().monochrome_output);
        let o = parse(&["-MC", "."]).unwrap();
        assert!(o.color_output && o.monochrome_output);
        let (styles, bad) = super::color_styles(Some("1:2:3:4:5:6:7:8:bad"));
        assert!(!bad && styles[0] == "1" && styles[7] == "8");
        let (styles, bad) = super::color_styles(Some("::"));
        assert!(!bad && styles[0].is_empty() && styles[1].is_empty() && styles[2] == "0;39");
        assert!(!super::color_styles(Some("38;2;255;255;255")).1);
        assert!(!super::color_styles(Some(&"9".repeat(10000))).1);
        assert!(super::color_styles(Some("bad")).1);
        assert!(!super::color_styles(Some("")).1);
    }

    #[test]
    fn colorize_matches_jq_placement() {
        let (styles, _) = super::color_styles(None);
        assert_eq!(super::colorize(b"null", &styles), b"\x1b[0;90mnull\x1b[0m");
        assert_eq!(super::colorize(b"NaN", &styles), b"\x1b[0;39m\x1b[0;90mnull\x1b[0m\x1b[0m");
        assert_eq!(
            super::colorize(b"{\"a\":[1]}", &styles),
            b"\x1b[1;39m{\x1b[0m\x1b[1;34m\"a\"\x1b[0m\x1b[1;39m:\x1b[0m\x1b[1;39m[\x1b[0m\x1b[0;39m1\x1b[0m\x1b[1;39m]\x1b[0m\x1b[1;39m}\x1b[0m"
        );
        assert_eq!(
            super::colorize(b"[\n  1,\n  2\n]", &styles),
            b"\x1b[1;39m[\x1b[0m\n  \x1b[0;39m1\x1b[0m\x1b[1;39m,\x1b[0m\n  \x1b[0;39m2\x1b[0m\n\x1b[1;39m]\x1b[0m"
        );
    }

    #[test]
    fn side_effects_write_at_once() {
        #[derive(Clone, Default)]
        struct Shared(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Shared {
            /// @param bytes: bytes to append. @returns how many were written.
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let shared = Shared::default();
        let (styles, _) = super::color_styles(None);
        let sink = super::SideSink { err: Some(Box::new(shared.clone())), sort_keys: true, ascii_output: false, color: true, styles };
        let guard = super::SideGuard(super::set_side_sink(Some(sink)));
        super::write_side(true, &jaq_json::Val::from(1.0));
        let written = shared.0.lock().unwrap().clone();
        assert!(written.starts_with(b"\x1b[1;39m["), "{written:?}");
        assert!(written.ends_with(b"\n"), "{written:?}");
        super::write_side(false, &jaq_json::Val::from("x".to_owned()));
        assert!(shared.0.lock().unwrap().ends_with(b"x"));
        for n in 0..10_000 {
            super::write_side(true, &jaq_json::Val::from(n as f64));
        }
        let written = shared.0.lock().unwrap().clone();
        let mut lines = 0;
        for byte in &written {
            if *byte == b'\n' {
                lines += 1;
            }
        }
        assert_eq!(lines, 10_001);
        drop(guard);
        super::write_side(true, &jaq_json::Val::from(2.0));
        assert_eq!(shared.0.lock().unwrap().len(), written.len());
    }

    #[test]
    fn stream_errors_parse_and_mode_matrix() {
        let o = parse(&["--seq", "--stream-errors", "."]).unwrap();
        assert!(o.seq && o.stream_errors && super::stream_mode(&o));
        let o = parse(&["--stream-errors", "--seq", "--stream-errors", "."]).unwrap();
        assert!(super::stream_mode(&o));
        assert!(!super::stream_mode(&parse(&["--seq", "."]).unwrap()));
        assert!(!super::stream_mode(&parse(&["--stream-errors", "."]).unwrap()));
        assert!(!super::stream_mode(&parse(&["--seq", "--stream-errors", "-R", "."]).unwrap()));
        assert!(parse(&["--stream", "."]).is_err());
        assert!(parse(&["--stream", "--seq", "--stream-errors", "."]).is_err());
        assert!(parse(&["--stream", "--stream-errors", "."]).is_err());
        let yaml = super::Options { seq: true, stream_errors: true, yaml: true, ..super::Options::default() };
        assert!(!super::stream_mode(&yaml));
        assert!(super::HELP.contains("--stream-errors"));
    }

    /// @param data: json-seq input. @returns compact stream events and the EOF-error flag.
    fn stream(data: &[u8]) -> (Vec<String>, bool) {
        let super::stream_reads::Parsed { values: events, eof_error, .. } = super::seq_stream_parse(data, false);
        let mut shown = Vec::new();
        for (_, event) in &events {
            shown.push(super::compact_json(event));
        }
        (shown, eof_error)
    }

    #[test]
    fn stream_parse_emits_leaves_closers_and_errors() {
        let (events, eof_error) = stream(b"\x1e{\"a\":[1,2]}\n\x1e[]\n\x1e{\"a\":{}}\n");
        assert_eq!(events, ["[[\"a\",0],1]", "[[\"a\",1],2]", "[[\"a\",1]]", "[[\"a\"]]", "[[],[]]", "[[\"a\"],{}]", "[[\"a\"]]"]);
        assert!(!eof_error);
        let (events, _) = stream(b"\x1e[[1],[2]]\n\x1e{\"a\":1,\"a\":2}\n");
        assert_eq!(events, ["[[0,0],1]", "[[0,0]]", "[[1,0],2]", "[[1,0]]", "[[1]]", "[[\"a\"],1]", "[[\"a\"],2]", "[[\"a\"]]"]);
        let (events, _) = stream(b"\x1e{\"a\":[1,n]}\n\x1e2\n");
        assert_eq!(
            events,
            [
                "[[\"a\",0],1]",
                "[\"Invalid numeric literal at line 1, column 11 (need RS to resync)\",[\"a\",1]]",
                "[\"Unmatched '}' at the top-level at line 1, column 12 (need RS to resync)\",[]]",
                "[[],2]"
            ]
        );
        let (events, eof_error) = stream(b"");
        assert_eq!(events, ["[\"Unfinished abandoned text at EOF at line 1, column 0\",[]]"]);
        assert!(eof_error);
        let (events, eof_error) = stream(b"\x1e[1,");
        assert_eq!(events, ["[[0],1]", "[\"Unfinished JSON term at EOF at line 1, column 4\",[1]]"]);
        assert!(eof_error);
        let (events, _) = stream(b"\x1e[1,\n\x1e2\n");
        assert_eq!(events, ["[[0],1]", "[\"Truncated value at line 2, column 1\",[1]]", "[[],2]"]);
    }

    #[test]
    fn stream_parse_pending_leaf_and_frame_matrix() {
        let (events, _) = stream(b"\x1e[1}\n\x1e[1 }\n\x1e{\"a\":1:2}\n\x1e{\"a\":\"x\":2}\n");
        assert_eq!(
            events,
            [
                "[\"Unmatched '}' in the middle of an array at line 1, column 4 (need RS to resync)\",[0]]",
                "[\"Unmatched '}' in the middle of an array at line 2, column 5 (need RS to resync)\",[0]]",
                "[\"Object keys must be strings at line 3, column 8 (need RS to resync)\",[\"a\"]]",
                "[\"Unmatched '}' at the top-level at line 3, column 10 (need RS to resync)\",[]]",
                "[[\"x\"],2]",
                "[[\"x\"]]"
            ]
        );
        let (events, _) = stream(b"\x1e{[1]}\n\x1e{\"a\":1,[1]}\n\x1e{\"a\":}\n\x1e[1,}\n\x1e{\"a\":1,]\n");
        assert_eq!(
            events,
            [
                "[\"Expected string key after '{', not '[' at line 1, column 3 (need RS to resync)\",[null]]",
                "[\"Unmatched ']' at the top-level at line 1, column 5 (need RS to resync)\",[]]",
                "[\"Unmatched '}' at the top-level at line 1, column 6 (need RS to resync)\",[]]",
                "[[\"a\"],1]",
                "[\"Expected string key after ',' in object, not '[' at line 2, column 9 (need RS to resync)\",[null]]",
                "[\"Unmatched ']' at the top-level at line 2, column 11 (need RS to resync)\",[]]",
                "[\"Unmatched '}' at the top-level at line 2, column 12 (need RS to resync)\",[]]",
                "[\"Missing value in key:value pair at line 3, column 7 (need RS to resync)\",[\"a\"]]",
                "[[0],1]",
                "[\"Expected another key:value pair at line 4, column 5 (need RS to resync)\",[1]]",
                "[[\"a\"],1]",
                "[\"Expected another array element at line 5, column 9 (need RS to resync)\",[null]]"
            ]
        );
        let (events, _) = stream(b"\x1e[[1] [2]]\n\x1e[1 [2]]\n");
        assert_eq!(
            events,
            [
                "[[0,0],1]",
                "[[0,0]]",
                "[[0,0],2]",
                "[[0,0]]",
                "[[0]]",
                "[\"Expected a separator between values at line 2, column 5 (need RS to resync)\",[0]]",
                "[\"Unmatched ']' at the top-level at line 2, column 7 (need RS to resync)\",[]]",
                "[\"Unmatched ']' at the top-level at line 2, column 8 (need RS to resync)\",[]]"
            ]
        );
    }

    #[test]
    fn stream_parse_deep_and_loose_leaves() {
        let mut data = vec![0x1e];
        data.extend(std::iter::repeat_n(b'[', 1000));
        data.push(b'1');
        data.extend(std::iter::repeat_n(b']', 1000));
        data.push(b'\n');
        let super::stream_reads::Parsed { values: events, eof_error, .. } = super::seq_stream_parse(&data, false);
        assert_eq!(events.len(), 1001);
        assert!(!eof_error);
        let (events, _) = stream(b"\x1e01\n\x1e-.5\n\x1eNaN\n\x1e\"\\udc00\"\n\x1e{\"\xff\":1}\n");
        assert_eq!(events, ["[[],1]", "[[],-0.5]", "[[],NaN]", "[[],\"\u{fffd}\"]", "[[\"\u{fffd}\"],1]", "[[\"\u{fffd}\"]]"]);
    }

    #[test]
    fn input_queue_takes_located_values_in_order() {
        let mut waiting = std::collections::VecDeque::new();
        for (index, shown) in ["<stdin>:1", "a.json:2", "<unknown>"].into_iter().enumerate() {
            let (filename, line) = super::split_location(shown);
            let value = jaq_json::Val::from(index);
            waiting.push_back(super::QueuedInput { index, value, filename, line });
        }
        let queue = super::InputQueue {
            file_errors: None,
            waiting,
            total: 3,
            filename: None,
            line: 0,
            end_filename: Some("b.json".to_owned()),
            end_line: 0,
            end_seen: false,
            slurp: false,
        };
        let guard = super::InputQueueGuard(super::set_input_queue(Some(queue)));
        assert_eq!(super::queued_location(), (None, 0));
        assert_eq!(super::queued_shown(), "<unknown>");
        assert_eq!(super::queued_next_index(), 0);
        assert_eq!(super::take_queued_input(), Some(jaq_json::Val::from(0usize)));
        assert_eq!(super::queued_location(), (Some("<stdin>".to_owned()), 1));
        assert_eq!(super::queued_next_index(), 1);
        let rest: Vec<_> = std::iter::from_fn(super::take_queued_input).collect();
        assert_eq!(rest, [jaq_json::Val::from(1usize), jaq_json::Val::from(2usize)]);
        assert_eq!(super::queued_location(), (Some("b.json".to_owned()), 0));
        assert_eq!(super::queued_shown(), "b.json:0");
        assert_eq!(super::queued_next_index(), 3);
        assert_eq!(super::take_queued_input(), None);
        assert_eq!(super::queued_location(), (None, 0));
        drop(guard);
        assert_eq!(super::take_queued_input(), None);
        assert_eq!(super::split_location("b.json:12"), (Some("b.json".to_owned()), 12));
        assert_eq!(super::split_location("<unknown>"), (None, 0));
        assert_eq!(super::split_location("<unknown>:1"), (Some("<unknown>".to_owned()), 1));
        assert_eq!(super::split_location("a:b.json:3"), (Some("a:b.json".to_owned()), 3));
        assert_eq!(super::split_location("x:9.json:1"), (Some("x:9.json".to_owned()), 1));
        assert_eq!(super::split_location("a:b"), (Some("a:b".to_owned()), 0));
        let mut waiting = std::collections::VecDeque::new();
        let (filename, line) = super::split_location("<stdin>:2");
        waiting.push_back(super::QueuedInput { index: 0, value: jaq_json::Val::from(1usize), filename, line });
        let queue = super::InputQueue {
            file_errors: None,
            waiting,
            total: 1,
            filename: None,
            line: 0,
            end_filename: Some("<stdin>".to_owned()),
            end_line: 2,
            end_seen: false,
            slurp: true,
        };
        let guard = super::InputQueueGuard(super::set_input_queue(Some(queue)));
        assert_eq!(super::take_queued_input(), Some(jaq_json::Val::from(1usize)));
        assert_eq!(super::queued_location(), (Some("<stdin>".to_owned()), 2));
        assert_eq!(super::take_queued_input(), None);
        assert_eq!(super::queued_location(), (None, 0));
        assert_eq!(super::queued_shown(), "<unknown>");
        drop(guard);
        assert_eq!(super::compact_json(&super::line_value(0)), "0");
        assert_eq!(super::compact_json(&super::line_value(1)), "1");
    }

    #[test]
    fn input_queue_guard_restores_same_process() {
        // @param shown: location of the single queued value. @returns that queue.
        fn one(shown: &str) -> super::InputQueue {
            let (filename, line) = super::split_location(shown);
            let mut waiting = std::collections::VecDeque::new();
            waiting.push_back(super::QueuedInput { index: 0, value: jaq_json::Val::from(7usize), filename, line });
            super::InputQueue {
                file_errors: None,
                waiting,
                total: 1,
                filename: None,
                line: 0,
                end_filename: None,
                end_line: 0,
                end_seen: false,
                slurp: false,
            }
        }
        let guard = super::InputQueueGuard(super::set_input_queue(Some(one("a.json:2"))));
        assert_eq!(super::take_queued_input(), Some(jaq_json::Val::from(7usize)));
        assert_eq!(super::queued_location(), (Some("a.json".to_owned()), 2));
        drop(guard);
        assert_eq!(super::queued_location(), (None, 0));
        assert_eq!(super::take_queued_input(), None);
        let guard = super::InputQueueGuard(super::set_input_queue(Some(one("b.json:3"))));
        assert_eq!(super::queued_location(), (None, 0));
        let inner = super::InputQueueGuard(super::set_input_queue(Some(one("c.json:4"))));
        assert_eq!(super::take_queued_input(), Some(jaq_json::Val::from(7usize)));
        assert_eq!(super::queued_location(), (Some("c.json".to_owned()), 4));
        drop(inner);
        assert_eq!(super::queued_location(), (None, 0));
        assert_eq!(super::queued_next_index(), 0);
        let caught = std::panic::catch_unwind(|| {
            let _inner = super::InputQueueGuard(super::set_input_queue(Some(one("d.json:5"))));
            assert_eq!(super::take_queued_input(), Some(jaq_json::Val::from(7usize)));
            panic!("guard unwind probe");
        });
        assert!(caught.is_err());
        assert_eq!(super::queued_location(), (None, 0));
        assert_eq!(super::take_queued_input(), Some(jaq_json::Val::from(7usize)));
        assert_eq!(super::queued_location(), (Some("b.json".to_owned()), 3));
        drop(guard);
        assert_eq!(super::queued_location(), (None, 0));
        assert_eq!(super::take_queued_input(), None);
    }

    #[test]
    fn own_formats_parse() {
        let defs = jaq_core::load::parse(super::OWN_DEFS, |p| p.defs()).expect("OWN_DEFS parse");
        assert_eq!(defs.len(), 6);
    }
}
