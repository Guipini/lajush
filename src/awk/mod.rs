//! A native `awk`, compared with GNU Awk (gawk) 5.4.2: its command line, its
//! messages and the language as gawk runs it in its default (GNU) mode.
//!
//! The program runs in-process, synchronously; commands (`system()`,
//! `print | "cmd"`, `"cmd" | getline`) run as GNU's `popen` runs them, in a
//! new lajush shell ([`crate::popen`]).
//!
//! Differences from gawk:
//! - `--version` prints `awk (lajush) <version>`, and `-C` prints the same.
//! - Options gawk accepts but lajush does not act on, ignored: `-b`, `-c`,
//!   `-d`, `-D`, `-g`, `-I`, `-L`, `-M`, `-n`, `-N`, `-o`, `-O`, `-p`, `-P`,
//!   `-r`, `-s`, `-S`, `-t` (and their long forms). So `--sandbox` does not
//!   stop `system()` or redirections, `--posix`/`--traditional` keep GNU
//!   behaviour, and no profile, dump or pretty-print file is written.
//! - `-l` (load an extension) is an error: lajush has no gawk extensions.
//! - `-i` reads the file as named, or with `.awk` added; `AWKPATH` is not
//!   searched.
//! - `-E` stops option processing but does not turn off `var=value`
//!   operands.
//! - Text is characters, not bytes: invalid UTF-8 is carried as lajush's
//!   raw-byte stand-ins.

mod lex;
mod parse;
mod run;
mod value;

use std::io::{Read, Write};
use std::path::PathBuf;

use brush_core::builtins::{ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::{ExecutionResult, ShellValue, rawbytes};

use crate::builtin_io::os_error_text;
use parse::ParseError;
use run::{Host, Interp, Jump};

/// gawk's exit status for a fatal error.
const EXIT_FATAL: u8 = 2;
/// gawk's exit status for a usage or syntax error.
const EXIT_FAILURE: u8 = 1;

/// gawk 5.4.2's usage text, verbatim.
const USAGE: &str = "Usage: awk [POSIX or GNU style options] -f progfile [--] file ...
Usage: awk [POSIX or GNU style options] [--] 'program' file ...
POSIX options:\t\tGNU long options: (standard)
\t-f progfile\t\t--file=progfile
\t-F fs\t\t\t--field-separator=fs
\t-v var=val\t\t--assign=var=val
Short options:\t\tGNU long options: (extensions)
\t-b\t\t\t--characters-as-bytes
\t-c\t\t\t--traditional
\t-C\t\t\t--copyright
\t-d[file]\t\t--dump-variables[=file]
\t-D[file]\t\t--debug[=file]
\t-e 'program-text'\t--source='program-text'
\t-E file\t\t\t--exec=file
\t-g\t\t\t--gen-pot
\t-h\t\t\t--help
\t-i includefile\t\t--include=includefile
\t-I\t\t\t--trace
\t-k\t\t\t--csv
\t-l library\t\t--load=library
\t-L[fatal|invalid|no-ext]\t--lint[=fatal|invalid|no-ext]
\t-M\t\t\t--bignum
\t-N\t\t\t--use-lc-numeric
\t-n\t\t\t--non-decimal-data
\t-o[file]\t\t--pretty-print[=file]
\t-O\t\t\t--optimize
\t-p[file]\t\t--profile[=file]
\t-P\t\t\t--posix
\t-r\t\t\t--re-interval
\t-s\t\t\t--no-optimize
\t-S\t\t\t--sandbox
\t-t\t\t\t--lint-old
\t-V\t\t\t--version

To report bugs, use the `gawkbug' program.
For full instructions, see the node `Bugs' in `gawk.info'
which is section `Reporting Problems and Bugs' in the
printed version.  This same information may be found at
https://www.gnu.org/software/gawk/manual/html_node/Bugs.html.
PLEASE do NOT try to report bugs by posting in comp.lang.awk,
or by using a web forum such as Stack Overflow.

Source code for gawk formal releases may be obtained from
https://ftp.gnu.org/gnu/gawk/.

Source code for gawk beta releases may be obtained from
https://www.skeeve.com/gawk/.

Alpha and beta releases have a version number >= 60 or that end in a letter.

gawk is a pattern scanning and processing language.
By default it reads standard input and writes standard output.

Examples:
\tawk '{ sum += $1 }; END { print sum }' file
\tawk -F: '{ print $1 }' /etc/passwd
";

/// The built-in functions, by the names the language gives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Builtin {
    Length,
    Substr,
    Index,
    Split,
    Sub,
    Gsub,
    Gensub,
    Match,
    Sprintf,
    Sin,
    Cos,
    Atan2,
    Exp,
    Log,
    Sqrt,
    Int,
    Rand,
    Srand,
    Tolower,
    Toupper,
    System,
    Close,
    Fflush,
    Asort,
    Asorti,
    Patsplit,
    Strftime,
    Systime,
    Mktime,
    Strtonum,
    And,
    Or,
    Xor,
    Lshift,
    Rshift,
    Compl,
    Typeof,
    Isarray,
}

impl Builtin {
    /// The built-in function called `name`, if there is one.
    pub(crate) fn named(name: &str) -> Option<Builtin> {
        use Builtin::*;
        Some(match name {
            "length" => Length,
            "substr" => Substr,
            "index" => Index,
            "split" => Split,
            "sub" => Sub,
            "gsub" => Gsub,
            "gensub" => Gensub,
            "match" => Match,
            "sprintf" => Sprintf,
            "sin" => Sin,
            "cos" => Cos,
            "atan2" => Atan2,
            "exp" => Exp,
            "log" => Log,
            "sqrt" => Sqrt,
            "int" => Int,
            "rand" => Rand,
            "srand" => Srand,
            "tolower" => Tolower,
            "toupper" => Toupper,
            "system" => System,
            "close" => Close,
            "fflush" => Fflush,
            "asort" => Asort,
            "asorti" => Asorti,
            "patsplit" => Patsplit,
            "strftime" => Strftime,
            "systime" => Systime,
            "mktime" => Mktime,
            "strtonum" => Strtonum,
            "and" => And,
            "or" => Or,
            "xor" => Xor,
            "lshift" => Lshift,
            "rshift" => Rshift,
            "compl" => Compl,
            "typeof" => Typeof,
            "isarray" => Isarray,
            _ => return None,
        })
    }
}

/// A standard stream whose descriptor is not open: every read
/// and write fails `EBADF`, as reading gawk's `stdin` does after
/// `0<&-` (#36) and writing its `stdout` or `stderr` does after
/// `1>&-` or `2>&-` (#18). A flush alone succeeds, as gawk's
/// `fflush` of a stream with nothing buffered does: only bytes
/// meeting the stream fail.
#[cfg(unix)]
struct ClosedFd;

#[cfg(unix)]
impl Read for ClosedFd {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from_raw_os_error(libc::EBADF))
    }
}

#[cfg(unix)]
impl Write for ClosedFd {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from_raw_os_error(libc::EBADF))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub struct Awk {
    args: Vec<CommandArg>,
}

impl ParseArgs for Awk {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - pattern scanning and processing language\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

impl<SE: ShellExtensions> brush_core::builtins::Builtin<SE> for Awk {
    type Error = brush_core::Error;

    /// Runs awk in the shell. @param context: the call.
    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        // Raw bytes stay as stand-ins: the interpreter carries them.
        let args: Vec<String> = self.args.iter().map(ToString::to_string).collect();
        // Standard input whose descriptor is closed (`0<&-`)
        // still stands as awk's stream, and reading it fails
        // `EBADF` where the read meets it, as gawk's does (#36):
        // the shell's own reader for a missing descriptor fails
        // with no errno instead, so it is replaced here, at the
        // boundary, like the writers below. On Windows the
        // shell's reader stands.
        let stdin = || -> Box<dyn Read> {
            #[cfg(unix)]
            if context.try_fd(OpenFiles::STDIN_FD).is_none() {
                return Box::new(ClosedFd);
            }
            Box::new(context.stdin())
        };
        let path = |name: &str| context.shell.absolute_path(name);
        let device = |name: &str| crate::builtin_io::device(&context, name);
        let shell = &*context.shell;
        let env: Vec<(String, String)> = shell
            .env()
            .iter_exported()
            .filter_map(|(name, var)| match var.resolve_value(shell) {
                ShellValue::String(value) => Some((name.clone(), value)),
                _ => None,
            })
            .collect();
        // @param command: its text. @param input: its standard input. @param capture: whether awk reads its output.
        let exec = |command: &str, input: Option<Vec<u8>>, capture: bool| {
            let stdout = if capture { None } else { context.try_fd(OpenFiles::STDOUT_FD) };
            crate::popen::run(&context, command, input, stdout)
        };
        // @param command: its text.
        let spawn = |command: &str| {
            let child = crate::popen::spawn(&context, command)?;
            Ok(run::PipeChild {
                writer: Box::new(child.writer),
                wait: Box::new(move || child.join.join().unwrap_or_else(|_| Err("the command's thread stopped".into()))),
            })
        };
        let tz = shell.env_str("TZ").map(std::borrow::Cow::into_owned);
        let shell_io = ShellIo { stdin: &stdin, path: &path, device: &device, env, exec: &exec, spawn: &spawn, tz };
        let out: Box<dyn Write> = Box::new(context.stdout());
        let err: Box<dyn Write> = Box::new(context.stderr());
        // A standard stream whose descriptor is closed (`1>&-`,
        // `2>&-`) still stands as awk's stream, and writing it
        // fails `EBADF` where the write meets it, as gawk's
        // does (#18). The shell's own writer for a missing
        // descriptor fails with no errno instead, so it is
        // replaced here, at the boundary, not mapped by its
        // text later. On Windows the shell's writer stands.
        #[cfg(unix)]
        let out: Box<dyn Write> = if context.try_fd(OpenFiles::STDOUT_FD).is_none() { Box::new(ClosedFd) } else { out };
        #[cfg(unix)]
        let err: Box<dyn Write> = if context.try_fd(OpenFiles::STDERR_FD).is_none() { Box::new(ClosedFd) } else { err };
        let status = awk_main(&args, shell_io, out, err);
        Ok(ExecutionResult::new(status))
    }
}

/// What `awk` gets from the shell, before the program's places are known.
struct ShellIo<'h> {
    stdin: &'h dyn Fn() -> Box<dyn Read>,
    path: &'h dyn Fn(&str) -> PathBuf,
    device: &'h dyn Fn(&str) -> Option<OpenFile>,
    env: Vec<(String, String)>,
    exec: &'h run::Exec<'h>,
    spawn: &'h run::Spawn<'h>,
    tz: Option<String>,
}

/// Where a piece of program text came from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Origin {
    /// The program operand or `-e`.
    CmdLine,
    /// `-f`, `-E` or `-i`, by the name given.
    File(String),
}

/// A piece of the program text, as the command line gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Text(String),
    /// `-f` or `-E`.
    File(String),
    /// `-i`: read, but not the main program.
    Include(String),
}

/// A `-F` or `-v`, applied in command-line order once the program is read.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Preassign {
    Fs(String),
    Var(String),
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Cmd {
    Help,
    Version,
    Run(Options),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    pieces: Vec<Piece>,
    preassigns: Vec<Preassign>,
    csv: bool,
    /// `-l` libraries: lajush cannot load them.
    loads: Vec<String>,
    /// The operands after the program: files and assignments.
    operands: Vec<String>,
}

/// Whether an option takes an argument.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arg {
    No,
    /// In the next argument when not attached.
    Required,
    /// Only attached (`-d[file]`, `--lint[=x]`).
    Optional,
}

/// gawk's long options and the short option each stands for.
const LONG: &[(&str, Arg, char)] = &[
    ("assign", Arg::Required, 'v'),
    ("bignum", Arg::No, 'M'),
    ("characters-as-bytes", Arg::No, 'b'),
    ("copyright", Arg::No, 'C'),
    ("csv", Arg::No, 'k'),
    ("debug", Arg::Optional, 'D'),
    ("dump-variables", Arg::Optional, 'd'),
    ("exec", Arg::Required, 'E'),
    ("field-separator", Arg::Required, 'F'),
    ("file", Arg::Required, 'f'),
    ("gen-pot", Arg::No, 'g'),
    ("help", Arg::No, 'h'),
    ("include", Arg::Required, 'i'),
    ("lint", Arg::Optional, 'L'),
    ("lint-old", Arg::No, 't'),
    ("load", Arg::Required, 'l'),
    ("no-optimize", Arg::No, 's'),
    ("non-decimal-data", Arg::No, 'n'),
    ("optimize", Arg::No, 'O'),
    ("posix", Arg::No, 'P'),
    ("pretty-print", Arg::Optional, 'o'),
    ("profile", Arg::Optional, 'p'),
    ("re-interval", Arg::No, 'r'),
    ("sandbox", Arg::No, 'S'),
    ("source", Arg::Required, 'e'),
    ("trace", Arg::No, 'I'),
    ("traditional", Arg::No, 'c'),
    ("use-lc-numeric", Arg::No, 'N'),
    ("version", Arg::No, 'V'),
];

/// How a short option takes its argument; `None` for one gawk lacks.
fn short_arg(c: char) -> Option<Arg> {
    Some(match c {
        'F' | 'f' | 'v' | 'e' | 'E' | 'i' | 'l' | 'W' => Arg::Required,
        'd' | 'D' | 'L' | 'o' | 'p' => Arg::Optional,
        'b' | 'c' | 'C' | 'g' | 'h' | 'I' | 'k' | 'M' | 'n' | 'N' | 'O' | 'P' | 'r' | 's' | 'S' | 't' | 'V' => Arg::No,
        _ => return None,
    })
}

/// The long option `name` stands for: an exact name, else the only one it
/// begins.
fn long_option(name: &str) -> Option<(Arg, char)> {
    if let Some(&(_, arg, c)) = LONG.iter().find(|(n, _, _)| *n == name) {
        return Some((arg, c));
    }
    let mut found = LONG.iter().filter(|(n, _, _)| n.starts_with(name));
    match (found.next(), found.next()) {
        (Some(&(_, arg, c)), None) if !name.is_empty() => Some((arg, c)),
        _ => None,
    }
}

/// Why the command line cannot run: gawk shows its usage text.
#[derive(Debug, PartialEq, Eq)]
enum Usage {
    /// The usage text alone.
    Plain,
    /// A `-v` without `=`: its message, a blank line, then the usage.
    BadAssign(String),
    /// An option without its argument: getopt's message (after `awk: `),
    /// then the usage.
    Missing(String),
}

/// gawk's getopt complaint about an option missing its argument: it names
/// the short option even when the long one was given.
fn missing(c: char) -> Usage {
    Usage::Missing(format!("option requires an argument -- {c}"))
}

/// Reads the command line as gawk does: options up to the first operand,
/// then the program text (if no `-f`, `-e` or `-E` gave it) and operands.
fn parse_args(args: &[String]) -> Result<Cmd, Usage> {
    let mut o = Options::default();
    let mut i = 0;
    let mut help = false;
    let mut version = false;
    // Applies one option; returns whether option processing stops.
    let mut apply = |c: char, value: Option<String>, o: &mut Options| -> Result<bool, Usage> {
        let value_text = value.unwrap_or_default();
        match c {
            'F' => o.preassigns.push(Preassign::Fs(value_text)),
            'v' => {
                if !value_text.contains('=') {
                    return Err(Usage::BadAssign(value_text));
                }
                o.preassigns.push(Preassign::Var(value_text));
            }
            'f' => o.pieces.push(Piece::File(value_text)),
            'E' => {
                o.pieces.push(Piece::File(value_text));
                return Ok(true);
            }
            'e' => o.pieces.push(Piece::Text(value_text)),
            'i' => o.pieces.push(Piece::Include(value_text)),
            'l' => o.loads.push(value_text),
            'k' => o.csv = true,
            'h' => help = true,
            'V' | 'C' => version = true,
            _ => {}
        }
        Ok(false)
    };
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if let Some(long) = a.strip_prefix("--") {
            let (name, attached) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (long, None),
            };
            let Some((arg, c)) = long_option(name) else {
                return Err(Usage::Plain);
            };
            let value = match (arg, attached) {
                (Arg::No, Some(_)) => return Err(Usage::Plain),
                (Arg::Required, None) => {
                    i += 1;
                    Some(args.get(i).ok_or_else(|| missing(c))?.clone())
                }
                (_, v) => v,
            };
            i += 1;
            if apply(c, value, &mut o)? {
                break;
            }
            continue;
        }
        if a.len() < 2 || !a.starts_with('-') {
            break;
        }
        let chars: Vec<char> = a.chars().skip(1).collect();
        let mut stop = false;
        let mut k = 0;
        while k < chars.len() {
            let c = chars[k];
            let arg = short_arg(c).ok_or(Usage::Plain)?;
            let rest: String = chars[k + 1..].iter().collect();
            let value = match arg {
                Arg::No => {
                    k += 1;
                    None
                }
                Arg::Optional => {
                    k = chars.len();
                    (!rest.is_empty()).then_some(rest)
                }
                Arg::Required => {
                    k = chars.len();
                    if rest.is_empty() {
                        i += 1;
                        Some(args.get(i).ok_or_else(|| missing(c))?.clone())
                    } else {
                        Some(rest)
                    }
                }
            };
            if c == 'W' {
                // `-W name[=value]` is `--name[=value]`.
                let w = value.unwrap_or_default();
                let (name, attached) = match w.split_once('=') {
                    Some((n, v)) => (n.to_string(), Some(v.to_string())),
                    None => (w, None),
                };
                let (warg, wc) = long_option(&name).ok_or(Usage::Plain)?;
                let value = match (warg, attached) {
                    (Arg::No, Some(_)) => return Err(Usage::Plain),
                    (Arg::Required, None) => {
                        i += 1;
                        Some(args.get(i).ok_or_else(|| missing(wc))?.clone())
                    }
                    (_, v) => v,
                };
                stop |= apply(wc, value, &mut o)?;
            } else {
                stop |= apply(c, value, &mut o)?;
            }
        }
        i += 1;
        if stop {
            break;
        }
    }
    if help {
        return Ok(Cmd::Help);
    }
    if version {
        return Ok(Cmd::Version);
    }
    let has_program = o.pieces.iter().any(|p| !matches!(p, Piece::Include(_)));
    if !has_program {
        let Some(text) = args.get(i) else {
            return Err(Usage::Plain);
        };
        o.pieces.push(Piece::Text(text.clone()));
        i += 1;
    }
    o.operands = args[i.min(args.len())..].to_vec();
    Ok(Cmd::Run(o))
}

/// The program text, joined from its pieces with newlines, and where each
/// piece starts (in characters, as the lexer counts).
struct Sources {
    pieces: Vec<(Origin, usize, Vec<char>)>,
    text: String,
}

impl Sources {
    fn new(read: Vec<(Origin, String)>) -> Sources {
        let mut pieces = Vec::new();
        let mut text = String::new();
        let mut at = 0;
        for (n, (origin, body)) in read.into_iter().enumerate() {
            if n > 0 {
                text.push('\n');
                at += 1;
            }
            let chars: Vec<char> = body.chars().collect();
            let len = chars.len();
            text.push_str(&body);
            pieces.push((origin, at, chars));
            at += len;
        }
        Sources { pieces, text }
    }

    /// The place (`cmd. line:N` or `file:N`), the line's text and the
    /// column of character `at`.
    fn locate(&self, at: usize) -> (String, String, usize) {
        let Some((origin, start, chars)) = self.pieces.iter().rev().find(|(_, start, _)| *start <= at).or(self.pieces.first()) else {
            return ("cmd. line:1".into(), String::new(), 0);
        };
        let off = at.saturating_sub(*start).min(chars.len());
        let line = chars[..off].iter().filter(|c| **c == '\n').count() + 1;
        let begin = chars[..off].iter().rposition(|c| *c == '\n').map_or(0, |p| p + 1);
        let end = chars[off..].iter().position(|c| *c == '\n').map_or(chars.len(), |p| off + p);
        let name = match origin {
            Origin::CmdLine => "cmd. line",
            Origin::File(f) => f.as_str(),
        };
        (format!("{name}:{line}"), chars[begin..end].iter().collect(), off - begin)
    }

    fn place(&self, at: usize) -> String {
        self.locate(at).0
    }
}

/// Runs `awk` with `args`; returns the status.
fn awk_main(args: &[String], io: ShellIo<'_>, mut out: Box<dyn Write>, mut err: Box<dyn Write>) -> u8 {
    let o = match parse_args(args) {
        Ok(Cmd::Help) => {
            let _ = out.write_all(USAGE.as_bytes());
            let _ = out.flush();
            return 0;
        }
        Ok(Cmd::Version) => {
            let _ = writeln!(out, "awk (lajush) {}", env!("CARGO_PKG_VERSION"));
            let _ = out.flush();
            return 0;
        }
        Ok(Cmd::Run(o)) => o,
        Err(Usage::Plain) => {
            let _ = err.write_all(USAGE.as_bytes());
            return EXIT_FAILURE;
        }
        Err(Usage::Missing(text)) => {
            let _ = write!(err, "awk: {text}\n{USAGE}");
            return EXIT_FAILURE;
        }
        Err(Usage::BadAssign(text)) => {
            let _ = write!(err, "awk: `{text}' argument to `-v' not in `var=value' form\n\n{USAGE}");
            return EXIT_FAILURE;
        }
    };
    if let Some(lib) = o.loads.first() {
        let _ = writeln!(err, "awk: fatal: cannot load extension `{lib}': lajush has no gawk extensions");
        return EXIT_FATAL;
    }
    let mut read = Vec::new();
    for piece in &o.pieces {
        match piece {
            Piece::Text(t) => read.push((Origin::CmdLine, t.clone())),
            Piece::File(name) | Piece::Include(name) => {
                let bytes = if name == "-" || name == "/dev/stdin" {
                    let mut b = Vec::new();
                    (io.stdin)().read_to_end(&mut b).map(|_| b)
                } else if let Some(mut file) = (io.device)(name) {
                    let mut b = Vec::new();
                    file.read_to_end(&mut b).map(|_| b)
                } else {
                    let first = std::fs::read((io.path)(name));
                    match first {
                        Err(e) if matches!(piece, Piece::Include(_)) && !name.ends_with(".awk") => {
                            std::fs::read((io.path)(&format!("{name}.awk"))).map_err(|_| e)
                        }
                        r => r,
                    }
                };
                match bytes {
                    Ok(b) => read.push((Origin::File(name.clone()), rawbytes::decode(&b))),
                    Err(e) => {
                        let _ = writeln!(err, "awk: fatal: cannot open source file `{name}' for reading: {}", os_error_text(&e));
                        return EXIT_FATAL;
                    }
                }
            }
        }
    }
    let sources = Sources::new(read);
    let prog = match parse::parse(&sources.text) {
        Ok(p) => p,
        Err(ParseError::Syntax { at, message }) => {
            let (place, line, col) = sources.locate(at);
            let _ = writeln!(err, "awk: {place}: {line}\nawk: {place}: {}^ {message}", " ".repeat(col));
            return EXIT_FAILURE;
        }
        Err(ParseError::Error { at, message }) => {
            let _ = writeln!(err, "awk: {}: error: {message}", sources.place(at));
            return EXIT_FAILURE;
        }
        Err(ParseError::Fatal { at, message }) => {
            let _ = writeln!(err, "awk: {}: fatal: {message}", sources.place(at));
            return EXIT_FATAL;
        }
    };
    // Parse warnings go out in order, text unchanged; one that
    // itself fails to write leaves standard error's indicator
    // standing in the interpreter, as a warning in the program
    // would.
    let mut diagnostic_failed = false;
    for (at, message) in &prog.warnings {
        let written = writeln!(err, "awk: {}: {message}", sources.place(*at)).and_then(|()| err.flush());
        if written.is_err() {
            diagnostic_failed = true;
        }
    }
    let place = |at: usize| sources.place(at);
    let host =
        Host { stdin: io.stdin, path: io.path, device: io.device, env: io.env, exec: io.exec, spawn: io.spawn, place: &place, tz: io.tz };
    let mut interp = Interp::new(&prog, &host, out, err, o.csv);
    if diagnostic_failed {
        interp.note_diagnostic_failure();
    }
    let mut argv = vec!["awk".to_string()];
    argv.extend(o.operands.iter().cloned());
    interp.set_args(&argv);
    let mut result = Ok(());
    for pre in &o.preassigns {
        let r = match pre {
            Preassign::Fs(fs) => interp.assign_text("FS", fs),
            Preassign::Var(text) => match run::assignment(text) {
                Some((name, value)) => interp.assign_text(name, value),
                None => {
                    let name = text.split_once('=').map_or(text.as_str(), |(n, _)| n);
                    Err(Jump::Fatal(format!("`{name}' is not a legal variable name")))
                }
            },
        };
        if let Err(Jump::Fatal(m)) = r {
            result = Err(m);
            break;
        }
    }
    if result.is_ok() {
        result = interp.run();
    }
    match result {
        Ok(()) => (interp.exit_code & 0xff) as u8,
        Err(message) => {
            let prefix = interp.fatal_prefix();
            let _ = writeln!(interp.err(), "{prefix}fatal: {message}");
            // gawk's exit flushes and closes what the program opened.
            let _ = interp.finish();
            EXIT_FATAL
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn opts(list: &[&str]) -> Options {
        match parse_args(&args(list)) {
            Ok(Cmd::Run(o)) => o,
            other => panic!("{list:?} gave {other:?}"),
        }
    }

    #[test]
    fn the_first_operand_is_the_program() {
        let o = opts(&["-F:", "-v", "x=1", "{print}", "a", "b=2"]);
        assert_eq!(o.pieces, vec![Piece::Text("{print}".into())]);
        assert_eq!(o.preassigns, vec![Preassign::Fs(":".into()), Preassign::Var("x=1".into())]);
        assert_eq!(o.operands, args(&["a", "b=2"]));
    }

    #[test]
    fn options_stop_at_the_first_operand_and_after_double_dash() {
        let o = opts(&["--", "-v", "x"]);
        assert_eq!(o.pieces, vec![Piece::Text("-v".into())]);
        assert_eq!(o.operands, args(&["x"]));
        let o = opts(&["{print}", "-F", ","]);
        assert_eq!(o.operands, args(&["-F", ","]));
    }

    #[test]
    fn program_files_and_texts_keep_their_order() {
        let o = opts(&["-f", "a.awk", "-e", "BEGIN{}", "--file=b.awk", "x"]);
        assert_eq!(o.pieces, vec![Piece::File("a.awk".into()), Piece::Text("BEGIN{}".into()), Piece::File("b.awk".into())]);
        assert_eq!(o.operands, args(&["x"]));
    }

    #[test]
    fn an_include_is_not_the_program() {
        let o = opts(&["-i", "lib", "BEGIN{}"]);
        assert_eq!(o.pieces, vec![Piece::Include("lib".into()), Piece::Text("BEGIN{}".into())]);
    }

    #[test]
    fn exec_stops_option_processing() {
        let o = opts(&["-E", "p.awk", "-v", "x=1"]);
        assert_eq!(o.pieces, vec![Piece::File("p.awk".into())]);
        assert_eq!(o.operands, args(&["-v", "x=1"]));
    }

    #[test]
    fn long_options_take_unique_prefixes_and_w_forms() {
        let o = opts(&["--field-sep", ",", "--cs", "-W", "assign=y=2", "{}"]);
        assert_eq!(o.preassigns, vec![Preassign::Fs(",".into()), Preassign::Var("y=2".into())]);
        assert!(o.csv);
        // `--lint` is exact even though `--lint-old` begins with it.
        assert!(matches!(parse_args(&args(&["--lint", "{}"])), Ok(Cmd::Run(_))));
        // `--p` begins `posix`, `pretty-print` and `profile`.
        assert_eq!(parse_args(&args(&["--p", "{}"])), Err(Usage::Plain));
    }

    #[test]
    fn bundled_short_options() {
        let o = opts(&["-kF,", "{}"]);
        assert!(o.csv);
        assert_eq!(o.preassigns, vec![Preassign::Fs(",".into())]);
    }

    #[test]
    fn usage_errors() {
        assert_eq!(parse_args(&args(&[])), Err(Usage::Plain));
        assert_eq!(parse_args(&args(&["--nosuch", "{}"])), Err(Usage::Plain));
        assert_eq!(parse_args(&args(&["-q", "{}"])), Err(Usage::Plain));
        assert_eq!(parse_args(&args(&["-f"])), Err(Usage::Missing("option requires an argument -- f".into())));
        assert_eq!(parse_args(&args(&["--fil"])), Err(Usage::Missing("option requires an argument -- f".into())));
        assert_eq!(parse_args(&args(&["-v", "bad", "{}"])), Err(Usage::BadAssign("bad".into())));
        assert_eq!(parse_args(&args(&["-h"])), Ok(Cmd::Help));
        assert_eq!(parse_args(&args(&["--version"])), Ok(Cmd::Version));
    }

    #[test]
    fn places_count_lines_per_piece() {
        let s = Sources::new(vec![(Origin::File("p.awk".into()), "a\nbc".into()), (Origin::CmdLine, "x\ny z".into())]);
        assert_eq!(s.text, "a\nbc\nx\ny z");
        assert_eq!(s.locate(0), ("p.awk:1".into(), "a".into(), 0));
        assert_eq!(s.locate(3), ("p.awk:2".into(), "bc".into(), 1));
        assert_eq!(s.locate(7), ("cmd. line:2".into(), "y z".into(), 0));
        // The end of the text is the end of the last line.
        assert_eq!(s.locate(10), ("cmd. line:2".into(), "y z".into(), 3));
    }
}
