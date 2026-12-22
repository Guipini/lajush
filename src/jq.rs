//! `jq`: filters JSON as jq does, with an engine of its own (see
//! `docs/commands.md` for the options and exit statuses).

mod eval;
mod functions;
mod input;
mod lex;
mod modules;
mod parse;
mod read;
mod regex;
mod shape;
mod single;
mod stack;
mod stream_parse;
mod time;
mod value;
mod window;
mod write;
mod yaml;

use std::cell::RefCell;
use std::io::Write;

use eval::{Machine, Stop};
use value::{Map, Str, Val};

use crate::builtin_io::os_error_text;
use crate::tool::{Io, broken_pipe, tool};

tool!(Jq, "jq", "filter JSON", run);
tool!(Yq, "yq", "filter YAML with jq's language", run_yq);

/// The record separator of a JSON text sequence.
const RS: u8 = 0x1e;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Action {
    Version,
    Help,
    Build,
}

/// A usage error, or a `--rawfile` / `--slurpfile` file error.
#[derive(Debug)]
enum ParseError {
    Usage(String),
    BadJson(String),
    /// `-L` without a folder; jq does not say its own name before that.
    NoFolder,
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
    /// `--stream`: the inputs are the paths and leaves of the values, as they are read.
    stream: bool,
    /// `--stream-errors`: like `--stream`, and an error in the input is an input too.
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
    /// `-L`: where modules are looked for.
    folders: Option<Vec<String>>,
    /// `--arg` / `--argjson` / `--rawfile` / `--slurpfile` values by name.
    vars: Vec<(String, Val)>,
    /// `--args` / `--jsonargs` values, for `$ARGS.positional`.
    positional: Vec<Val>,
    filter: Option<String>,
    files: Vec<String>,
}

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

/// @param data: bytes. @param end: token end. @returns whether a number may end there, as jq allows.
fn boundary(data: &[u8], end: usize) -> bool {
    data.get(end).is_none_or(|byte| !byte.is_ascii_alphanumeric() && !b"._+-".contains(byte))
}

/// A number token: its end, and its rewrite unless it is malformed.
type NumberToken = Option<(usize, Option<(String, Option<Special>)>)>;

/// @param data: bytes that start with the token. @returns its end and its rewrite, if jq reads a number there; a rewrite of
/// `None` is a malformed number.
fn number_token(data: &[u8]) -> NumberToken {
    let mut i = 0;
    let mut negative = false;
    if either_at(data, i, b'+', b'-') {
        negative = data[i] == b'-';
        i += 1;
    }
    let rest = &data[i..];
    for (word, special) in
        [("infinity", Special::Inf(negative)), ("inf", Special::Inf(negative)), ("nan", Special::Nan), ("snan", Special::Nan)]
    {
        if rest.len() >= word.len() && rest[..word.len()].eq_ignore_ascii_case(word.as_bytes()) {
            let mut end = i + word.len();
            while matches!(special, Special::Nan) && data.get(end) == Some(&b'0') {
                end += 1;
            }
            return Some((end, boundary(data, end).then(|| (String::new(), Some(special)))));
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
    Some((i, boundary(data, i).then(|| (canonical(negative, int, frac, exp), None))))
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

/// How an input ended, in jq's numbers: 0 for a last output that counts as true, or the one of an error or a halt.
const LAST_FALSE: i32 = -1;
const NO_OUTPUT: i32 = -4;
const RAISED: i32 = 5;

/// @param code: a `halt_error` exit code. @returns it as the C `int` jq makes of it.
fn halt_status(code: f64) -> i32 {
    if code > -2_147_483_649.0 && code < 2_147_483_648.0 { code as i32 } else { i32::MIN }
}

/// @param ended: how the last input ended. @param strict: `-e`. @param last: whether the last output counted as true, if there was one.
/// @returns the status of the process.
fn exit_status(ended: i32, strict: bool, last: Option<bool>) -> u8 {
    let status = match (strict, ended, last) {
        (false, ..) => ended.max(0),
        (_, NO_OUTPUT, None) => 4,
        (_, NO_OUTPUT, Some(truthy)) => i32::from(!truthy),
        _ => ended.wrapping_abs(),
    };
    status.to_le_bytes()[0]
}

/// What the filter reaches outside of its values.
struct Reach<'a> {
    input: &'a RefCell<input::Input>,
    err: &'a RefCell<&'a mut dyn Write>,
    /// How `debug` writes.
    layout: write::Layout,
    styles: Option<&'a [String; 8]>,
    environment: &'a dyn Fn() -> Vec<(String, String)>,
    zone: Option<String>,
    shelf: &'a modules::Shelf<'a>,
}

impl eval::Host for Reach<'_> {
    fn next(&mut self) -> Option<Result<Val, String>> {
        let mut input = self.input.borrow_mut();
        let next = input.next();
        for message in input.messages() {
            let _ = writeln!(self.err.borrow_mut(), "jq: {message}");
        }
        next
    }

    fn place(&mut self) -> (Option<String>, usize) {
        let input = self.input.borrow();
        let (name, line) = input.location();
        (name.map(str::to_owned), line)
    }

    /// @param debug: whether the call was `debug`. @param value: the value called on.
    fn note(&mut self, debug: bool, value: &Val) {
        let mut text = Vec::new();
        if debug {
            write::json(&mut text, &self.layout, &Val::from(vec![Val::from("DEBUG:"), value.clone()]));
            if let Some(styles) = self.styles {
                text = colorize(&text, styles);
            }
            text.push(b'\n');
        } else if let Some(string) = value.text() {
            text.extend_from_slice(string.as_bytes());
        } else {
            write::json(&mut text, &write::Layout::default(), value);
        }
        let mut err = self.err.borrow_mut();
        let _ = err.write_all(&text);
        let _ = err.flush();
    }

    fn environment(&mut self) -> Val {
        let mut map = Map::default();
        for (name, value) in (self.environment)() {
            map.insert(Str::from(name), Val::from(value));
        }
        Val::from(map)
    }

    fn zone(&mut self) -> jiff::tz::TimeZone {
        crate::ls::time_zone(self.zone.as_deref())
    }

    fn folders(&mut self) -> Val {
        self.shelf.list()
    }

    /// @param name: a module, as `import` names it. @returns what `modulemeta` gives for it.
    fn module(&mut self, name: &str) -> Result<Val, String> {
        let (module, messages) = parse::module(name, self.shelf);
        for message in messages {
            let _ = writeln!(self.err.borrow_mut(), "{message}");
        }
        module
    }
}

/// @param option: `--rawfile` or `--slurpfile`. @param name: variable name. @param file: file name. @param why: reason text.
fn could_not_open(option: &str, name: &str, file: &str, why: &str) -> ParseError {
    ParseError::BadJson(format!("Bad JSON in {option} {name} {file}: Could not open {file}: {why}"))
}

/// @param args: command-line arguments. @param yaml: `yq` mode. @param load: file reader, reason text on error.
fn parse(args: &[&str], yaml: bool, load: &mut dyn FnMut(&str) -> Result<Vec<u8>, String>) -> Result<Options, ParseError> {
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
                    match read::single(a.as_bytes()) {
                        Ok(parsed) => parsed,
                        Err(_) => return Err(ParseError::Usage("invalid JSON text passed to --jsonargs".to_owned())),
                    }
                } else {
                    Val::from(a)
                };
                o.positional.push(value);
            } else {
                o.files.push(a.to_owned());
            }
            continue;
        }
        if let Some(folder) = a.strip_prefix("-L") {
            let folder = if folder.is_empty() { args.get(i).copied().ok_or(ParseError::NoFolder)? } else { folder };
            i += usize::from(a == "-L");
            o.folders.get_or_insert_default().push(folder.to_owned());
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
            "--build-configuration" => {
                o.action = Some(Action::Build);
                return Ok(o);
            }
            "--from-file" => o.from_file = true,
            "--binary" => {}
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
            "--stream" => o.stream = true,
            "--stream-errors" => (o.stream, o.stream_errors) = (true, true),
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
                if o.vars.iter().all(|known| known.0 != **name) {
                    let parsed = match a {
                        "--arg" => Val::from(*value),
                        "--argjson" => match read::single(value.as_bytes()) {
                            Ok(parsed) => parsed,
                            Err(_) => return Err(ParseError::Usage("invalid JSON text passed to --argjson".to_owned())),
                        },
                        "--rawfile" => match load(value) {
                            Ok(data) => Val::from(read::lossy(&data)),
                            Err(why) => return Err(could_not_open("--rawfile", name, value, &why)),
                        },
                        _ => match load(value) {
                            Ok(data) => match read::many(data.into()) {
                                Ok(values) => Val::from(values),
                                Err(why) => return Err(ParseError::BadJson(format!("Bad JSON in --slurpfile {name} {value}: {why}"))),
                            },
                            Err(why) => return Err(could_not_open("--slurpfile", name, value, &why)),
                        },
                    };
                    o.vars.push(((*name).to_owned(), parsed));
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
                        'b' => {}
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
    let mut named = Map::default();
    for (name, value) in &o.vars {
        named.insert(Str::from(name.as_str()), value.clone());
    }
    value::object([("positional", Val::from(o.positional.clone())), ("named", Val::from(named))])
}

/// @param io: streams. @param message: error text.
fn usage(io: &mut Io, message: &str) -> u8 {
    let _ = writeln!(io.err, "{message}");
    let _ = writeln!(io.err, "Use jq --help for help with command-line options,");
    let _ = writeln!(io.err, "or see the jq manpage, or online docs  at https://jqlang.org");
    2
}

/// How this jq was built: it is part of lajush, which has nothing to choose there.
const BUILD: &str = concat!("lajush ", env!("CARGO_PKG_VERSION"));

const HELP: &str = "Usage:\tjq [options] <jq filter> [file...]\n\
\tjq [options] --args <jq filter> [strings...]\n\
\tjq [options] --jsonargs <jq filter> [JSON_TEXTS...]\n\
\n\
The filter is `.` if there is none and the input or the output is no terminal.\n\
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
      --stream              read the paths and leaves of the inputs, as they come\n\
      --stream-errors       like --stream, with parse errors as inputs too\n\
  -C, --color-output        colorize JSON output\n\
  -M, --monochrome-output   disable colored output\n\
  -S, --sort-keys           sort keys of objects on output\n\
  -e, --exit-status         set the exit status from the last output\n\
  -f, --from-file FILE      read the filter from FILE\n\
  -L FOLDER                 look for modules in FOLDER\n\
      --arg NAME VALUE      set $NAME to the string VALUE\n\
      --argjson NAME JSON   set $NAME to the JSON value\n\
      --slurpfile NAME FILE set $NAME to an array of JSON values in FILE\n\
      --rawfile NAME FILE   set $NAME to the string contents of FILE\n\
      --args                remaining arguments are positional strings\n\
      --jsonargs            remaining arguments are positional JSON\n\
      --tab                 use tabs for indentation\n\
      --indent N            use N spaces for indentation\n\
      --build-configuration display how this command was built and exit\n\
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
        Err(ParseError::Usage(message)) => return usage(io, &format!("jq: {message}")),
        Err(ParseError::NoFolder) => return usage(io, "-L takes a parameter: (e.g. -L /search/path or -L/search/path)"),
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
        Some(Action::Build) => {
            let _ = writeln!(io.out, "{BUILD}");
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
            None if io.in_is_tty && io.out_is_tty => {
                let _ = write!(io.err, "{}", HELP.replace("jq", name));
                return 2;
            }
            None => ".".to_owned(),
        }
    };
    let styles = color.then_some(&styles);
    let status = if code.len() > LONG { stack::grow(|| filter(io, &o, &code, styles)) } else { Some(filter(io, &o, &code, styles)) };
    status.unwrap_or_else(|| {
        let _ = writeln!(io.err, "{name}: cannot start a thread for the filter");
        2
    })
}

/// The length of a filter that may nest too deep for the stack of this thread, as the parser goes as deep as it does.
const LONG: usize = 2048;

/// @param io: streams and files. @param o: parsed options. @param code: the filter. @param styles: colours, if the output has any.
fn filter(io: &mut Io, o: &Options, code: &str, styles: Option<&[String; 8]>) -> u8 {
    let mut globals = o.vars.clone();
    globals.push(("ARGS".to_owned(), args_value(o)));
    globals.push(("JQ_BUILD_CONFIGURATION".to_owned(), Val::from(BUILD)));
    let home = io.env("HOME").or_else(|| if cfg!(windows) { io.env("USERPROFILE") } else { None });
    let file = o.filter.as_deref().filter(|_| o.from_file);
    let shelf = modules::Shelf::new(io.absolute, o.folders.as_deref(), home, file);
    let program = match parse::program(code, &globals, &shelf) {
        Ok(program) => program,
        Err((messages, count)) => {
            for message in &messages {
                let _ = writeln!(io.err, "{message}");
            }
            let _ = writeln!(io.err, "jq: {count} compile error{}", if count == 1 { "" } else { "s" });
            return 3;
        }
    };
    let input = RefCell::new(input::Input::new(io, o));
    let zone = io.env("TZ");
    let Io { out, err, environment, .. } = io;
    let err: RefCell<&mut dyn Write> = RefCell::new(&mut **err);
    let layout = write::Layout { indent: None, sort_keys: o.sort_keys, ascii: o.ascii_output, marks: styles.is_some() };
    let mut reach = Reach { input: &input, err: &err, layout, styles, environment: *environment, zone, shelf: &shelf };
    let machine = Machine::new(&program, &mut reach);
    let mut output = Output {
        out,
        o,
        styles,
        layout: write::Layout {
            indent: if o.compact { None } else { Some(o.indent.clone().unwrap_or_else(|| "  ".to_owned())) },
            sort_keys: o.sort_keys,
            ascii: o.ascii_output,
            marks: styles.is_some(),
        },
        json: Vec::new(),
        documents: 0,
        last: None,
        failure: None,
    };
    let status = stack::enter(|| value::telling_apart(program.apart, || run_inputs(&machine, &mut output, &input, &err)));
    let Output { out, failure, .. } = output;
    let flushed = out.flush();
    if flushed.is_err() {
        *out = std::io::BufWriter::new(Box::new(std::io::sink()));
    }
    match failure.or(flushed.err()) {
        None => status,
        Some(error) if broken_pipe(&error) => crate::builtin_io::BROKEN_PIPE_STATUS,
        Some(error) => {
            let _ = writeln!(err.borrow_mut(), "jq: error: writing output failed: {}", os_error_text(&error));
            2
        }
    }
}

/// Where the outputs go, and what is known of them so far.
struct Output<'a, 'o> {
    out: &'a mut std::io::BufWriter<Box<dyn Write + 'o>>,
    o: &'a Options,
    styles: Option<&'a [String; 8]>,
    layout: write::Layout,
    json: Vec<u8>,
    /// `yq -y`: a `---` line stands between documents.
    documents: usize,
    /// Whether the last output was neither `false` nor `null`.
    last: Option<bool>,
    /// Why the last write failed.
    failure: Option<std::io::Error>,
}

impl Output<'_, '_> {
    /// @param value: an output to write.
    fn write(&mut self, value: &Val) -> std::io::Result<()> {
        let o = self.o;
        let raw = value.text().filter(|_| o.raw_output);
        let json = &mut self.json;
        json.clear();
        if o.seq && !o.yaml_output && raw.is_none() {
            json.push(RS);
        }
        match raw {
            Some(text) if !o.ascii_output => json.extend_from_slice(text.as_bytes()),
            _ if o.yaml_output => {
                self.documents += 1;
                if self.documents > 1 {
                    json.extend_from_slice(b"---\n");
                }
                let Some(yaml) = yaml::write(value, o.sort_keys) else {
                    return Err(std::io::Error::other("the value is nested too deep for YAML"));
                };
                json.extend_from_slice(yaml.as_bytes());
            }
            _ => match self.styles.filter(|_| raw.is_none()) {
                Some(styles) => {
                    let mut plain = Vec::new();
                    write::json(&mut plain, &self.layout, value);
                    json.extend_from_slice(&colorize(&plain, styles));
                }
                None => write::json(json, &self.layout, value),
            },
        }
        if o.raw_output0 {
            json.push(0);
        } else if !o.join && !(o.yaml_output && raw.is_none()) {
            json.push(b'\n');
        }
        self.out.write_all(json)?;
        if o.unbuffered { self.out.flush() } else { Ok(()) }
    }
}

/// @param machine: the filter. @param output: where its outputs go. @param input: what it reads. @param err: for messages.
/// @returns the exit status.
fn run_inputs(machine: &Machine, output: &mut Output, input: &RefCell<input::Input>, err: &RefCell<&mut dyn Write>) -> u8 {
    let o = output.o;
    let mut status = NO_OUTPUT;
    let mut last = None;
    let mut started = false;
    while !(o.null_input && started) && (o.null_input || !input.borrow().failed()) {
        let next = if o.null_input { Some(Ok(Val::Null)) } else { machine.host.borrow_mut().next() };
        let value = match next {
            None => break,
            Some(Ok(value)) => value,
            Some(Err(message)) if o.seq && !o.yaml => {
                let _ = writeln!(err.borrow_mut(), "jq: ignoring parse error: {message}");
                continue;
            }
            Some(Err(message)) => {
                let _ = output.out.flush();
                let _ = writeln!(err.borrow_mut(), "jq: {}{message}", if o.yaml { "" } else { "parse error: " });
                status = if o.yaml { 2 } else { RAISED };
                break;
            }
        };
        started = true;
        let mut holds_nul = false;
        // @param value: an output.
        let mut write = |value: Val| {
            if o.raw_output0 && !o.ascii_output && matches!(&value, Val::Str(text) if text.as_str().contains('\0')) {
                holds_nul = true;
                return Err(Stop::Closed);
            }
            output.last = Some(value.truthy());
            output.write(&value).map_err(|error| {
                output.failure = Some(error);
                Stop::Closed
            })
        };
        let mut ended = machine.run(value, &mut write);
        if output.failure.is_some() {
            return 2;
        }
        if holds_nul {
            ended = Err(Stop::Raise(Val::from("Cannot dump a string containing NUL with --raw-output0 option")));
        }
        status = match output.last.take() {
            None => NO_OUTPUT,
            Some(true) => 0,
            Some(false) => LAST_FALSE,
        };
        match ended {
            Err(Stop::Raise(error)) => {
                let _ = output.out.flush();
                let place = match input.borrow().location() {
                    (Some(name), line) => format!("{name}:{line}"),
                    (None, _) => "<unknown>".to_owned(),
                };
                let mut err = err.borrow_mut();
                let _ = match error.text() {
                    Some(text) => writeln!(err, "jq: error (at {place}): {text}"),
                    None => writeln!(err, "jq: error (at {place}) (not a string): {}", error.json()),
                };
                status = RAISED;
            }
            Err(Stop::Halt(halt)) => {
                let _ = output.out.flush();
                let value;
                (status, value) = *halt;
                let mut err = err.borrow_mut();
                let _ = match value {
                    None | Some(Val::Null) => Ok(()),
                    Some(Val::Str(text)) => err.write_all(text.as_str().as_bytes()),
                    Some(value) => writeln!(err, "{}", value.json()),
                };
                break;
            }
            _ => {}
        }
        if status <= 0 && status != NO_OUTPUT {
            last = Some(status != LAST_FALSE);
        }
    }
    if input.borrow().failed() { 2 } else { exit_status(status, o.exit_status, last) }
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
    }

    #[test]
    fn exit_statuses_follow_jq() {
        for (code, plain, strict) in [
            (5.0, 5, 5),
            (2.9, 2, 2),
            (300.0, 44, 44),
            (0.0, 0, 0),
            (-1.0, 0, 1),
            (-2.9, 0, 2),
            (f64::NAN, 0, 0),
            (f64::INFINITY, 0, 0),
            (2_147_483_648.0, 0, 0),
        ] {
            let ended = super::halt_status(code);
            assert_eq!((super::exit_status(ended, false, None), super::exit_status(ended, true, None)), (plain, strict), "{code}");
        }
        for (last, want) in [(None, 4), (Some(false), 1), (Some(true), 0)] {
            assert_eq!(super::exit_status(super::NO_OUTPUT, true, last), want);
            assert_eq!(super::exit_status(super::NO_OUTPUT, false, last), 0);
        }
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
        assert_eq!(super::args_value(&o).json(), r#"{"positional":["a"],"named":{"x":"1"}}"#);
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
        assert_eq!(o.vars[0].1.json(), "\"hi\\n\"");
        assert_eq!(o.vars[1].1.json(), "[1,{\"a\":2}]");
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
    fn stream_options_parse() {
        let o = parse(&["--stream", "."]).unwrap();
        assert!(o.stream && !o.stream_errors);
        let o = parse(&["--stream-errors", "."]).unwrap();
        assert!(o.stream && o.stream_errors && !o.seq);
        assert!(super::HELP.contains("--stream ") && super::HELP.contains("--stream-errors"));
    }
}
