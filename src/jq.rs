//! `jq`: filters JSON as jq does, with the jaq crates (jq's language, its
//! standard library, JSON in and out). Options: `-n`, `-s`, `-r`, `-j`,
//! `-c`, `-S`, `-e`, `--tab`, `--indent N`, `--arg NAME VALUE`, `--argjson
//! NAME JSON`, `--raw-input`/`-R`, `--version`/`-V`, `--help`/`-h`. A filter's `halt` ends this command, not
//! lajush. Exit status: 0; 1 with `-e` when the last output was `false` or
//! `null`; 2 bad input or file; 3 bad program; 5 a run-time error.

use std::io::Write;

use jaq_core::load::{Arena, File, Loader};
use jaq_core::{Compiler, Ctx, Vars, data};
use jaq_json::Val;

use crate::builtin_io::os_error_text;
use crate::tool::{Io, broken_pipe, tool};

tool!(Jq, "jq", "filter JSON", run);
tool!(Yq, "yq", "filter YAML with jq's language", run_yq);

#[derive(Default)]
struct Options {
    null_input: bool,
    slurp: bool,
    raw_output: bool,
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
    /// `--arg` / `--argjson` values, with their `$` names.
    vars: Vec<(String, Val)>,
    filter: Option<String>,
    files: Vec<String>,
    version: bool,
    help: bool,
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

fn parse(args: &[&str], yaml: bool) -> Result<Options, String> {
    let mut o = Options { yaml, ..Options::default() };
    let mut i = 0;
    let mut options_end = false;
    while i < args.len() {
        let a = args[i];
        i += 1;
        if options_end || !a.starts_with('-') || a == "-" {
            if o.filter.is_none() {
                o.filter = Some(a.to_owned());
            } else {
                o.files.push(a.to_owned());
            }
            continue;
        }
        match a {
            "--" => options_end = true,
            "--version" => {
                o.version = true;
                return Ok(o);
            }
            "--help" => {
                o.help = true;
                return Ok(o);
            }
            "--null-input" => o.null_input = true,
            "--slurp" => o.slurp = true,
            "--raw-output" => o.raw_output = true,
            "--join-output" => (o.raw_output, o.join) = (true, true),
            "--compact-output" => o.compact = true,
            "--sort-keys" => o.sort_keys = true,
            "--exit-status" => o.exit_status = true,
            "--raw-input" => o.raw_input = true,
            "--yaml-output" if yaml => o.yaml_output = true,
            "--tab" => o.indent = Some("\t".to_owned()),
            "--color-output" | "--monochrome-output" | "--ascii-output" | "--seq" | "--stream-errors" => {}
            "--indent" => {
                let n: usize = args.get(i).and_then(|v| v.parse().ok()).ok_or("--indent takes one parameter")?;
                i += 1;
                o.indent = Some(" ".repeat(n.min(7)));
            }
            "--arg" | "--argjson" => {
                let (Some(name), Some(value)) = (args.get(i), args.get(i + 1)) else {
                    return Err(format!("{a} takes two parameters (e.g. {a} varname value)"));
                };
                i += 2;
                let value = if a == "--arg" {
                    Val::from((*value).to_owned())
                } else {
                    jaq_json::read::parse_single(value.as_bytes()).map_err(|_| "Invalid JSON text passed to --argjson".to_owned())?
                };
                o.vars.push((format!("${name}"), value));
            }
            _ if a.starts_with("--") => return Err(format!("Unknown arguments: {a}")),
            _ => {
                // jq: `h` anywhere in a cluster means help, even with
                // unknown letters; `V` ends the parse where it stands.
                if a[1..].contains('h') {
                    o.help = true;
                    return Ok(o);
                }
                for c in a[1..].chars() {
                    match c {
                        'n' => o.null_input = true,
                        's' => o.slurp = true,
                        'r' => o.raw_output = true,
                        'j' => (o.raw_output, o.join) = (true, true),
                        'c' => o.compact = true,
                        'S' => o.sort_keys = true,
                        'e' => o.exit_status = true,
                        'R' => o.raw_input = true,
                        'y' if yaml => o.yaml_output = true,
                        'M' | 'C' | 'a' => {}
                        'V' => {
                            o.version = true;
                            return Ok(o);
                        }
                        _ => return Err(format!("Unknown arguments: {a}")),
                    }
                }
            }
        }
    }
    Ok(o)
}

const JQ_HELP: &str = "Usage:\tjq [OPTIONS] FILTER [FILES...]
Options:
  -n, --null-input        use null as the single input value
  -R, --raw-input         read each line as a string
  -s, --slurp             read all inputs into an array
  -c, --compact-output    compact instead of pretty-printed output
  -r, --raw-output        output strings without quotes
  -j, --join-output       like -r, without a newline after each output
  -S, --sort-keys         sort object keys
  -e, --exit-status       set the exit status from the last output
      --tab               use tabs for indentation
      --indent N          use N spaces for indentation
      --arg NAME VALUE    set $NAME to the string VALUE
      --argjson NAME JSON set $NAME to the JSON value
  -V, --version           display version information and exit
  -h, --help              display this help text and exit\n";

const YQ_HELP: &str = "Usage:\tyq [OPTIONS] FILTER [FILES...]
Filter YAML with jq's language. Options are jq's, plus:
  -y, --yaml-output       output YAML instead of JSON
  -V, --version           display version information and exit
  -h, --help              display this help text and exit\n";

fn usage(io: &mut Io, message: &str) -> u8 {
    let _ = writeln!(io.err, "jq: error: {message}");
    let _ = writeln!(io.err, "Use jq --help for help with command-line options,");
    let _ = writeln!(io.err, "or see the jq manpage, or online docs  at https://jqlang.org");
    2
}

/// The values to run the filter on.
fn inputs(io: &mut Io, o: &Options) -> Result<Vec<Val>, (String, u8)> {
    let mut texts: Vec<(String, Vec<u8>)> = Vec::new();
    if o.files.is_empty() {
        if !o.null_input {
            texts.push(("<stdin>".to_owned(), io.read_all("-").map_err(|e| (format!("<stdin>: {}", os_error_text(&e)), 2))?));
        }
    } else {
        for name in &o.files {
            let data = io.read_all(name).map_err(|e| (format!("Could not open {name}: {}", os_error_text(&e)), 2))?;
            texts.push((name.clone(), data));
        }
    }
    let mut values = Vec::new();
    for (name, data) in texts {
        if o.raw_input {
            let text = String::from_utf8_lossy(&data).into_owned();
            if o.slurp {
                values.push(Val::from(text));
            } else {
                values.extend(text.lines().map(|l| Val::from(l.to_owned())));
            }
            continue;
        }
        if o.yaml {
            let text = String::from_utf8_lossy(&data);
            values.extend(crate::yaml::read(&text).map_err(|e| (format!("{e} (while parsing {name})"), 2))?);
            continue;
        }
        for v in jaq_json::read::parse_many(&data) {
            values.push(v.map_err(|e| (format!("{e} (while parsing {name})"), 2))?);
        }
    }
    if o.null_input {
        return Ok(vec![Val::Null]);
    }
    if o.slurp && !o.raw_input {
        return Ok(vec![values.into_iter().collect()]);
    }
    Ok(values)
}

fn run(io: &mut Io, args: &[&str]) -> u8 {
    run_as(io, args, false)
}

fn run_yq(io: &mut Io, args: &[&str]) -> u8 {
    run_as(io, args, true)
}

/// `jq`, or with `yaml` set, `yq`.
fn run_as(io: &mut Io, args: &[&str], yaml: bool) -> u8 {
    let o = match parse(args, yaml) {
        Ok(o) => o,
        Err(message) => return usage(io, &message),
    };
    if o.version {
        let name = if yaml { "yq" } else { "jq" };
        let _ = writeln!(io.out, "{name} (lajush) {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if o.help {
        let _ = write!(io.out, "{}", if yaml { YQ_HELP } else { JQ_HELP });
        return 0;
    }
    let Some(code) = o.filter.clone() else {
        let _ = writeln!(io.err, "Usage:\tjq [OPTIONS] FILTER [FILES...]");
        return 2;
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
    let names: Vec<&str> = o.vars.iter().map(|(n, _)| n.as_str()).collect();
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
    let values = match inputs(io, &o) {
        Ok(v) => v,
        Err((message, status)) => {
            let _ = writeln!(io.err, "jq: error: {message}");
            return status;
        }
    };
    let pp = jaq_json::write::Pp {
        indent: if o.compact { None } else { Some(o.indent.clone().unwrap_or_else(|| "  ".to_owned())) },
        sort_keys: o.sort_keys,
        styles: jaq_json::write::Styles::default(),
        sep_space: !o.compact,
    };
    let vars: Vec<Val> = o.vars.iter().map(|(_, v)| v.clone()).collect();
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
            let written = match (&v, o.raw_output) {
                (Val::TStr(s), true) => io.out.write_all(s).and_then(|()| if o.join { Ok(()) } else { io.out.write_all(b"\n") }),
                _ if o.yaml_output => {
                    documents += 1;
                    let start = if documents > 1 { "---\n" } else { "" };
                    io.out.write_all(format!("{start}{}", crate::yaml::write(&v)).as_bytes())
                }
                _ => jaq_json::write::write(&mut io.out, &pp, 0, &v).and_then(|()| if o.join { Ok(()) } else { io.out.write_all(b"\n") }),
            };
            if let Err(e) = written {
                return if broken_pipe(&e) { crate::builtin_io::BROKEN_PIPE_STATUS } else { 2 };
            }
        }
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
    fn version_and_help_parse() {
        assert!(super::parse(&["--version"], false).unwrap().version);
        assert!(super::parse(&["-V"], false).unwrap().version);
        assert!(super::parse(&["-nV"], false).unwrap().version);
        assert!(super::parse(&["--help"], false).unwrap().help);
        assert!(super::parse(&["-h"], true).unwrap().help);
        assert!(super::parse(&["--version=1"], false).is_err());
        let o = super::parse(&["--version", "--help"], false).unwrap();
        assert!((o.version, o.help) == (true, false));
        let o = super::parse(&["--help", "--version"], false).unwrap();
        assert!((o.version, o.help) == (false, true));
        assert!(super::parse(&["-Vh"], false).unwrap().help);
        assert!(super::parse(&["-Vx"], false).unwrap().version);
        assert!(super::parse(&["-xV"], false).is_err());
        assert!(super::parse(&["--version", "--nonsense"], false).unwrap().version);
    }

    #[test]
    fn own_formats_parse() {
        let defs = jaq_core::load::parse(super::OWN_DEFS, |p| p.defs()).expect("OWN_DEFS parse");
        assert_eq!(defs.len(), 2);
    }
}
