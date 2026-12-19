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
    /// `--arg` / `--argjson` values, with their `$` names.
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

/// @param args: command-line arguments. @param yaml: `yq` mode.
fn parse(args: &[&str], yaml: bool) -> Result<Options, String> {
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
                    match jaq_json::read::parse_single(a.as_bytes()) {
                        Ok(parsed) => parsed,
                        Err(_) => return Err("invalid JSON text passed to --jsonargs".to_owned()),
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
                let text = args.get(i).ok_or("--indent takes one parameter")?;
                i += 1;
                o.indent = Some(indent_text(text)?);
                o.compact = false;
            }
            "--arg" | "--argjson" => {
                let (Some(name), Some(value)) = (args.get(i), args.get(i + 1)) else {
                    return Err(format!("{a} takes two parameters (e.g. {a} varname value)"));
                };
                i += 2;
                let name = format!("${name}");
                let mut seen = false;
                for (existing, _) in &o.vars {
                    if existing == &name {
                        seen = true;
                    }
                }
                if !seen {
                    let value = if a == "--arg" {
                        Val::from((*value).to_owned())
                    } else {
                        match jaq_json::read::parse_single(value.as_bytes()) {
                            Ok(parsed) => parsed,
                            Err(_) => return Err("invalid JSON text passed to --argjson".to_owned()),
                        }
                    };
                    o.vars.push((name, value));
                }
            }
            _ if a.starts_with("--") => return Err(format!("Unknown option {a}")),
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
                        _ => return Err(format!("Unknown option {a}")),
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
        for v in jaq_json::read::parse_many(&data) {
            match v {
                Ok(v) => values.push(v),
                Err(e) => {
                    failures.push((parse_message(&e.to_string(), &data, lines_before), 5));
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
    let mut offset = 0usize;
    if let Some(rest) = error.strip_prefix("byte offset ")
        && let Some(head) = rest.split(':').next()
        && let Ok(parsed) = head.parse()
    {
        offset = parsed;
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
    let o = match parse(args, yaml) {
        Ok(o) => o,
        Err(message) => return usage(io, &message),
    };
    let name = if yaml { "yq" } else { "jq" };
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
    #[test]
    fn version_help_and_filter_file_parse() {
        assert_eq!(super::parse(&["--version"], false).unwrap().action, Some(super::Action::Version));
        assert_eq!(super::parse(&["-V"], false).unwrap().action, Some(super::Action::Version));
        assert_eq!(super::parse(&["--help"], false).unwrap().action, Some(super::Action::Help));
        assert_eq!(super::parse(&["-hV"], false).unwrap().action, Some(super::Action::Help));
        assert_eq!(super::parse(&["-xV"], false).unwrap().action, Some(super::Action::Version));
        assert_eq!(super::parse(&["--version", "--bogus"], false).unwrap().action, Some(super::Action::Version));
        assert!(super::parse(&["--bogus", "--version"], false).is_err());
        let o = super::parse(&["-f", "f.jq", "in.json"], false).unwrap();
        assert_eq!((o.from_file, o.filter.as_deref(), o.files), (true, Some("f.jq"), vec!["in.json".to_owned()]));
        let o = super::parse(&[".", "-f", "f.jq", "in.json"], false).unwrap();
        assert_eq!((o.from_file, o.filter.as_deref(), o.files), (true, Some("."), vec!["f.jq".to_owned(), "in.json".to_owned()]));
        assert_eq!(super::parse(&["--indent", "-1", "."], false).unwrap().indent.as_deref(), Some("\t"));
        assert!(super::parse(&["--indent", "8", "."], false).is_err());
        assert!(super::parse(&["--indent", " 3", "."], false).is_err());
        assert!(super::parse(&["--indent", "99999999999999999999999999", "."], false).is_err());
        assert_eq!(super::parse(&["--indent", "0", "."], false).unwrap().indent.as_deref(), Some(""));
        let o = super::parse(&["-rf", "f.jq", "in.json"], false).unwrap();
        assert!(o.raw_output && o.from_file && o.filter.as_deref() == Some("f.jq"));
        assert!(super::parse(&["-fa.jq", "in.json"], false).is_err());
        assert!(super::parse(&["-ff", "f.jq", "in.json"], false).unwrap().from_file);
        assert!(super::parse(&["-f", "-f", "f.jq", "in.json"], false).unwrap().from_file);
    }

    #[test]
    fn output_modes_parse_and_escape() {
        let o = super::parse(&["--raw-output0", ".a"], false).unwrap();
        assert!(o.raw_output && o.raw_output0 && !o.join);
        let o = super::parse(&["-aj", ".a"], false).unwrap();
        assert!(o.ascii_output && o.raw_output && o.join && !o.raw_output0);
        assert!(super::parse(&["--unbuffered", "."], false).unwrap().unbuffered);
        assert_eq!(super::ascii_escaped("{\"hé\":\"😀\"}".as_bytes()), b"{\"h\\u00e9\":\"\\ud83d\\ude00\"}");
        assert_eq!(super::ascii_escaped(b"plain"), b"plain");
    }

    #[test]
    fn args_and_jsonargs_parse() {
        let o = super::parse(&["-n", "$ARGS", "--args", "a", "b"], false).unwrap();
        assert_eq!(o.positional.len(), 2);
        assert!(o.files.is_empty());
        let o = super::parse(&["$ARGS.positional", "in.json", "--args", "z"], false).unwrap();
        assert_eq!(o.files, vec!["in.json".to_owned()]);
        assert_eq!(o.positional.len(), 1);
        let o = super::parse(&["-n", "$ARGS", "--jsonargs", "1", "--args", "a"], false).unwrap();
        assert_eq!(o.positional.len(), 2);
        assert!(super::parse(&["-n", "$ARGS", "--jsonargs", "notjson"], false).is_err());
        let o = super::parse(&["-n", "--arg", "x", "1", "$ARGS", "--args", "a"], false).unwrap();
        let text = format!("{:?}", super::args_value(&o));
        assert!(text.contains("positional") && text.contains("named"), "{text}");
        let o = super::parse(&["-n", "$ARGS", "--jsonargs", "-1", "-1.5", "-1e3", "-.5"], false).unwrap();
        assert_eq!(o.positional.len(), 4);
        assert!(o.files.is_empty());
        let o = super::parse(&["-n", "$ARGS", "--args", "-1", "-.5", "-9x"], false).unwrap();
        assert_eq!(o.positional.len(), 3);
        let o = super::parse(&["-n", "-1"], false).unwrap();
        assert_eq!(o.filter.as_deref(), Some("-1"));
        let o = super::parse(&[".", "-1"], false).unwrap();
        assert_eq!(o.files, vec!["-1".to_owned()]);
        let o = super::parse(&["-n", "$ARGS", "--args", "-1", "--arg", "y", "z", "-2"], false).unwrap();
        assert_eq!(o.positional.len(), 2);
        assert!(super::parse(&["-n", "$ARGS", "--args", "-1", "-x"], false).is_err());
        assert!(super::parse(&["-n", "$ARGS", "--jsonargs", "-1x"], false).is_err());
        let o = super::parse(&["-n", "--arg", "x", "1", "--arg", "x", "2", "[$x,$ARGS]"], false).unwrap();
        assert_eq!(o.vars.len(), 1);
    }

    #[test]
    fn own_formats_parse() {
        let defs = jaq_core::load::parse(super::OWN_DEFS, |p| p.defs()).expect("OWN_DEFS parse");
        assert_eq!(defs.len(), 2);
    }
}
