//! `xargs`: builds command lines from standard input (or `-a FILE`) and runs
//! them, as GNU findutils' `xargs` does. Each command runs in a copy of the
//! calling shell (a subshell, no new process), so lajush's in-process
//! commands, functions and programs on `PATH` all run as typed; its stdin is
//! the null device, its output goes where xargs' goes.
//!
//! Input: words split on blanks with quotes and backslashes (default), lines
//! (`-I`, `-L`), NUL-ended items (`-0`) or items ended by `-d CHAR`.
//! Options: `-n N`, `-L N`, `-I R`/`-i`, `-0`, `-d C`, `-a FILE`, `-E EOF`,
//! `-r`, `-t`, `-p` (as `-t`: there is no terminal), `-P N` (run in turn),
//! `-s N` and `-x`. Status: 0, 123 if a command exited 1–125, 124 if one
//! exited 255, 126 or 127 if one could not run.

use std::io::{Read, Write};

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::rawbytes;

use crate::builtin_io::os_error_text;

/// The `xargs` builtin.
pub struct Xargs {
    args: Vec<CommandArg>,
}

impl ParseArgs for Xargs {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - build and run command lines from standard input\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

#[derive(Clone, PartialEq, Debug)]
enum Split {
    /// Blanks, quotes and backslashes.
    Words,
    /// Items ended by this byte, taken as they are.
    By(u8),
}

#[derive(Debug)]
struct Options {
    split: Split,
    max_args: Option<usize>,
    max_lines: Option<usize>,
    replace: Option<String>,
    arg_file: Option<String>,
    eof: Option<String>,
    no_empty: bool,
    verbose: bool,
    max_chars: Option<usize>,
    command: Vec<String>,
}

/// Parses the options before the command. `Err` carries GNU's message.
fn parse(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        split: Split::Words,
        max_args: None,
        max_lines: None,
        replace: None,
        arg_file: None,
        eof: None,
        no_empty: false,
        verbose: false,
        max_chars: None,
        command: Vec::new(),
    };
    let mut i = 0;
    let number = |name: &str, v: &str| -> Result<usize, String> {
        v.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| format!("invalid number \"{v}\" for -{name} option"))
    };
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            i += 1;
            break;
        }
        if !a.starts_with('-') || a == "-" {
            break;
        }
        i += 1;
        // Long options.
        if let Some(long) = a.strip_prefix("--") {
            let (key, value) = match long.split_once('=') {
                Some((k, v)) => (k, Some(v.to_owned())),
                None => (long, None),
            };
            let need = |i: &mut usize| -> Result<String, String> {
                if let Some(v) = value.clone() {
                    return Ok(v);
                }
                let v = args.get(*i).cloned().ok_or_else(|| format!("option '--{key}' requires an argument"))?;
                *i += 1;
                Ok(v)
            };
            match key {
                "null" => o.split = Split::By(0),
                "no-run-if-empty" => o.no_empty = true,
                "verbose" | "interactive" => o.verbose = true,
                "exit" | "open-tty" => {}
                "replace" => {
                    o.replace = Some(value.unwrap_or_else(|| "{}".to_owned()));
                    o.max_lines = Some(1);
                }
                "eof" => o.eof = value,
                "max-args" => o.max_args = Some(number("n", &need(&mut i)?)?),
                "max-lines" => o.max_lines = Some(value.as_deref().map_or(Ok(1), |v| number("L", v))?),
                "max-procs" => {
                    let _ = need(&mut i)?;
                }
                "max-chars" => o.max_chars = Some(number("s", &need(&mut i)?)?),
                "arg-file" => o.arg_file = Some(need(&mut i)?),
                "delimiter" => o.split = Split::By(delimiter(&need(&mut i)?)?),
                _ => return Err(format!("unrecognized option '{a}'")),
            }
            continue;
        }
        // Short options, possibly bundled; a valued one takes the rest.
        let chars: Vec<char> = a[1..].chars().collect();
        let mut k = 0;
        while k < chars.len() {
            let c = chars[k];
            k += 1;
            let rest: String = chars[k..].iter().collect();
            let value = |i: &mut usize| -> Result<String, String> {
                if !rest.is_empty() {
                    return Ok(rest.clone());
                }
                let v = args.get(*i).cloned().ok_or_else(|| format!("option requires an argument -- '{c}'"))?;
                *i += 1;
                Ok(v)
            };
            match c {
                '0' => o.split = Split::By(0),
                'r' => o.no_empty = true,
                't' | 'p' => o.verbose = true,
                'x' | 'o' => {}
                'i' => {
                    o.replace = Some(if rest.is_empty() { "{}".to_owned() } else { rest.clone() });
                    o.max_lines = Some(1);
                    break;
                }
                'e' => {
                    o.eof = (!rest.is_empty()).then(|| rest.clone());
                    break;
                }
                'l' => {
                    o.max_lines = Some(if rest.is_empty() { 1 } else { number("l", &rest)? });
                    break;
                }
                'I' => {
                    o.replace = Some(value(&mut i)?);
                    o.max_lines = Some(1);
                    break;
                }
                'n' => {
                    o.max_args = Some(number("n", &value(&mut i)?)?);
                    break;
                }
                'L' => {
                    o.max_lines = Some(number("L", &value(&mut i)?)?);
                    break;
                }
                's' => {
                    o.max_chars = Some(number("s", &value(&mut i)?)?);
                    break;
                }
                'P' => {
                    let _ = value(&mut i)?;
                    break;
                }
                'a' => {
                    o.arg_file = Some(value(&mut i)?);
                    break;
                }
                'd' => {
                    o.split = Split::By(delimiter(&value(&mut i)?)?);
                    break;
                }
                'E' => {
                    o.eof = Some(value(&mut i)?);
                    break;
                }
                _ => return Err(format!("invalid option -- '{c}'")),
            }
        }
    }
    o.command = args[i..].to_vec();
    if o.command.is_empty() {
        o.command.push("echo".to_owned());
    }
    Ok(o)
}

const DELIMITER_RULE: &str = "the delimiter must be either a single character or an escape sequence starting with \\.";
const QUOTE_RULE: &str = "by default quotes are special to xargs unless you use the -0 option";

/// The byte `-d` names: one character or an escape (`\n`, `\t`, `\0`,
/// `\\`, `\xHH`, `\NNN`).
fn delimiter(text: &str) -> Result<u8, String> {
    let bad = || format!("invalid input delimiter specification {text}: {DELIMITER_RULE}");
    let b = text.as_bytes();
    match b {
        [c] => Ok(*c),
        [b'\\', rest @ ..] => match rest {
            [b'n'] => Ok(b'\n'),
            [b't'] => Ok(b'\t'),
            [b'r'] => Ok(b'\r'),
            [b'a'] => Ok(7),
            [b'b'] => Ok(8),
            [b'f'] => Ok(12),
            [b'v'] => Ok(11),
            [b'\\'] => Ok(b'\\'),
            [b'x', hex @ ..] => u8::from_str_radix(std::str::from_utf8(hex).map_err(|_| bad())?, 16).map_err(|_| bad()),
            digits if !digits.is_empty() && digits.iter().all(|d| (b'0'..=b'7').contains(d)) => {
                u8::from_str_radix(std::str::from_utf8(digits).map_err(|_| bad())?, 8).map_err(|_| bad())
            }
            _ => Err(bad()),
        },
        _ => Err(bad()),
    }
}

/// One input item and whether a line ended after it (for `-L`).
#[derive(Debug, PartialEq)]
struct Item {
    text: String,
    ends_line: bool,
}

/// Splits input into items. `Err` carries GNU's message.
fn items(input: &str, o: &Options) -> Result<Vec<Item>, String> {
    let mut out = Vec::new();
    if let Split::By(d) = o.split {
        let d = d as char;
        let mut parts: Vec<&str> = input.split(d).collect();
        if parts.last() == Some(&"") {
            parts.pop();
        }
        for p in parts {
            if o.eof.as_deref() == Some(p) {
                break;
            }
            out.push(Item { text: p.to_owned(), ends_line: true });
        }
        return Ok(out);
    }
    let whole_lines = o.replace.is_some();
    let mut chars = input.chars();
    let mut word = String::new();
    let mut in_word = false;
    let mut line_start = true;
    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                if in_word {
                    if o.eof.as_deref() == Some(word.as_str()) {
                        return Ok(out);
                    }
                    out.push(Item { text: std::mem::take(&mut word), ends_line: true });
                    in_word = false;
                }
                // A line ending in a blank goes on to the next (for -L), as
                // GNU's does: the item before the blank keeps `ends_line` off.
                line_start = true;
            }
            ' ' | '\t' if !whole_lines || (line_start && !in_word) => {
                if in_word && !whole_lines {
                    if o.eof.as_deref() == Some(word.as_str()) {
                        return Ok(out);
                    }
                    out.push(Item { text: std::mem::take(&mut word), ends_line: false });
                    in_word = false;
                }
            }
            '\'' | '"' => {
                in_word = true;
                line_start = false;
                loop {
                    match chars.next() {
                        Some(q) if q == c => break,
                        Some('\n') | None => {
                            let which = if c == '\'' { "single" } else { "double" };
                            return Err(format!("unmatched {which} quote; {QUOTE_RULE}"));
                        }
                        Some(other) => word.push(other),
                    }
                }
            }
            '\\' => {
                in_word = true;
                line_start = false;
                if let Some(n) = chars.next() {
                    word.push(n);
                }
            }
            other => {
                in_word = true;
                line_start = false;
                word.push(other);
            }
        }
    }
    if in_word && o.eof.as_deref() != Some(word.as_str()) {
        out.push(Item { text: word, ends_line: true });
    }
    Ok(out)
}

/// The command lines to run, each a list of words.
fn invocations(items: Vec<Item>, o: &Options) -> Vec<Vec<String>> {
    let mut runs = Vec::new();
    if let Some(r) = &o.replace {
        for item in items {
            runs.push(o.command.iter().map(|w| w.replace(r.as_str(), &item.text)).collect());
        }
        return runs;
    }
    let mut current: Vec<String> = Vec::new();
    let mut lines = 0;
    let base_len: usize = o.command.iter().map(|w| w.len() + 1).sum();
    let mut chars = base_len;
    for item in items {
        let len = item.text.len() + 1;
        if o.max_chars.is_some_and(|max| !current.is_empty() && chars + len > max) {
            runs.push(std::mem::take(&mut current));
            chars = base_len;
            lines = 0;
        }
        chars += len;
        current.push(item.text);
        if item.ends_line {
            lines += 1;
        }
        let full_args = o.max_args.is_some_and(|n| current.len() >= n);
        let full_lines = o.max_lines.is_some_and(|n| lines >= n);
        if full_args || full_lines {
            runs.push(std::mem::take(&mut current));
            chars = base_len;
            lines = 0;
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    runs.into_iter().map(|args| o.command.iter().cloned().chain(args).collect()).collect()
}

/// A word quoted for bash.
pub(crate) fn quote(word: &str) -> String {
    if !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+%@".contains(c)) {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

impl<SE: ShellExtensions> Builtin<SE> for Xargs {
    type Error = brush_core::Error;

    /// Runs `xargs`.
    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let args = crate::builtin_io::arg_texts(&self.args);
        let o = match parse(&args) {
            Ok(o) => o,
            Err(message) => {
                if let Some(program) = crate::system::program(&context) {
                    return crate::system::run(context, program, self.args).await;
                }
                let _ = writeln!(context.stderr(), "xargs: {message}");
                let _ = writeln!(context.stderr(), "Try 'xargs --help' for more information.");
                return Ok(ExecutionResult::new(1));
            }
        };
        let mut input = Vec::new();
        let read = match &o.arg_file {
            Some(name) if name != "-" => std::fs::File::open(context.shell.absolute_path(name)).and_then(|mut f| f.read_to_end(&mut input)),
            _ => context.stdin().read_to_end(&mut input),
        };
        if let Err(e) = read {
            let name = o.arg_file.clone().unwrap_or_else(|| "standard input".to_owned());
            let _ = writeln!(context.stderr(), "xargs: {name}: {}", os_error_text(&e));
            return Ok(ExecutionResult::new(1));
        }
        let text = rawbytes::decode(&input);
        let found = match items(&text, &o) {
            Ok(found) => found,
            Err(message) => {
                let _ = writeln!(context.stderr(), "xargs: {message}");
                return Ok(ExecutionResult::new(1));
            }
        };
        let mut runs = invocations(found, &o);
        if runs.is_empty() && !o.no_empty && o.replace.is_none() {
            runs.push(o.command.clone());
        }
        let mut status = 0u8;
        for words in runs {
            let line = words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ");
            if o.verbose {
                let shown = words.join(" ");
                let _ = writeln!(context.stderr(), "{}", String::from_utf8_lossy(&rawbytes::encode(&shown)));
            }
            let Some(mut sub) = subshell(&context) else { return Ok(ExecutionResult::new(126)) };
            let params = sub.default_exec_params();
            let code: u8 = match sub.run_string(line, &brush_core::SourceInfo::default(), &params).await {
                Ok(result) => result.exit_code.into(),
                Err(_) => 126,
            };
            match code {
                0 => {}
                1..=125 => status = 123,
                255 => {
                    let _ = writeln!(context.stderr(), "xargs: {}: exited with status 255; aborting", words[0]);
                    return Ok(ExecutionResult::new(124));
                }
                126 | 127 => return Ok(ExecutionResult::new(code)),
                _ => return Ok(ExecutionResult::new(125)),
            }
        }
        Ok(ExecutionResult::new(status))
    }
}

/// A copy of the calling shell (a subshell) reading the null device and
/// writing where xargs writes; `None` if the null device cannot be opened.
pub(crate) fn subshell<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>) -> Option<brush_core::Shell<SE>> {
    let mut sub = context.shell.clone();
    let null = brush_core::openfiles::null().ok()?;
    let mut files: Vec<(brush_core::ShellFd, OpenFile)> = vec![(OpenFiles::STDIN_FD, null)];
    files.extend(context.try_fd(OpenFiles::STDOUT_FD).map(|f| (OpenFiles::STDOUT_FD, f)));
    files.extend(context.try_fd(OpenFiles::STDERR_FD).map(|f| (OpenFiles::STDERR_FD, f)));
    sub.replace_open_files(files.into_iter());
    Some(sub)
}

#[cfg(test)]
mod tests {
    use super::{Item, Split, invocations, items, parse, quote};

    fn opts(args: &[&str]) -> super::Options {
        parse(&args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()).unwrap()
    }

    fn runs(args: &[&str], input: &str) -> Vec<Vec<String>> {
        let o = opts(args);
        invocations(items(input, &o).unwrap(), &o)
    }

    #[test]
    fn options_and_the_command_are_parsed() {
        let o = opts(&["-n1", "-0", "grep", "-l", "x"]);
        assert_eq!((o.max_args, o.split, o.command), (Some(1), Split::By(0), vec!["grep".into(), "-l".into(), "x".into()]));
        assert_eq!(opts(&[]).command, ["echo"]);
        assert_eq!(opts(&["-I", "{}", "echo", "<{}>"]).replace.as_deref(), Some("{}"));
        assert_eq!(opts(&["-d,", "echo"]).split, Split::By(b','));
        assert_eq!(opts(&["-d", "\\n"]).split, Split::By(b'\n'));
    }

    #[test]
    fn input_splits_as_gnu_xargs_splits_it() {
        let o = opts(&[]);
        let texts = |input: &str| items(input, &o).unwrap().into_iter().map(|i| i.text).collect::<Vec<_>>();
        assert_eq!(texts("a b\nc\n"), ["a", "b", "c"]);
        assert_eq!(texts("'quoted arg' plain\n"), ["quoted arg", "plain"]);
        assert_eq!(texts("a\\ b \"c d\"\n"), ["a b", "c d"]);
        assert!(items("'open\n", &o).is_err());
        assert_eq!(items("x", &o).unwrap(), [Item { text: "x".into(), ends_line: true }]);
    }

    #[test]
    fn items_group_into_command_lines() {
        assert_eq!(runs(&["echo"], "a\nb\nc\n"), [vec!["echo", "a", "b", "c"]]);
        assert_eq!(runs(&["-n1", "echo", "x"], "a\nb\n"), [vec!["echo", "x", "a"], vec!["echo", "x", "b"]]);
        assert_eq!(runs(&["-I{}", "echo", "<{}>"], "a\nb\n"), [vec!["echo", "<a>"], vec!["echo", "<b>"]]);
        assert_eq!(runs(&["-d,", "-n2", "echo"], "x,y,z"), [vec!["echo", "x", "y"], vec!["echo", "z"]]);
        assert_eq!(runs(&["-L1", "echo", "line"], "a b\nc d\n"), [vec!["echo", "line", "a", "b"], vec!["echo", "line", "c", "d"]]);
        assert_eq!(runs(&["-0", "-n1", "echo"], "a b\0c\0"), [vec!["echo", "a b"], vec!["echo", "c"]]);
    }

    #[test]
    fn words_are_quoted_for_bash() {
        assert_eq!(quote("a.txt"), "a.txt");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(""), "''");
    }
}
