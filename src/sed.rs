//! `sed`: GNU sed 4.10's stream editor, run in process.
//!
//! A port of GNU sed's `compile.c` and `execute.c`. The script is read with
//! GNU's cursor rules, so errors name the same `char N`; commands run with
//! GNU's range states, append queue and missing-newline handling, in a
//! UTF-8 locale. Regular expressions are read by
//! [`gnu_regex::parse_sed`]; a match is POSIX's leftmost-longest: the
//! leftmost start from a fast search, then the longest match there (and its
//! groups) from an anchored search that reports every match. A pattern
//! with a back-reference runs on [`crate::backtrack`] instead.
//!
//! The `e` command and the `s///e` flag run their command in a new lajush
//! shell in this process, as GNU's `popen` runs `/bin/sh`: it sees only the
//! exported variables and the working directory, reads nothing, and its
//! errors go to `sed`'s. `--debug` prints GNU's annotations (`debug.c`).

use crate::builtin_io::{BROKEN_PIPE_STATUS, CHUNK, describe, device, move_over, os_error_text, remove};
use crate::gnu_regex::{self, Syntax};
use crate::posix_match::Regex;
use crate::stop::{Unfinished, Watched};
use crate::utf8;
use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::OpenFile;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// GNU sed's exit statuses.
const EXIT_BAD_USAGE: u8 = 1;
const EXIT_BAD_INPUT: u8 = 2;
const EXIT_PANIC: u8 = 4;

/// Case conversions in a replacement (GNU's `replacement_types`).
const REPL_UPPERCASE: u8 = 1;
const REPL_LOWERCASE: u8 = 2;
const REPL_UPPERCASE_FIRST: u8 = 4;
const REPL_LOWERCASE_FIRST: u8 = 8;
const REPL_MODIFIERS: u8 = REPL_UPPERCASE_FIRST | REPL_LOWERCASE_FIRST;

const USAGE: &str = "Usage: sed [OPTION]... {script-only-if-no-other-script} [input-file]...

  -n, --quiet, --silent
                 suppress automatic printing of pattern space
      --debug
                 annotate program execution
  -e script, --expression=script
                 add the script to the commands to be executed
  -f script-file, --file=script-file
                 add the contents of script-file to the commands to be executed
  --follow-symlinks
                 follow symlinks when processing in place
  -i[SUFFIX], --in-place[=SUFFIX]
                 edit files in place (makes backup if SUFFIX supplied)
  -l N, --line-length=N
                 specify the desired line-wrap length for the 'l' command
  --posix
                 disable all GNU extensions.
  -E, -r, --regexp-extended
                 use extended regular expressions in the script
                 (for portability use POSIX -E).
  -s, --separate
                 consider files as separate rather than as a single,
                 continuous long stream.
      --sandbox
                 operate in sandbox mode (disable e/r/w commands).
  -u, --unbuffered
                 load minimal amounts of data from the input files and flush
                 the output buffers more often
  -z, --null-data
                 separate lines by NUL characters
      --help     display this help and exit
      --version  output version information and exit

If no -e, --expression, -f, or --file option is given, then the first
non-option argument is taken as the sed script to interpret.  All
remaining arguments are names of input files; if no input files are
specified, then the standard input is read.

";

pub struct Sed {
    args: Vec<CommandArg>,
}

impl ParseArgs for Sed {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - stream editor for filtering and transforming text\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

impl<SE: ShellExtensions> Builtin<SE> for Sed {
    type Error = brush_core::Error;

    /// Runs sed in the shell. @param context: the call.
    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let args = crate::builtin_io::arg_texts(&self.args);
        let stdin = || Box::new(context.stdin()) as Box<dyn Read>;
        let path = |name: &str| context.shell.absolute_path(name);
        let device = |name: &str| device(&context, name);
        let env = |name: &str| context.shell.env_str(name).map(std::borrow::Cow::into_owned);
        // @param command: its text.
        let exec = |command: &[u8]| crate::popen::run_command(&context, command);
        let host = Host { stdin: &stdin, path: &path, device: &device, env: &env, exec: &exec };
        let status = sed_main(&args, &host, Box::new(context.stdout()), Box::new(context.stderr()));
        Ok(ExecutionResult::new(status))
    }
}

/// What `sed` needs from the shell.
struct Host<'h> {
    stdin: &'h dyn Fn() -> Box<dyn Read>,
    path: &'h dyn Fn(&str) -> PathBuf,
    /// The open file a device name such as `/dev/null` stands for: see
    /// [`device`].
    device: &'h dyn Fn(&str) -> Option<OpenFile>,
    env: &'h dyn Fn(&str) -> Option<String>,
    /// Runs a command for `e`; returns its output.
    exec: &'h RunCommand<'h>,
}

/// How `e` runs a command: its text in, its standard output back.
type RunCommand<'h> = dyn Fn(&[u8]) -> Result<Vec<u8>, String> + 'h;

/// Why a run stops early: the status, and what to say (after `sed: `).
struct Exit {
    status: u8,
    message: Option<String>,
    /// Followed by the usage text.
    usage: bool,
}

impl Exit {
    /// GNU's `panic`: a fatal error.
    fn panic(message: impl Into<String>) -> Exit {
        Exit { status: EXIT_PANIC, message: Some(message.into()), usage: false }
    }
}

type Res<T> = Result<T, Exit>;

/// GNU's `posixicity`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Posix {
    /// The default: GNU extensions on.
    Extended,
    /// `POSIXLY_CORRECT` is set.
    Correct,
    /// `--posix`.
    Basic,
}

/// The command-line settings.
struct Settings {
    quiet: bool,
    extended: bool,
    /// The line separator: newline, or NUL with `-z`.
    delim: u8,
    separate: bool,
    /// `-i`'s backup name pattern, `*` standing for the file name; `*`
    /// alone for no backup.
    in_place: Option<String>,
    line_len: i64,
    posix: Posix,
    sandbox: bool,
    unbuffered: bool,
    follow_symlinks: bool,
    debug: bool,
}

/// Runs `sed` with `args`; returns the status.
fn sed_main(args: &[String], host: &Host<'_>, stdout: Box<dyn Write>, stderr: Box<dyn Write>) -> u8 {
    let mut sed = Editor::new(host, stdout, stderr);
    let result = sed.main(args);
    sed.finish(result)
}

/// The scanner for `sed`'s options, as glibc's `getopt_long` reads them.
struct GetOpt<'a> {
    args: &'a [String],
    next: usize,
    /// In a cluster of short options: the argument and the byte offset.
    cluster: Option<(usize, usize)>,
    operands: Vec<String>,
    /// `POSIXLY_CORRECT`: options end at the first operand.
    in_order: bool,
    done: bool,
}

/// Long options: name, argument (0 none, 1 required, 2 optional), code.
const LONG_OPTIONS: &[(&str, u8, char)] = &[
    ("binary", 0, 'b'),
    ("regexp-extended", 0, 'r'),
    ("debug", 0, 'D'),
    ("expression", 1, 'e'),
    ("file", 1, 'f'),
    ("in-place", 2, 'i'),
    ("line-length", 1, 'l'),
    ("null-data", 0, 'z'),
    ("zero-terminated", 0, 'z'),
    ("quiet", 0, 'n'),
    ("posix", 0, 'p'),
    ("silent", 0, 'n'),
    ("sandbox", 0, 'S'),
    ("separate", 0, 's'),
    ("unbuffered", 0, 'u'),
    ("version", 0, 'v'),
    ("help", 0, 'h'),
    ("follow-symlinks", 0, 'F'),
];

/// Short options and their arguments (GNU's `bsnrzuEe:f:l:i::V:`).
fn short_option(c: char) -> Option<u8> {
    match c {
        'b' | 's' | 'n' | 'r' | 'z' | 'u' | 'E' => Some(0),
        'e' | 'f' | 'l' | 'V' => Some(1),
        'i' => Some(2),
        _ => None,
    }
}

impl GetOpt<'_> {
    /// The next option and its argument, or the error to report before the
    /// usage text; `None` when the options end.
    fn next_option(&mut self) -> Option<Result<(char, Option<String>), String>> {
        loop {
            if let Some((index, offset)) = self.cluster {
                let arg = &self.args[index];
                let c = arg[offset..].chars().next().unwrap_or_default();
                let after = offset + c.len_utf8();
                let rest = &arg[after..];
                self.cluster = if rest.is_empty() { None } else { Some((index, after)) };
                return Some(match short_option(c) {
                    None => Err(format!("invalid option -- '{c}'")),
                    Some(0) => Ok((c, None)),
                    Some(1) if !rest.is_empty() => {
                        self.cluster = None;
                        Ok((c, Some(rest.to_owned())))
                    }
                    Some(1) => match self.args.get(self.next) {
                        Some(value) => {
                            self.next += 1;
                            Ok((c, Some(value.clone())))
                        }
                        None => Err(format!("option requires an argument -- '{c}'")),
                    },
                    Some(_) => {
                        self.cluster = None;
                        Ok((c, (!rest.is_empty()).then(|| rest.to_owned())))
                    }
                });
            }
            if self.done || self.next >= self.args.len() {
                return None;
            }
            let arg = &self.args[self.next];
            self.next += 1;
            if arg == "--" {
                self.done = true;
                self.operands.extend(self.args[self.next..].iter().cloned());
                self.next = self.args.len();
                return None;
            }
            if let Some(long) = arg.strip_prefix("--") {
                return Some(self.long_option(long));
            }
            if arg.len() > 1 && arg.starts_with('-') {
                self.cluster = Some((self.next - 1, 1));
                continue;
            }
            self.operands.push(arg.clone());
            if self.in_order {
                self.done = true;
                self.operands.extend(self.args[self.next..].iter().cloned());
                self.next = self.args.len();
                return None;
            }
        }
    }

    fn long_option(&mut self, text: &str) -> Result<(char, Option<String>), String> {
        let (name, value) = match text.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (text, None),
        };
        let index = match LONG_OPTIONS.iter().position(|o| o.0 == name) {
            Some(i) => i,
            None => {
                let found: Vec<usize> = (0..LONG_OPTIONS.len()).filter(|&i| LONG_OPTIONS[i].0.starts_with(name)).collect();
                let Some(&first) = found.first() else {
                    return Err(format!("unrecognized option '--{text}'"));
                };
                let (_, has, code) = LONG_OPTIONS[first];
                let ambiguous: Vec<usize> =
                    found.iter().copied().filter(|&i| i == first || LONG_OPTIONS[i].1 != has || LONG_OPTIONS[i].2 != code).collect();
                if ambiguous.len() > 1 {
                    let list: String = ambiguous.iter().map(|&i| format!(" '--{}'", LONG_OPTIONS[i].0)).collect();
                    return Err(format!("option '--{text}' is ambiguous; possibilities:{list}"));
                }
                first
            }
        };
        let (long, has, code) = LONG_OPTIONS[index];
        match has {
            0 if value.is_some() => Err(format!("option '--{long}' doesn't allow an argument")),
            0 => Ok((code, None)),
            1 => match value {
                Some(v) => Ok((code, Some(v))),
                None => match self.args.get(self.next) {
                    Some(v) => {
                        self.next += 1;
                        Ok((code, Some(v.clone())))
                    }
                    None => Err(format!("option '--{long}' requires an argument")),
                },
            },
            _ => Ok((code, value)),
        }
    }
}

/// C's `strtoimax` on `text` in base 10, saturating; 0 with no digits.
fn strtoimax(text: &str) -> i64 {
    let t = text.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (negative, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let mut n: i64 = 0;
    for b in digits.bytes().take_while(u8::is_ascii_digit) {
        let d = i64::from(b - b'0');
        n = if negative { n.saturating_mul(10).saturating_sub(d) } else { n.saturating_mul(10).saturating_add(d) };
    }
    n
}

/// Where the script is read from: one `-e` (or the script operand), or one
/// `-f` file.
struct Source<'t> {
    text: &'t [u8],
    cur: usize,
    /// Lines read, for a file (counted from 1).
    line: i64,
    file: Option<String>,
    /// Which `-e`, counted from 1.
    expr: usize,
}

impl Source<'_> {
    fn inchar(&mut self) -> Option<u8> {
        let c = *self.text.get(self.cur)?;
        self.cur += 1;
        if c == b'\n' {
            self.line += 1;
        }
        Some(c)
    }

    fn savchar(&mut self, ch: Option<u8>) {
        let Some(c) = ch else { return };
        if c == b'\n' && self.line > 0 {
            self.line -= 1;
        }
        self.cur -= 1;
    }

    fn in_nonblank(&mut self) -> Option<u8> {
        loop {
            let c = self.inchar();
            if !matches!(c, Some(b' ' | b'\t')) {
                return c;
            }
        }
    }

    /// A number starting with `first`; the character after it is put back.
    fn in_integer(&mut self, first: Option<u8>) -> i64 {
        let mut n: i64 = 0;
        let mut ch = first;
        while let Some(c @ b'0'..=b'9') = ch {
            n = n.checked_mul(10).and_then(|n| n.checked_add(i64::from(c - b'0'))).unwrap_or(i64::MAX);
            ch = self.inchar();
        }
        self.savchar(ch);
        n
    }

    /// Where an error is, as GNU names it.
    fn position(&self) -> String {
        match &self.file {
            Some(name) => format!("file {name} line {}", self.line),
            None => format!("-e expression #{}, char {}", self.expr, self.cur),
        }
    }

    /// The position GNU gives once reading has ended: the same source, but
    /// `char 0` for an expression.
    fn final_position(&self) -> String {
        match &self.file {
            Some(name) => format!("file {name} line {}", self.line),
            None => format!("-e expression #{}, char 0", self.expr),
        }
    }

    fn error(&self, message: impl std::fmt::Display) -> Exit {
        Exit { status: EXIT_BAD_USAGE, message: Some(format!("{}: {message}", self.position())), usage: false }
    }
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c')
}

/// What text is being unescaped (GNU's `text_types`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextKind {
    /// Text of `a`, `i`, `c` and `y`.
    Buffer,
    /// The replacement of `s`.
    Replacement,
    Regex,
}

/// GNU's `normalize_text`: turns `\n`, `\t`, `\dNNN`, `\oNNN`, `\xHH`,
/// `\cX` and the like into the characters they stand for.
fn normalize_text(buf: &[u8], kind: TextKind, posix: Posix) -> Result<Vec<u8>, &'static str> {
    let mut q: Vec<u8> = Vec::with_capacity(buf.len());
    let mut p = 0;
    let mut bracket_state: i32 = 0;
    while p < buf.len() {
        if !buf[p].is_ascii() {
            // A whole multibyte character, or one byte that starts none.
            let (n, _) = utf8::step(&buf[p..]);
            q.extend_from_slice(&buf[p..p + n]);
            p += n;
            continue;
        }
        if buf[p] == b'\\' && p + 1 < buf.len() && bracket_state == 0 {
            p += 1;
            let simple = match buf[p] {
                b'a' => Some(0x07),
                b'f' => Some(0x0c),
                b'\n' | b'n' => Some(b'\n'),
                b'r' => Some(b'\r'),
                b't' => Some(b'\t'),
                b'v' => Some(0x0b),
                _ => None,
            };
            if let Some(c) = simple {
                q.push(c);
                p += 1;
                continue;
            }
            match buf[p] {
                letter @ (b'd' | b'x' | b'o') => {
                    let base = match letter {
                        b'd' => 10,
                        b'x' => 16,
                        _ => 8,
                    };
                    let (ch, next) = convert_number(buf, p, base);
                    if kind == TextKind::Replacement && (ch == b'&' || ch == b'\\') {
                        q.push(b'\\');
                    }
                    q.push(ch);
                    p = next;
                    continue;
                }
                b'c' => {
                    p += 1;
                    if p < buf.len() {
                        q.push(buf[p].to_ascii_uppercase() ^ 0x40);
                        if buf[p] == b'\\' {
                            p += 1;
                            if buf.get(p) != Some(&b'\\') {
                                return Err("recursive escaping after \\c not allowed");
                            }
                        }
                        p += 1;
                    } else if kind != TextKind::Buffer {
                        q.push(b'\\');
                    }
                    continue;
                }
                _ => {
                    if kind != TextKind::Buffer {
                        q.push(b'\\');
                    }
                }
            }
        } else if kind == TextKind::Regex && posix != Posix::Extended {
            match buf[p] {
                b'[' if bracket_state == 0 => bracket_state = -1,
                c @ (b':' | b'.' | b'=') if bracket_state == -1 && q.last() == Some(&b'[') => bracket_state = i32::from(c),
                b']' if bracket_state == -1 => bracket_state = 0,
                b']' if bracket_state != 0 => {
                    let n = q.len();
                    if n >= 2 && i32::from(q[n - 2]) != bracket_state && i32::from(q[n - 1]) == bracket_state {
                        bracket_state = -1;
                    }
                }
                _ => {}
            }
        }
        q.push(buf[p]);
        p += 1;
    }
    Ok(q)
}

/// GNU's `convert_number`: the digits after the letter at `at`, in `base`
/// (at most a byte's worth); the letter itself if none follow. Returns the
/// byte and where reading stopped.
fn convert_number(buf: &[u8], at: usize, base: u32) -> (u8, usize) {
    let mut n: u32 = 0;
    let mut max: u32 = 1;
    let mut p = at + 1;
    while p < buf.len() && max <= 255 {
        let Some(d) = char::from(buf[p]).to_digit(16) else { break };
        if d >= base {
            break;
        }
        n = n * base + d;
        p += 1;
        max *= base;
    }
    if p == at + 1 { (buf[at], p) } else { (n as u8, p) }
}

/// One piece of a replacement: literal text, then a group (if `id` is
/// set), under a case conversion.
struct Part {
    prefix: Vec<u8>,
    id: Option<usize>,
    kind: u8,
}

/// A compiled `s` command.
struct Subst {
    regex: Option<usize>,
    parts: Vec<Part>,
    max_id: usize,
    global: bool,
    /// Bit 1: `p` before `e`; bit 2: `p` after it.
    print: u8,
    eval: bool,
    numb: i64,
    outf: Option<Out>,
}

/// GNU's `setup_replacement`.
fn setup_replacement(text: &[u8], posix: Posix) -> Result<(Vec<Part>, usize), &'static str> {
    let base = normalize_text(text, TextKind::Replacement, posix)?;
    let mut parts = Vec::new();
    let (mut repl_type, mut save_type) = (0u8, 0u8);
    let mut max_id = 0;
    let mut start = 0;
    let mut p = 0;
    while p < base.len() {
        if base[p] == b'\\' {
            let mut part = Part { prefix: base[start..p].to_vec(), id: None, kind: repl_type };
            repl_type = save_type;
            p += 1;
            if p == base.len() {
                part.prefix.push(b'\\');
            } else if posix == Posix::Basic && !base[p].is_ascii_digit() {
                part.prefix.push(base[p]);
            } else {
                match base[p] {
                    d @ b'0'..=b'9' => {
                        let id = usize::from(d - b'0');
                        part.id = Some(id);
                        max_id = max_id.max(id);
                    }
                    b'L' => (repl_type, save_type) = (REPL_LOWERCASE, REPL_LOWERCASE),
                    b'U' => (repl_type, save_type) = (REPL_UPPERCASE, REPL_UPPERCASE),
                    b'E' => (repl_type, save_type) = (0, 0),
                    b'l' => {
                        save_type = repl_type;
                        repl_type |= REPL_LOWERCASE_FIRST;
                    }
                    b'u' => {
                        save_type = repl_type;
                        repl_type |= REPL_UPPERCASE_FIRST;
                    }
                    c => part.prefix.push(c),
                }
            }
            parts.push(part);
            start = p + 1;
        } else if base[p] == b'&' {
            parts.push(Part { prefix: base[start..p].to_vec(), id: Some(0), kind: repl_type });
            repl_type = save_type;
            start = p + 1;
        }
        p += 1;
    }
    if start < base.len() {
        parts.push(Part { prefix: base[start..].to_vec(), id: None, kind: repl_type });
    }
    Ok((parts, max_id))
}

/// `towupper`/`towlower`: one character for one, else unchanged.
fn convert_case(c: char, upper: bool) -> char {
    fn single(mut mapped: impl Iterator<Item = char>) -> Option<char> {
        let first = mapped.next()?;
        mapped.next().is_none().then_some(first)
    }
    let mapped = if upper { single(c.to_uppercase()) } else { single(c.to_lowercase()) };
    mapped.unwrap_or(c)
}

/// GNU's `str_append_modified`: `text` added to `to` under `kind`.
fn append_modified(to: &mut Vec<u8>, text: &[u8], mut kind: u8) {
    if kind == 0 {
        to.extend_from_slice(text);
        return;
    }
    let mut i = 0;
    while i < text.len() {
        if text[i] == 0 {
            to.extend_from_slice(&text[i..]);
            return;
        }
        let (n, c) = utf8::step(&text[i..]);
        let Some(mut c) = c else {
            if !text[i].is_ascii() && matches!(utf8::decode(&text[i..]), utf8::Decoded::Short) {
                to.extend_from_slice(&text[i..]);
                return;
            }
            kind &= !REPL_MODIFIERS;
            if kind == 0 {
                to.extend_from_slice(&text[i..]);
                return;
            }
            to.push(text[i]);
            i += 1;
            continue;
        };
        i += n;
        if kind & REPL_MODIFIERS != 0 {
            c = convert_case(c, kind & REPL_UPPERCASE_FIRST != 0);
            kind &= !REPL_MODIFIERS;
            if kind == 0 {
                let mut b = [0; 4];
                to.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                to.extend_from_slice(&text[i..]);
                return;
            }
        } else {
            c = convert_case(c, kind & REPL_UPPERCASE != 0);
        }
        let mut b = [0; 4];
        to.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
    }
}

/// GNU's `append_replacement`: the replacement for a match whose groups are
/// `regs` in `line`.
fn append_replacement(buf: &mut Vec<u8>, parts: &[Part], regs: &[Option<(usize, usize)>], line: &[u8]) {
    let mut repl_mod = 0;
    for p in parts {
        let mut curr = if p.kind & REPL_MODIFIERS != 0 { p.kind } else { p.kind | repl_mod };
        repl_mod = 0;
        if !p.prefix.is_empty() {
            append_modified(buf, &p.prefix, curr);
            curr &= !REPL_MODIFIERS;
        }
        if let Some(i) = p.id
            && i < regs.len()
        {
            let (s, e) = regs[i].unwrap_or((0, 0));
            if s == e && p.kind & REPL_MODIFIERS != 0 {
                repl_mod = curr & REPL_MODIFIERS;
            } else if s != e {
                append_modified(buf, &line[s..e], curr);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Range {
    Inactive,
    Active,
    Closed,
}

#[derive(Clone, Copy)]
enum AddrKind {
    /// `+0` or `~0` as a second address.
    Null,
    /// A regular expression; `None` for the last one used.
    Regex(Option<usize>),
    Num(i64),
    /// `first~step`.
    NumMod(i64, i64),
    /// `+N`.
    Step(i64),
    /// `~N`.
    StepMod(i64),
    Last,
}

#[derive(Clone, Copy)]
struct Addr {
    kind: AddrKind,
    /// For `+N` and `~N`: the line that ends the range once it starts.
    number: i64,
}

/// An output: the main one (standard output, or the file being edited in
/// place), `/dev/stdout`, `/dev/stderr`, or a `w` file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Out {
    Main,
    Stdout,
    Stderr,
    File(usize),
}

#[derive(Clone)]
enum Op {
    /// `{`: jumps past its `}` when the address does not match.
    Block(usize),
    EndBlock,
    /// `:` and its label.
    Label(Rc<[u8]>),
    /// `b`, `t` or `T`, and the target (the index of its `:`, or the end).
    Branch(u8, usize),
    Append,
    Insert,
    Change,
    Exec,
    Delete,
    DeleteFirst,
    Get,
    GetAppend,
    Hold,
    HoldAppend,
    List(i64),
    Next,
    NextAppend,
    Print,
    PrintFirst,
    Quit(i64),
    QuitSilent(i64),
    /// `r`: the file, and whether it is queued (else printed at once).
    Read(Rc<str>, bool),
    ReadLine(usize),
    Subst(Rc<Subst>),
    Write(Out),
    WriteFirst(Out),
    Exchange,
    Translate(Rc<Vec<(Vec<u8>, Vec<u8>)>>),
    Zap,
    LineNumber,
    FileName,
}

struct Cmd {
    a1: Option<Addr>,
    a2: Option<Addr>,
    range: Range,
    bang: bool,
    op: Op,
    /// The text of `a`, `i`, `c` and `e`.
    text: Option<Rc<[u8]>>,
}

/// The pattern or hold space.
#[derive(Clone)]
struct Space {
    text: Vec<u8>,
    /// Whether the line read had its separator (removed).
    chomped: bool,
}

/// What `a`, `r` and `R` queue for the end of the cycle.
enum Queued {
    Text(Rc<[u8]>),
    Line(Vec<u8>),
    File(Rc<str>),
}

/// Reads lines from one input.
struct Reader {
    src: Box<dyn Read>,
    buf: Vec<u8>,
    pos: usize,
    end: usize,
    eof: bool,
    error: Option<io::Error>,
}

impl Reader {
    /// @param src: the input.
    fn new(src: impl Read + 'static) -> Reader {
        let src = Box::new(crate::stop::Watched(src));
        Reader { src, buf: vec![0; CHUNK], pos: 0, end: 0, eof: false, error: None }
    }

    /// Reads more; false at the end or on an error (kept for the next read).
    fn fill(&mut self) -> bool {
        if self.eof || self.error.is_some() {
            return false;
        }
        if self.pos == self.end {
            (self.pos, self.end) = (0, 0);
        } else if self.end == self.buf.len() {
            if self.pos > 0 {
                self.buf.copy_within(self.pos..self.end, 0);
                (self.pos, self.end) = (0, self.end - self.pos);
            } else {
                self.buf.resize(self.buf.len() * 2, 0);
            }
        }
        loop {
            match self.src.read(&mut self.buf[self.end..]) {
                Ok(0) => {
                    self.eof = true;
                    return false;
                }
                Ok(n) => {
                    self.end += n;
                    return true;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.error = Some(e);
                    return false;
                }
            }
        }
    }

    /// Whether a byte is left (C's `getc` then `ungetc`).
    fn has_more(&mut self) -> bool {
        self.pos < self.end || self.fill()
    }

    /// Adds the next line to `out`, without its separator; `Some(chomped)`,
    /// or `None` at the end.
    fn read_line(&mut self, delim: u8, out: &mut Vec<u8>) -> io::Result<Option<bool>> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        let mut any = false;
        loop {
            if let Some(i) = memchr::memchr(delim, &self.buf[self.pos..self.end]) {
                out.extend_from_slice(&self.buf[self.pos..self.pos + i]);
                self.pos += i + 1;
                return Ok(Some(true));
            }
            if self.pos < self.end {
                out.extend_from_slice(&self.buf[self.pos..self.end]);
                self.pos = self.end;
                any = true;
            }
            if !self.fill() {
                if let Some(e) = self.error.take() {
                    return Err(e);
                }
                return Ok(any.then_some(false));
            }
        }
    }
}

/// A file for `R`.
struct ReadFile {
    name: String,
    reader: Option<Reader>,
}

/// A `w` file.
struct WriteFile {
    name: String,
    w: BufWriter<Box<dyn Write>>,
    missing_newline: bool,
}

/// The outputs, each remembering whether its last line lacked a separator.
struct Outputs {
    stdout: BufWriter<Box<dyn Write>>,
    stderr: Box<dyn Write>,
    /// The file being edited in place: its temporary name and writer.
    temp: Option<(Unfinished, BufWriter<File>)>,
    files: Vec<WriteFile>,
    main_missing: bool,
    stdout_missing: bool,
    stderr_missing: bool,
    delim: u8,
    unbuffered: bool,
}

impl Outputs {
    fn writer(&mut self, o: Out) -> (&mut dyn Write, &mut bool) {
        match o {
            Out::Main => match &mut self.temp {
                Some((_, w)) => (w as &mut dyn Write, &mut self.main_missing),
                None => (&mut self.stdout as &mut dyn Write, &mut self.main_missing),
            },
            Out::Stdout => (&mut self.stdout as &mut dyn Write, &mut self.stdout_missing),
            Out::Stderr => (&mut self.stderr as &mut dyn Write, &mut self.stderr_missing),
            Out::File(i) => {
                let f = &mut self.files[i];
                (&mut f.w as &mut dyn Write, &mut f.missing_newline)
            }
        }
    }

    fn name(&self, o: Out) -> String {
        match o {
            Out::Main => match &self.temp {
                Some((path, _)) => path.display().to_string(),
                None => "stdout".into(),
            },
            Out::Stdout => "stdout".into(),
            Out::Stderr => "stderr".into(),
            Out::File(i) => self.files[i].name.clone(),
        }
    }

    fn failed(&self, o: Out, len: usize, e: &io::Error) -> Exit {
        if e.kind() == io::ErrorKind::BrokenPipe {
            return Exit { status: BROKEN_PIPE_STATUS, message: None, usage: false };
        }
        let items = if len == 1 { "item" } else { "items" };
        Exit::panic(format!("couldn't write {len} {items} to {}: {}", self.name(o), describe(e)))
    }

    /// Writes `bytes` as they are.
    fn raw(&mut self, bytes: &[u8], o: Out) -> Res<()> {
        let unbuffered = self.unbuffered;
        let (w, _) = self.writer(o);
        let mut r = w.write_all(bytes);
        if unbuffered && r.is_ok() {
            r = w.flush();
        }
        r.map_err(|e| self.failed(o, bytes.len(), &e))
    }

    /// The separator owed by a last line that lacked one.
    fn missing_newline(&mut self, o: Out) -> Res<()> {
        let delim = self.delim;
        let (w, missing) = self.writer(o);
        if *missing {
            *missing = false;
            return w.write_all(&[delim]).map_err(|e| self.failed(o, 1, &e));
        }
        Ok(())
    }

    /// GNU's `output_line`.
    fn line(&mut self, text: &[u8], nl: bool, o: Out) -> Res<()> {
        self.missing_newline(o)?;
        let (delim, unbuffered) = (self.delim, self.unbuffered);
        let (w, missing) = self.writer(o);
        let mut r = w.write_all(text);
        if nl {
            r = r.and_then(|()| w.write_all(&[delim]));
        } else {
            *missing = true;
        }
        if unbuffered {
            r = r.and_then(|()| w.flush());
        }
        r.map_err(|e| self.failed(o, text.len(), &e))
    }
}

/// The input files and the one being read.
struct Inputs {
    files: Vec<String>,
    next: usize,
    reader: Option<Reader>,
    /// The name as `F` prints it.
    name: String,
    line_number: i64,
    bad_count: u32,
    reset_at_next_file: bool,
    /// When editing in place: the file to replace.
    target: Option<PathBuf>,
}

/// The whole of one `sed` run.
struct Editor<'h> {
    host: &'h Host<'h>,
    o: Settings,
    cmds: Vec<Cmd>,
    regexes: Vec<Regex>,
    rfiles: Vec<ReadFile>,
    out: Outputs,
    // Reading the script.
    /// Open `{`: the command and where it was, for an error.
    blocks: Vec<(usize, String)>,
    labels: Vec<(Vec<u8>, usize)>,
    jumps: Vec<(usize, Vec<u8>)>,
    /// Text of `a`, `i` or `c` still being read: the command and the text.
    pending: Option<(usize, Vec<u8>)>,
    first_script: bool,
    expr_count: usize,
    /// Where errors found while running say they are.
    final_position: String,
    // Running.
    line: Space,
    hold: Space,
    queue: Vec<Queued>,
    replaced: bool,
    last_regex: Option<usize>,
    regs: Vec<Option<(usize, usize)>>,
    input: Inputs,
    /// GNU's `s_accum.chomped`: what `e` and `s///e` leave the pattern
    /// space's flag at (GNU swaps the two buffers).
    accum_chomped: bool,
    /// `--debug`'s indent: open blocks, as GNU counts them (also while
    /// running, where a jump out of a block never closes it).
    block_level: i64,
}

impl<'h> Editor<'h> {
    fn new(host: &'h Host<'h>, stdout: Box<dyn Write>, stderr: Box<dyn Write>) -> Editor<'h> {
        let posix = if (host.env)("POSIXLY_CORRECT").is_some() { Posix::Correct } else { Posix::Extended };
        Editor {
            host,
            o: Settings {
                quiet: false,
                extended: false,
                delim: b'\n',
                separate: false,
                in_place: None,
                line_len: 70,
                posix,
                sandbox: false,
                unbuffered: false,
                follow_symlinks: false,
                debug: false,
            },
            cmds: Vec::new(),
            regexes: Vec::new(),
            rfiles: Vec::new(),
            out: Outputs {
                stdout: BufWriter::with_capacity(CHUNK, stdout),
                stderr,
                temp: None,
                files: Vec::new(),
                main_missing: false,
                stdout_missing: false,
                stderr_missing: false,
                delim: b'\n',
                unbuffered: false,
            },
            blocks: Vec::new(),
            labels: Vec::new(),
            jumps: Vec::new(),
            pending: None,
            first_script: true,
            expr_count: 0,
            final_position: String::new(),
            line: Space { text: Vec::new(), chomped: true },
            hold: Space { text: Vec::new(), chomped: true },
            queue: Vec::new(),
            replaced: false,
            last_regex: None,
            regs: Vec::new(),
            input: Inputs {
                files: Vec::new(),
                next: 0,
                reader: None,
                name: String::new(),
                line_number: 0,
                bad_count: 0,
                reset_at_next_file: true,
                target: None,
            },
            accum_chomped: true,
            block_level: 0,
        }
    }

    /// Reports how the run ended. @param result: how. @returns the status.
    fn finish(&mut self, result: Res<u8>) -> u8 {
        let mut result = result;
        // Closing: everything written so far goes out, even after an error.
        let mut flushed = self.out.stdout.flush().map_err(|e| self.out.failed(Out::Stdout, 0, &e));
        for f in &mut self.out.files {
            if let Err(e) = f.w.flush() {
                flushed = flushed.and(Err(Exit::panic(format!("couldn't flush {}: {}", f.name, describe(&e)))));
            }
        }
        if result.is_ok()
            && let Err(e) = flushed
        {
            result = Err(e);
        }
        match result {
            Ok(status) => status,
            Err(exit) => {
                if let Some((path, w)) = self.out.temp.take() {
                    drop(w);
                    let _ = std::fs::remove_file(&*path);
                }
                if let Some(message) = &exit.message {
                    let _ = writeln!(self.out.stderr, "sed: {message}");
                }
                if exit.usage {
                    let _ = self.out.stderr.write_all(USAGE.as_bytes());
                }
                exit.status
            }
        }
    }

    /// Reads the options, compiles the script and runs it.
    fn main(&mut self, args: &[String]) -> Res<u8> {
        if let Some(cols) = (self.host.env)("COLS") {
            let t = strtoimax(&cols);
            if t > 1 {
                self.o.line_len = t - 1;
            }
        }
        let mut getopt = GetOpt {
            args,
            next: 0,
            cluster: None,
            operands: Vec::new(),
            in_order: (self.host.env)("POSIXLY_CORRECT").is_some(),
            done: false,
        };
        let mut have_script = false;
        while let Some(item) = getopt.next_option() {
            let (code, value) = item.map_err(|m| Exit { status: EXIT_BAD_USAGE, message: Some(m), usage: true })?;
            let value = value.unwrap_or_default();
            match code {
                'n' => self.o.quiet = true,
                'e' => {
                    self.compile_string(value.as_bytes())?;
                    have_script = true;
                }
                'f' => {
                    self.compile_file(&value)?;
                    have_script = true;
                }
                'z' => self.o.delim = 0,
                'F' => self.o.follow_symlinks = true,
                'i' => {
                    self.o.separate = true;
                    self.o.in_place = Some(if value.is_empty() {
                        "*".into()
                    } else if value.contains('*') {
                        value
                    } else {
                        format!("*{value}")
                    });
                }
                'l' => self.o.line_len = strtoimax(&value),
                'p' => self.o.posix = Posix::Basic,
                'b' => {}
                'D' => self.o.debug = true,
                'E' | 'r' => self.o.extended = true,
                's' => self.o.separate = true,
                'S' => self.o.sandbox = true,
                'u' => self.o.unbuffered = true,
                'v' => {
                    self.out.raw(format!("sed (lajush) {}\n", env!("CARGO_PKG_VERSION")).as_bytes(), Out::Stdout)?;
                    return Ok(0);
                }
                'h' => {
                    self.out.raw(USAGE.as_bytes(), Out::Stdout)?;
                    return Ok(0);
                }
                _ => return Err(Exit { status: EXIT_BAD_USAGE, message: None, usage: true }),
            }
        }
        let mut operands = std::mem::take(&mut getopt.operands).into_iter();
        if !have_script {
            let Some(script) = operands.next() else {
                return Err(Exit { status: EXIT_BAD_USAGE, message: None, usage: true });
            };
            self.compile_string(script.as_bytes())?;
        }
        self.check_final_program()?;
        self.out.delim = self.o.delim;
        self.out.unbuffered = self.o.unbuffered;
        self.input.files = operands.collect();
        if self.o.debug {
            self.debug_program()?;
        }
        self.process_files()
    }

    fn compile_string(&mut self, text: &[u8]) -> Res<()> {
        self.expr_count += 1;
        let mut src = Source { text, cur: 0, line: 0, file: None, expr: self.expr_count };
        self.compile_program(&mut src)?;
        self.final_position = src.final_position();
        self.first_script = false;
        Ok(())
    }

    /// Reads a script file. @param name: the file; `-` is standard input.
    fn compile_file(&mut self, name: &str) -> Res<()> {
        let read = if name == "-" {
            let mut text = Vec::new();
            Watched((self.host.stdin)()).read_to_end(&mut text).map(|_| text)
        } else if let Some(file) = (self.host.device)(name) {
            let mut text = Vec::new();
            Watched(file).read_to_end(&mut text).map(|_| text)
        } else {
            crate::stop::read(&(self.host.path)(name))
        };
        let text = read.map_err(|e| Exit::panic(format!("couldn't open file {name}: {}", os_error_text(&e))))?;
        // Read as text, the way GNU sed for Windows opens a script.
        let mut text = text;
        if memchr::memmem::find(&text, b"\r\n").is_some() {
            text = String::from_utf8_lossy(&text).replace("\r\n", "\n").into_bytes();
        }
        let mut src = Source { text: &text, cur: 0, line: 1, file: Some(name.to_owned()), expr: 0 };
        self.compile_program(&mut src)?;
        self.final_position = src.final_position();
        self.first_script = false;
        Ok(())
    }

    /// GNU's `compile_program`.
    fn compile_program(&mut self, src: &mut Source<'_>) -> Res<()> {
        if self.pending.is_some() {
            self.read_text(src, None, Some(b'\n'))?;
        }
        loop {
            let mut ch = src.inchar();
            while ch == Some(b';') || ch.is_some_and(is_space) {
                ch = src.inchar();
            }
            if ch.is_none() {
                break;
            }
            let mut cmd = Cmd { a1: None, a2: None, range: Range::Inactive, bang: false, op: Op::EndBlock, text: None };
            if let Some(a) = self.compile_address(src, ch)? {
                if matches!(a.kind, AddrKind::Step(_) | AddrKind::StepMod(_)) {
                    return Err(src.error("invalid usage of +N or ~N as first address"));
                }
                cmd.a1 = Some(a);
                ch = src.in_nonblank();
                if ch == Some(b',') {
                    let next = src.in_nonblank();
                    let Some(a2) = self.compile_address(src, next)? else {
                        return Err(src.error("unexpected ','"));
                    };
                    cmd.a2 = Some(a2);
                    ch = src.in_nonblank();
                }
                if matches!(a.kind, AddrKind::Num(0))
                    && ((cmd.a2.is_none() && ch != Some(b'r'))
                        || cmd.a2.is_some_and(|a2| !matches!(a2.kind, AddrKind::Regex(_)))
                        || self.o.posix == Posix::Basic)
                {
                    return Err(src.error("invalid usage of line address 0"));
                }
            }
            if ch == Some(b'!') {
                cmd.bang = true;
                ch = src.in_nonblank();
                if ch == Some(b'!') {
                    return Err(src.error("multiple '!'s"));
                }
            }
            if self.o.posix == Posix::Basic {
                match ch {
                    Some(c @ (b'e' | b'F' | b'v' | b'z' | b'Q' | b'T' | b'R' | b'W')) => {
                        return Err(src.error(format!("unknown command: '{}'", char::from(c))));
                    }
                    Some(b'a' | b'i' | b'l' | b'=' | b'r') if cmd.a2.is_some() => {
                        return Err(src.error("command only uses one address"));
                    }
                    _ => {}
                }
            }
            let Some(c) = ch else {
                return Err(src.error("missing command"));
            };
            match c {
                b'#' => {
                    if cmd.a1.is_some() {
                        return Err(src.error("comments don't accept any addresses"));
                    }
                    let mut ch = src.inchar();
                    if ch == Some(b'n') && self.first_script && src.line < 2 && src.cur == 2 {
                        self.o.quiet = true;
                    }
                    while ch.is_some() && ch != Some(b'\n') {
                        ch = src.inchar();
                    }
                    continue;
                }
                b'v' => {
                    let version = self.read_label(src);
                    let version = if version.is_empty() { b"4.0".to_vec() } else { version };
                    if version_newer(&version, b"4.10") {
                        return Err(src.error("expected newer version of sed"));
                    }
                    self.o.posix = Posix::Extended;
                    continue;
                }
                b'{' => {
                    let position = src.final_position();
                    self.blocks.push((self.cmds.len(), position));
                    cmd.bang = !cmd.bang;
                    cmd.op = Op::Block(0);
                }
                b'}' => {
                    let Some(&(block, _)) = self.blocks.last() else {
                        return Err(src.error("unexpected '}'"));
                    };
                    if cmd.a1.is_some() {
                        return Err(src.error("'}' doesn't want any addresses"));
                    }
                    self.read_end_of_cmd(src)?;
                    self.cmds[block].op = Op::Block(self.cmds.len());
                    self.blocks.pop();
                    cmd.op = Op::EndBlock;
                }
                b'e' => {
                    if self.o.sandbox {
                        return Err(src.error("e/r/w commands disabled in sandbox mode"));
                    }
                    cmd.op = Op::Exec;
                    let ch = src.in_nonblank();
                    if ch.is_some() && ch != Some(b'\n') {
                        self.text_command(src, cmd, ch)?;
                        continue;
                    }
                }
                b'a' | b'i' | b'c' => {
                    cmd.op = match c {
                        b'a' => Op::Append,
                        b'i' => Op::Insert,
                        _ => Op::Change,
                    };
                    let ch = src.in_nonblank();
                    self.text_command(src, cmd, ch)?;
                    continue;
                }
                b':' => {
                    if cmd.a1.is_some() {
                        return Err(src.error(": doesn't want any addresses"));
                    }
                    let label = self.read_label(src);
                    if label.is_empty() {
                        return Err(src.error("\":\" lacks a label"));
                    }
                    cmd.op = Op::Label(label.as_slice().into());
                    self.labels.push((label, self.cmds.len()));
                }
                b'T' | b'b' | b't' => {
                    let label = self.read_label(src);
                    self.jumps.push((self.cmds.len(), label));
                    cmd.op = Op::Branch(c, 0);
                }
                b'Q' | b'q' | b'l' => {
                    if c != b'l' && cmd.a2.is_some() {
                        return Err(src.error("command only uses one address"));
                    }
                    let ch = src.in_nonblank();
                    let n = if ch.is_some_and(|c| c.is_ascii_digit()) && self.o.posix != Posix::Basic {
                        src.in_integer(ch)
                    } else {
                        src.savchar(ch);
                        -1
                    };
                    self.read_end_of_cmd(src)?;
                    cmd.op = match c {
                        b'q' => Op::Quit(n),
                        b'Q' => Op::QuitSilent(n),
                        _ => Op::List(n),
                    };
                }
                b'=' | b'd' | b'D' | b'F' | b'g' | b'G' | b'h' | b'H' | b'n' | b'N' | b'p' | b'P' | b'z' | b'x' => {
                    self.read_end_of_cmd(src)?;
                    cmd.op = match c {
                        b'=' => Op::LineNumber,
                        b'd' => Op::Delete,
                        b'D' => Op::DeleteFirst,
                        b'F' => Op::FileName,
                        b'g' => Op::Get,
                        b'G' => Op::GetAppend,
                        b'h' => Op::Hold,
                        b'H' => Op::HoldAppend,
                        b'n' => Op::Next,
                        b'N' => Op::NextAppend,
                        b'p' => Op::Print,
                        b'P' => Op::PrintFirst,
                        b'z' => Op::Zap,
                        _ => Op::Exchange,
                    };
                }
                b'r' => {
                    let name = self.read_filename(src)?;
                    if name.is_empty() {
                        return Err(src.error("missing filename in r/R/w/W commands"));
                    }
                    let append = if let Some(a1) = &mut cmd.a1
                        && matches!(a1.kind, AddrKind::Num(0))
                        && cmd.a2.is_none()
                    {
                        a1.kind = AddrKind::Num(1);
                        false
                    } else {
                        true
                    };
                    cmd.op = Op::Read(String::from_utf8_lossy(&name).into(), append);
                }
                b'R' => cmd.op = Op::ReadLine(self.open_read_file(src)?),
                b'W' | b'w' => {
                    let out = self.open_write_file(src)?;
                    cmd.op = if c == b'w' { Op::Write(out) } else { Op::WriteFirst(out) };
                }
                b's' => cmd.op = Op::Subst(Rc::new(self.compile_subst(src)?)),
                b'y' => cmd.op = Op::Translate(Rc::new(self.compile_translate(src)?)),
                c => return Err(src.error(format!("unknown command: '{}'", String::from_utf8_lossy(&[c])))),
            }
            self.cmds.push(cmd);
        }
        if self.o.posix == Posix::Basic && self.pending.is_some() {
            return Err(src.error("incomplete command"));
        }
        Ok(())
    }

    /// The rest of `a`, `i`, `c` or `e` from `ch` (GNU's
    /// `read_text_to_slash`): adds the command and reads its text.
    fn text_command(&mut self, src: &mut Source<'_>, cmd: Cmd, ch: Option<u8>) -> Res<()> {
        if ch.is_none() {
            return Err(src.error("expected \\ after 'a', 'c' or 'i'"));
        }
        let lead = if ch == Some(b'\\') {
            src.inchar()
        } else {
            if self.o.posix == Posix::Basic {
                return Err(src.error("expected \\ after 'a', 'c' or 'i'"));
            }
            src.savchar(ch);
            Some(b'\n')
        };
        self.cmds.push(cmd);
        self.read_text(src, Some(self.cmds.len() - 1), lead)
    }

    /// GNU's `read_text`: the text of the command `owner` (or, with `None`,
    /// more of the text still pending), from `lead`.
    fn read_text(&mut self, src: &mut Source<'_>, owner: Option<usize>, lead: Option<u8>) -> Res<()> {
        if let Some(owner) = owner {
            self.pending = Some((owner, Vec::new()));
            self.cmds[owner].text = None;
        }
        let Some(lead) = lead else { return Ok(()) };
        let Some((_, buf)) = &mut self.pending else { return Ok(()) };
        if lead != b'\n' {
            buf.push(lead);
        }
        let mut ch = src.inchar();
        while let Some(c) = ch
            && c != b'\n'
        {
            let mut c = Some(c);
            if c == Some(b'\\') {
                c = src.inchar();
                if c.is_some() {
                    buf.push(b'\\');
                }
            }
            let Some(c) = c else {
                buf.push(b'\n');
                return Ok(());
            };
            buf.push(c);
            ch = src.inchar();
        }
        buf.push(b'\n');
        let (owner, text) = self.pending.take().expect("pending text");
        let text = normalize_text(&text, TextKind::Buffer, self.o.posix).map_err(|m| src.error(m))?;
        self.cmds[owner].text = Some(text.into());
        Ok(())
    }

    fn read_end_of_cmd(&mut self, src: &mut Source<'_>) -> Res<()> {
        let ch = src.in_nonblank();
        if ch == Some(b'}') || ch == Some(b'#') {
            src.savchar(ch);
        } else if ch.is_some() && ch != Some(b'\n') && ch != Some(b';') {
            return Err(src.error("extra characters after command"));
        }
        Ok(())
    }

    fn read_label(&mut self, src: &mut Source<'_>) -> Vec<u8> {
        let mut b = Vec::new();
        let mut ch = src.in_nonblank();
        while let Some(c) = ch
            && !matches!(c, b'\n' | b' ' | b'\t' | b';' | b'}' | b'#')
        {
            b.push(c);
            ch = src.inchar();
        }
        src.savchar(ch);
        b
    }

    fn read_filename(&mut self, src: &mut Source<'_>) -> Res<Vec<u8>> {
        if self.o.sandbox {
            return Err(src.error("e/r/w commands disabled in sandbox mode"));
        }
        let mut b = Vec::new();
        let mut ch = src.in_nonblank();
        while let Some(c) = ch
            && c != b'\n'
        {
            b.push(c);
            ch = src.inchar();
        }
        Ok(b)
    }

    /// A `w` file: opened (emptied) now, shared by name.
    fn open_write_file(&mut self, src: &mut Source<'_>) -> Res<Out> {
        let name = self.read_filename(src)?;
        if name.is_empty() {
            return Err(src.error("missing filename in r/R/w/W commands"));
        }
        let name = String::from_utf8_lossy(&name).into_owned();
        match name.as_str() {
            "/dev/stdout" => return Ok(Out::Stdout),
            "/dev/stderr" => return Ok(Out::Stderr),
            _ => {}
        }
        if let Some(i) = self.out.files.iter().position(|f| f.name == name) {
            return Ok(Out::File(i));
        }
        let file: Box<dyn Write> = match (self.host.device)(&name) {
            Some(file) => Box::new(file),
            None => {
                let file = File::create((self.host.path)(&name))
                    .map_err(|e| Exit::panic(format!("couldn't open file {name}: {}", os_error_text(&e))))?;
                Box::new(file)
            }
        };
        self.out.files.push(WriteFile { name, w: BufWriter::with_capacity(CHUNK, file), missing_newline: false });
        Ok(Out::File(self.out.files.len() - 1))
    }

    /// An `R` file: opened now if it can be, shared by name.
    fn open_read_file(&mut self, src: &mut Source<'_>) -> Res<usize> {
        let name = self.read_filename(src)?;
        if name.is_empty() {
            return Err(src.error("missing filename in r/R/w/W commands"));
        }
        let name = String::from_utf8_lossy(&name).into_owned();
        if let Some(i) = self.rfiles.iter().position(|f| f.name == name) {
            return Ok(i);
        }
        let reader = open_reader(self.host, &name);
        self.rfiles.push(ReadFile { name, reader });
        Ok(self.rfiles.len() - 1)
    }

    /// GNU's `compile_address`, from `ch`; `None` (with `ch` unread) when
    /// no address starts there.
    fn compile_address(&mut self, src: &mut Source<'_>, ch: Option<u8>) -> Res<Option<Addr>> {
        let addr = |kind| Some(Addr { kind, number: -1 });
        match ch {
            Some(b'/' | b'\\') => {
                let mut slash = ch;
                if ch == Some(b'\\') {
                    slash = src.inchar();
                }
                let Some(b) = self.match_slash(src, slash, true, false)? else {
                    return Err(src.error("unterminated address regex"));
                };
                let (mut icase, mut multiline) = (false, false);
                loop {
                    let ch = src.in_nonblank();
                    match ch {
                        Some(b'I') if self.o.posix != Posix::Basic => icase = true,
                        Some(b'M') if self.o.posix != Posix::Basic => multiline = true,
                        _ => {
                            src.savchar(ch);
                            let regex = self.compile_regex(src, &b, icase, multiline, 0)?;
                            return Ok(addr(AddrKind::Regex(regex)));
                        }
                    }
                }
            }
            Some(c) if c.is_ascii_digit() => {
                let number = src.in_integer(ch);
                let ch = src.in_nonblank();
                if ch != Some(b'~') || self.o.posix == Posix::Basic {
                    src.savchar(ch);
                    return Ok(addr(AddrKind::Num(number)));
                }
                let next = src.in_nonblank();
                let step = src.in_integer(next);
                Ok(addr(if step > 0 { AddrKind::NumMod(number, step) } else { AddrKind::Num(number) }))
            }
            Some(c @ (b'+' | b'~')) if self.o.posix != Posix::Basic => {
                let next = src.in_nonblank();
                let step = src.in_integer(next);
                Ok(addr(match (step, c) {
                    (0, _) => AddrKind::Null,
                    (_, b'+') => AddrKind::Step(step),
                    _ => AddrKind::StepMod(step),
                }))
            }
            Some(b'$') => Ok(addr(AddrKind::Last)),
            _ => Ok(None),
        }
    }

    /// GNU's `match_slash`: text up to the delimiter `slash`, with `\`
    /// before it (and `\` before a newline) removed; `None` if the line or
    /// the script ends first.
    fn match_slash(&mut self, src: &mut Source<'_>, slash: Option<u8>, regex: bool, s_command: bool) -> Res<Option<Vec<u8>>> {
        if slash.is_some_and(|s| (0xC2..=0xF4).contains(&s)) {
            return Err(src.error("delimiter character is not a single-byte character"));
        }
        let mut b = Vec::new();
        let mut ch;
        loop {
            ch = src.inchar();
            let Some(c) = ch else { break };
            if c == b'\n' {
                break;
            }
            if c.is_ascii() {
                if Some(c) == slash {
                    return Ok(Some(b));
                } else if c == b'\\' {
                    ch = src.inchar();
                    let Some(c2) = ch else { break };
                    if c2 != b'\n' && (Some(c2) != slash || (!regex && c2 == b'&')) {
                        b.push(b'\\');
                    }
                    if regex && c2 == b'c' && self.o.posix != Posix::Basic {
                        b.push(c2);
                        let next = src.inchar();
                        let Some(next) = next else { break };
                        b.push(next);
                        continue;
                    }
                    if s_command
                        && self.o.posix != Posix::Extended
                        && c2 != b'&'
                        && c2 != b'\\'
                        && !c2.is_ascii_digit()
                        && c2 != b'\n'
                        && Some(c2) != slash
                    {
                        let _ =
                            writeln!(self.out.stderr, "sed: warning: using \"\\{}\" in the 's' command is not portable", char::from(c2));
                    }
                    b.push(c2);
                    continue;
                } else if c == b'[' && regex {
                    b.push(c);
                    ch = snarf_char_class(src, &mut b);
                    if ch != Some(b']') {
                        break;
                    }
                    b.push(b']');
                    continue;
                }
            }
            b.push(c);
        }
        if ch == Some(b'\n') {
            src.savchar(ch);
        }
        Ok(None)
    }

    /// GNU's `compile_regex`: `None` for an empty one (the last one used).
    fn compile_regex(&mut self, src: &Source<'_>, b: &[u8], icase: bool, multiline: bool, needed_sub: usize) -> Res<Option<usize>> {
        if b.is_empty() {
            if icase || multiline {
                return Err(src.error("cannot specify modifiers on empty regexp"));
            }
            return Ok(None);
        }
        let source = normalize_text(b, TextKind::Regex, self.o.posix).map_err(|m| src.error(m))?;
        let pattern = String::from_utf8_lossy(&source);
        let syntax = if self.o.extended { Syntax::Extended } else { Syntax::Basic };
        let parsed = gnu_regex::parse_sed(&pattern, syntax, icase, multiline).map_err(|m| {
            // dfa's own check, which GNU sed reports as a fatal error.
            if m.starts_with("character class syntax is") { Exit::panic(m) } else { src.error(m) }
        })?;
        let groups = parsed.groups as usize;
        if needed_sub > 0 && groups < needed_sub - 1 && self.o.posix == Posix::Extended {
            return Err(src.error(format!("invalid reference \\{} on 's' command's RHS", needed_sub - 1)));
        }
        let regex = Regex::new(parsed, source, icase, multiline).map_err(|m| src.error(m))?;
        self.regexes.push(regex);
        Ok(Some(self.regexes.len() - 1))
    }

    /// The rest of an `s` command.
    fn compile_subst(&mut self, src: &mut Source<'_>) -> Res<Subst> {
        let slash = src.inchar();
        let Some(b) = self.match_slash(src, slash, true, true)? else {
            return Err(src.error("unterminated 's' command"));
        };
        let Some(b2) = self.match_slash(src, slash, false, true)? else {
            return Err(src.error("unterminated 's' command"));
        };
        let (parts, max_id) = setup_replacement(&b2, self.o.posix).map_err(|m| src.error(m))?;
        let mut sub = Subst { regex: None, parts, max_id, global: false, print: 0, eval: false, numb: 0, outf: None };
        let (mut icase, mut multiline) = (false, false);
        loop {
            let ch = src.in_nonblank();
            match ch {
                Some(c @ (b'i' | b'I' | b'm' | b'M' | b'e')) => {
                    if self.o.posix == Posix::Basic {
                        return Err(src.error("unknown option to 's'"));
                    }
                    match c {
                        b'i' | b'I' => icase = true,
                        b'm' | b'M' => multiline = true,
                        _ => sub.eval = true,
                    }
                }
                Some(b'p') => {
                    if sub.print != 0 {
                        return Err(src.error("multiple 'p' options to 's' command"));
                    }
                    sub.print |= 1 << u8::from(sub.eval);
                }
                Some(b'g') => {
                    if sub.global {
                        return Err(src.error("multiple 'g' options to 's' command"));
                    }
                    sub.global = true;
                }
                Some(b'w') => {
                    sub.outf = Some(self.open_write_file(src)?);
                    break;
                }
                Some(b'0'..=b'9') => {
                    if sub.numb != 0 {
                        return Err(src.error("multiple number options to 's' command"));
                    }
                    sub.numb = src.in_integer(ch);
                    if sub.numb == 0 {
                        return Err(src.error("number option to 's' command may not be zero"));
                    }
                }
                Some(b'}' | b'#') => {
                    src.savchar(ch);
                    break;
                }
                None | Some(b'\n' | b';') => break,
                Some(b'\r') if src.inchar() == Some(b'\n') => break,
                _ => return Err(src.error("unknown option to 's'")),
            }
        }
        sub.regex = self.compile_regex(src, &b, icase, multiline, sub.max_id + 1)?;
        if sub.eval && self.o.sandbox {
            return Err(src.error("e/r/w commands disabled in sandbox mode"));
        }
        Ok(sub)
    }

    /// The rest of a `y` command: its pairs of characters.
    fn compile_translate(&mut self, src: &mut Source<'_>) -> Res<Vec<(Vec<u8>, Vec<u8>)>> {
        let slash = src.inchar();
        let Some(b) = self.match_slash(src, slash, false, false)? else {
            return Err(src.error("unterminated 'y' command"));
        };
        let from = normalize_text(&b, TextKind::Buffer, self.o.posix).map_err(|m| src.error(m))?;
        let Some(b2) = self.match_slash(src, slash, false, false)? else {
            return Err(src.error("unterminated 'y' command"));
        };
        let to = normalize_text(&b2, TextKind::Buffer, self.o.posix).map_err(|m| src.error(m))?;
        let mut pairs = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < from.len() {
            let n = char_len(&from[i..]);
            if j >= to.len() {
                return Err(src.error("'y' command strings have different lengths"));
            }
            let m = char_len(&to[j..]);
            pairs.push((from[i..i + n].to_vec(), to[j..j + m].to_vec()));
            i += n;
            j += m;
        }
        if j != to.len() {
            return Err(src.error("'y' command strings have different lengths"));
        }
        self.read_end_of_cmd(src)?;
        Ok(pairs)
    }

    /// GNU's `check_final_program`.
    fn check_final_program(&mut self) -> Res<()> {
        if let Some((_, position)) = self.blocks.last() {
            return Err(Exit { status: EXIT_BAD_USAGE, message: Some(format!("{position}: unmatched '{{'")), usage: false });
        }
        if let Some((owner, text)) = self.pending.take() {
            self.cmds[owner].text = (!text.is_empty()).then(|| text.into());
        }
        for (at, name) in std::mem::take(&mut self.jumps).into_iter().rev() {
            let target = match self.labels.iter().rev().find(|(label, _)| *label == name) {
                Some(&(_, target)) => target,
                None if name.is_empty() => self.cmds.len(),
                None => {
                    return Err(Exit::panic(format!("can't find label for jump to '{}'", String::from_utf8_lossy(&name))));
                }
            };
            if let Op::Branch(kind, _) = self.cmds[at].op {
                self.cmds[at].op = Op::Branch(kind, target);
            }
        }
        Ok(())
    }

    // Running the script.

    /// GNU's `process_files`.
    fn process_files(&mut self) -> Res<u8> {
        if self.input.files.is_empty() {
            if self.o.in_place.is_some() {
                return Err(Exit::panic("no input files"));
            }
            self.input.files.push("-".into());
        }
        let mut status = 0;
        while self.read_pattern_space(false)? {
            if self.o.debug {
                self.debug_input()?;
                self.debug_line(false)?;
            }
            if let Some(quit) = self.execute_program()? {
                status = quit;
                break;
            }
        }
        self.closedown()?;
        if self.input.bad_count > 0 {
            status = EXIT_BAD_INPUT;
        }
        Ok(status)
    }

    /// GNU's `read_pattern_space`: the next line into the pattern space
    /// (after it, with `append`); false at the end of the input.
    fn read_pattern_space(&mut self, append: bool) -> Res<bool> {
        if !self.queue.is_empty() {
            self.dump_append_queue()?;
        }
        self.replaced = false;
        if !append {
            self.line.text.clear();
        }
        self.line.chomped = true;
        loop {
            if let Some(reader) = &mut self.input.reader {
                match reader.read_line(self.o.delim, &mut self.line.text) {
                    Ok(Some(chomped)) => {
                        self.line.chomped = chomped;
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => return Err(Exit::panic(format!("read error on {}: {}", self.input_label(), os_error_text(&e)))),
                }
            }
            self.closedown()?;
            if self.input.next >= self.input.files.len() {
                return Ok(false);
            }
            if self.input.reset_at_next_file {
                self.input.line_number = 0;
                self.hold.text.clear();
                for cmd in &mut self.cmds {
                    cmd.range = if cmd.a1.is_some_and(|a| matches!(a.kind, AddrKind::Num(0))) { Range::Active } else { Range::Inactive };
                }
                for f in &mut self.rfiles {
                    if f.reader.is_some() && f.name != "/dev/stdin" {
                        f.reader = open_reader(self.host, &f.name);
                    }
                }
                if self.o.in_place.is_some() {
                    self.out.main_missing = false;
                }
                self.input.reset_at_next_file = self.o.separate;
            }
            self.open_next_file()?;
        }
        self.input.line_number += 1;
        Ok(true)
    }

    /// The input's name in a read error.
    fn input_label(&self) -> String {
        if self.input.name == "-" { "stdin".into() } else { self.input.name.clone() }
    }

    /// GNU's `open_next_file`.
    fn open_next_file(&mut self) -> Res<()> {
        let name = self.input.files[self.input.next].clone();
        self.input.next += 1;
        self.input.name = name.clone();
        if (name == "-" && self.o.in_place.is_none()) || name == "/dev/stdin" {
            self.input.reader = Some(Reader::new((self.host.stdin)()));
            return Ok(());
        }
        if self.o.in_place.is_none()
            && let Some(file) = (self.host.device)(&name)
        {
            self.input.reader = Some(Reader::new(file));
            return Ok(());
        }
        let mut path = (self.host.path)(&name);
        if self.o.follow_symlinks {
            path = follow_symlink(path);
            self.input.name = path.display().to_string();
        }
        if std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
            if self.o.in_place.is_some() {
                return Err(Exit::panic(format!("couldn't edit {}: not a regular file", self.input.name)));
            }
            // Opened, as on GNU/Linux, but every read fails.
            let mut reader = Reader::new(io::empty());
            reader.error = Some(io::Error::other("Is a directory"));
            self.input.reader = Some(reader);
            return Ok(());
        }
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                let _ = writeln!(self.out.stderr, "sed: can't read {name}: {}", os_error_text(&e));
                self.input.reader = None;
                self.input.bad_count += 1;
                return Ok(());
            }
        };
        if self.o.in_place.is_some() {
            if !file.metadata().is_ok_and(|m| m.is_file()) {
                return Err(Exit::panic(format!("couldn't edit {}: not a regular file", self.input.name)));
            }
            let dir = path.parent().map_or_else(|| PathBuf::from("."), PathBuf::from);
            let (temp, w) = temp_file(&dir)
                .map_err(|(t, e)| Exit::panic(format!("couldn't open temporary file {}: {}", t.display(), os_error_text(&e))))?;
            self.out.temp = Some((Unfinished(temp), BufWriter::with_capacity(CHUNK, w)));
            self.out.main_missing = false;
            self.input.target = Some(path);
        }
        self.input.reader = Some(Reader::new(file));
        Ok(())
    }

    /// GNU's `closedown`: done with the current input; an in-place edit
    /// replaces its file (after a backup, if asked).
    fn closedown(&mut self) -> Res<()> {
        if self.input.reader.take().is_none() {
            return Ok(());
        }
        let Some((temp, mut w)) = self.out.temp.take() else { return Ok(()) };
        let target = self.input.target.take().expect("in-place target");
        let flushed = w.flush();
        drop(w);
        if let Err(e) = flushed {
            let _ = std::fs::remove_file(&*temp);
            return Err(Exit::panic(format!("couldn't flush {}: {}", temp.display(), describe(&e))));
        }
        if let Ok(m) = std::fs::metadata(&target) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let _ = std::os::unix::fs::chown(&*temp, Some(m.uid()), Some(m.gid()));
            }
            let _ = std::fs::set_permissions(&*temp, m.permissions());
        }
        let extension = self.o.in_place.clone().unwrap_or_default();
        // @param from: the file. @param to: its new name. @param names: what a message calls the two.
        let rename = |from: &Path, to: &Path, names: [&str; 2]| {
            move_over(from, to).map_err(|e| {
                let _ = remove(&temp);
                Exit::panic(format!("cannot rename {} to {}: {}", names[0], names[1], os_error_text(&e)))
            })
        };
        if extension != "*" {
            let backup = extension.replace('*', &self.input.name);
            rename(&target, &(self.host.path)(&backup), [&self.input.name, &backup])?;
        }
        rename(&temp, &target, [&temp.display().to_string(), &self.input.name])
    }

    /// GNU's `test_eof`: whether the current line is the last.
    fn test_eof(&mut self) -> Res<bool> {
        if let Some(reader) = &mut self.input.reader
            && reader.has_more()
        {
            return Ok(false);
        }
        Ok(self.o.separate || self.last_file_with_data()?)
    }

    /// GNU's `last_file_with_data_p`: opens the files that follow until one
    /// has data.
    fn last_file_with_data(&mut self) -> Res<bool> {
        loop {
            self.closedown()?;
            if self.input.next >= self.input.files.len() {
                return Ok(true);
            }
            self.open_next_file()?;
            if let Some(reader) = &mut self.input.reader
                && reader.has_more()
            {
                return Ok(false);
            }
        }
    }

    /// The regular expression `r` names, or the last one used.
    fn resolve_regex(&mut self, r: Option<usize>) -> Res<usize> {
        match r.or(self.last_regex) {
            Some(i) => {
                self.last_regex = Some(i);
                Ok(i)
            }
            None => Err(Exit {
                status: EXIT_BAD_USAGE,
                message: Some(format!("{}: no previous regular expression", self.final_position)),
                usage: false,
            }),
        }
    }

    fn match_one(&mut self, a: Addr) -> Res<bool> {
        let line = self.input.line_number;
        Ok(match a.kind {
            AddrKind::Null => true,
            AddrKind::Regex(r) => {
                let i = self.resolve_regex(r)?;
                self.regexes[i].is_match(&self.line.text)
            }
            AddrKind::NumMod(first, step) => line >= first && (line - first) % step == 0,
            AddrKind::Step(_) | AddrKind::StepMod(_) => a.number <= line,
            AddrKind::Last => self.test_eof()?,
            AddrKind::Num(n) => n == line,
        })
    }

    /// GNU's `match_address_p`.
    fn match_address(&mut self, pc: usize) -> Res<bool> {
        let Some(a1) = self.cmds[pc].a1 else { return Ok(true) };
        let line = self.input.line_number;
        if self.cmds[pc].range != Range::Active {
            let Some(a2) = self.cmds[pc].a2 else { return self.match_one(a1) };
            if let AddrKind::Num(n) = a1.kind {
                if self.cmds[pc].range == Range::Closed || line < n {
                    return Ok(false);
                }
            } else if !self.match_one(a1)? {
                return Ok(false);
            }
            self.cmds[pc].range = Range::Active;
            match a2.kind {
                AddrKind::Regex(_) => return Ok(true),
                AddrKind::Num(n) => {
                    if line >= n {
                        self.cmds[pc].range = Range::Closed;
                    }
                    return Ok(line <= n || self.match_one(a1)?);
                }
                AddrKind::Step(step) => {
                    self.set_end(pc, line.saturating_add(step));
                    return Ok(true);
                }
                AddrKind::StepMod(step) => {
                    self.set_end(pc, line.saturating_add(step - line % step));
                    return Ok(true);
                }
                _ => {}
            }
        }
        let a2 = self.cmds[pc].a2.expect("a range");
        if let AddrKind::Num(n) = a2.kind {
            if line >= n {
                self.cmds[pc].range = Range::Closed;
            }
            return Ok(line <= n);
        }
        if self.match_one(a2)? {
            self.cmds[pc].range = Range::Closed;
        }
        Ok(true)
    }

    fn set_end(&mut self, pc: usize, end: i64) {
        if let Some(a2) = &mut self.cmds[pc].a2 {
            a2.number = end;
        }
    }

    /// GNU's `execute_program`: one cycle; `Some(status)` to quit.
    fn execute_program(&mut self) -> Res<Option<u8>> {
        let mut pc = 0;
        while pc < self.cmds.len() {
            crate::stop::turn();
            if self.o.debug {
                self.out.raw(b"COMMAND: ", Out::Stdout)?;
                self.debug_command(pc)?;
            }
            if self.match_address(pc)? != self.cmds[pc].bang {
                let op = self.cmds[pc].op.clone();
                match op {
                    Op::Append => {
                        if let Some(text) = self.cmds[pc].text.clone() {
                            self.queue.push(Queued::Text(text));
                        }
                    }
                    Op::Block(to) | Op::Branch(b'b', to) => {
                        pc = to;
                        continue;
                    }
                    Op::EndBlock | Op::Label(_) => {}
                    Op::Change => {
                        if self.cmds[pc].range != Range::Active
                            && let Some(text) = self.cmds[pc].text.clone()
                        {
                            self.out.line(&text[..text.len() - 1], true, Out::Main)?;
                        }
                        self.debug_end_of_cycle()?;
                        return Ok(None);
                    }
                    Op::Delete => {
                        self.debug_end_of_cycle()?;
                        return Ok(None);
                    }
                    Op::DeleteFirst => match memchr::memchr(self.o.delim, &self.line.text) {
                        Some(i) => {
                            self.line.text.drain(..=i);
                            self.debug_line(false)?;
                            pc = 0;
                            continue;
                        }
                        None => return Ok(None),
                    },
                    Op::Exec => self.exec_command(pc)?,
                    Op::Get => {
                        self.line.text.clone_from(&self.hold.text);
                        self.line.chomped = self.hold.chomped;
                        // GNU shows the hold space here.
                        self.debug_line(true)?;
                    }
                    Op::GetAppend => {
                        self.line.text.push(self.o.delim);
                        self.line.text.extend_from_slice(&self.hold.text);
                        self.line.chomped = self.hold.chomped;
                        self.debug_line(false)?;
                    }
                    Op::Hold => {
                        self.hold.text.clone_from(&self.line.text);
                        self.hold.chomped = self.line.chomped;
                        self.debug_line(true)?;
                    }
                    Op::HoldAppend => {
                        self.hold.text.push(self.o.delim);
                        self.hold.text.extend_from_slice(&self.line.text);
                        self.hold.chomped = self.line.chomped;
                        self.debug_line(true)?;
                    }
                    Op::Insert => {
                        if let Some(text) = self.cmds[pc].text.clone() {
                            self.out.line(&text[..text.len() - 1], true, Out::Main)?;
                        }
                    }
                    Op::List(n) => self.do_list(if n == -1 { self.o.line_len } else { n })?,
                    Op::Next => {
                        if !self.o.quiet {
                            self.out.line(&self.line.text, self.line.chomped, Out::Main)?;
                        }
                        if self.test_eof()? || !self.read_pattern_space(false)? {
                            self.debug_end_of_cycle()?;
                            return Ok(None);
                        }
                        self.debug_line(false)?;
                    }
                    Op::NextAppend => {
                        self.line.text.push(self.o.delim);
                        if self.test_eof()? || !self.read_pattern_space(true)? {
                            self.debug_end_of_cycle()?;
                            self.line.text.pop();
                            if self.o.posix == Posix::Extended && !self.o.quiet {
                                self.out.line(&self.line.text, self.line.chomped, Out::Main)?;
                            }
                            return Ok(None);
                        }
                        self.debug_line(false)?;
                    }
                    Op::Print => self.out.line(&self.line.text, self.line.chomped, Out::Main)?,
                    Op::PrintFirst => self.print_first(Out::Main)?,
                    Op::Quit(n) => {
                        if !self.o.quiet {
                            self.out.line(&self.line.text, self.line.chomped, Out::Main)?;
                        }
                        self.dump_append_queue()?;
                        return Ok(Some(quit_status(n)));
                    }
                    Op::QuitSilent(n) => return Ok(Some(quit_status(n))),
                    Op::Read(name, append) => {
                        if append {
                            self.queue.push(Queued::File(name));
                        } else {
                            self.print_file(&name)?;
                        }
                    }
                    Op::ReadLine(i) => {
                        if let Some(reader) = &mut self.rfiles[i].reader {
                            let mut text = Vec::new();
                            if let Ok(Some(chomped)) = reader.read_line(self.o.delim, &mut text) {
                                if chomped {
                                    text.push(self.o.delim);
                                }
                                self.queue.push(Queued::Line(text));
                            }
                        }
                    }
                    Op::Subst(sub) => {
                        self.do_subst(&sub)?;
                        self.debug_line(false)?;
                    }
                    Op::Branch(b't', to) => {
                        if self.replaced {
                            self.replaced = false;
                            pc = to;
                            continue;
                        }
                    }
                    Op::Branch(_, to) => {
                        if !self.replaced {
                            pc = to;
                            continue;
                        }
                        self.replaced = false;
                    }
                    Op::Write(o) => self.out.line(&self.line.text, self.line.chomped, o)?,
                    Op::WriteFirst(o) => self.print_first(o)?,
                    Op::Exchange => {
                        std::mem::swap(&mut self.line, &mut self.hold);
                        self.debug_line(false)?;
                        self.debug_line(true)?;
                    }
                    Op::Translate(pairs) => {
                        self.translate(&pairs);
                        self.debug_line(false)?;
                    }
                    Op::Zap => {
                        self.line.text.clear();
                        self.debug_line(false)?;
                    }
                    Op::LineNumber => {
                        self.out.missing_newline(Out::Main)?;
                        let mut text = self.input.line_number.to_string().into_bytes();
                        text.push(self.o.delim);
                        self.out.raw(&text, Out::Main)?;
                    }
                    Op::FileName => {
                        self.out.missing_newline(Out::Main)?;
                        let mut text = self.input.name.clone().into_bytes();
                        text.push(self.o.delim);
                        self.out.raw(&text, Out::Main)?;
                    }
                }
            }
            pc += 1;
        }
        self.debug_end_of_cycle()?;
        if !self.o.quiet {
            self.out.line(&self.line.text, self.line.chomped, Out::Main)?;
        }
        Ok(None)
    }

    /// `e`: with no command, runs the pattern space and puts its output
    /// there (less one final line end); with one, runs it and writes its
    /// output.
    fn exec_command(&mut self, pc: usize) -> Res<()> {
        let fail = |_| Exit::panic("error in subprocess");
        match self.cmds[pc].text.clone() {
            None => {
                let mut out = (self.host.exec)(c_string(&self.line.text)).map_err(fail)?;
                if out.last() == Some(&self.o.delim) {
                    out.pop();
                }
                self.take_command_output(out);
            }
            Some(text) => {
                self.out.missing_newline(Out::Main)?;
                let out = (self.host.exec)(c_string(&text[..text.len() - 1])).map_err(fail)?;
                self.out.raw(&out, Out::Main)?;
            }
        }
        Ok(())
    }

    /// Puts a command's output in the pattern space as GNU's
    /// `line_exchange(&line, &s_accum, true)` does, flag included.
    fn take_command_output(&mut self, out: Vec<u8>) {
        self.line.text = out;
        std::mem::swap(&mut self.line.chomped, &mut self.accum_chomped);
    }

    // `--debug`: a port of GNU's `debug.c`, written to standard output
    // beside `sed`'s own (never to an in-place file).

    /// GNU's `debug_print_program`.
    fn debug_program(&mut self) -> Res<()> {
        self.block_level = 1;
        self.out.raw(b"SED PROGRAM:\n", Out::Stdout)?;
        for pc in 0..self.cmds.len() {
            self.debug_command(pc)?;
        }
        self.block_level = 0;
        Ok(())
    }

    /// GNU's `debug_print_command`.
    fn debug_command(&mut self, pc: usize) -> Res<()> {
        let (opens, closes) = (matches!(self.cmds[pc].op, Op::Block(_)), matches!(self.cmds[pc].op, Op::EndBlock));
        if closes {
            self.block_level -= 1;
        }
        let mut s = b"  ".repeat(usize::try_from(self.block_level).unwrap_or(0));
        let cmd = &self.cmds[pc];
        if let Some(a) = cmd.a1 {
            self.debug_addr(&mut s, a);
        }
        if let Some(a) = cmd.a2 {
            s.push(b',');
            self.debug_addr(&mut s, a);
        }
        // GNU stores `{`'s `!` inverted, and shows it as written.
        if cmd.bang != opens {
            s.push(b'!');
        }
        if cmd.a1.is_some() || cmd.a2.is_some() {
            s.push(b' ');
        }
        self.debug_function(&mut s, cmd);
        s.push(b'\n');
        if opens {
            self.block_level += 1;
        }
        self.out.raw(&s, Out::Stdout)
    }

    fn debug_addr(&self, s: &mut Vec<u8>, a: Addr) {
        match a.kind {
            AddrKind::Null => s.extend_from_slice(b"[ADDR-NULL]"),
            AddrKind::Regex(r) => {
                self.debug_regex(s, r);
                self.debug_flags(s, r, true);
            }
            AddrKind::Num(n) => s.extend_from_slice(n.to_string().as_bytes()),
            AddrKind::NumMod(first, step) => s.extend_from_slice(format!("{first}~{step}").as_bytes()),
            AddrKind::Step(step) => s.extend_from_slice(format!("+{step}").as_bytes()),
            AddrKind::StepMod(step) => s.extend_from_slice(format!("~{step}").as_bytes()),
            AddrKind::Last => s.push(b'$'),
        }
    }

    /// `/pattern/`, or `//` for the last one used.
    fn debug_regex(&self, s: &mut Vec<u8>, r: Option<usize>) {
        s.push(b'/');
        if let Some(r) = r {
            for &b in &self.regexes[r].source {
                if b == b'/' {
                    s.extend_from_slice(b"\\/");
                } else {
                    debug_char(s, b);
                }
            }
        }
        s.push(b'/');
    }

    /// `I` and `M` after an address, `i` and `m` after `s`.
    fn debug_flags(&self, s: &mut Vec<u8>, r: Option<usize>, addr: bool) {
        let Some(r) = r else { return };
        if self.regexes[r].icase {
            s.push(if addr { b'I' } else { b'i' });
        }
        if self.regexes[r].multiline {
            s.push(if addr { b'M' } else { b'm' });
        }
    }

    /// GNU's `debug_print_function`.
    fn debug_function(&self, s: &mut Vec<u8>, cmd: &Cmd) {
        let text = |s: &mut Vec<u8>| s.extend_from_slice(cmd.text.as_deref().unwrap_or_default());
        let count = |s: &mut Vec<u8>, n: i64| {
            if n != -1 {
                s.extend_from_slice(format!(" {n}").as_bytes());
            }
        };
        match &cmd.op {
            Op::Block(_) => s.push(b'{'),
            Op::EndBlock => s.push(b'}'),
            Op::Label(name) => {
                s.push(b':');
                s.extend_from_slice(name);
            }
            Op::Append | Op::Insert | Op::Change => {
                s.push(match cmd.op {
                    Op::Append => b'a',
                    Op::Insert => b'i',
                    _ => b'c',
                });
                s.push(b'\\');
                text(s);
            }
            Op::Branch(kind, target) => {
                s.push(*kind);
                if let Some(Cmd { op: Op::Label(name), .. }) = self.cmds.get(*target) {
                    s.push(b' ');
                    s.extend_from_slice(name);
                }
            }
            Op::Exec => {
                s.extend_from_slice(b"e ");
                text(s);
            }
            Op::Delete => s.push(b'd'),
            Op::DeleteFirst => s.push(b'D'),
            Op::Get => s.push(b'g'),
            Op::GetAppend => s.push(b'G'),
            Op::Hold => s.push(b'h'),
            Op::HoldAppend => s.push(b'H'),
            Op::List(n) => {
                s.push(b'l');
                count(s, *n);
            }
            Op::Quit(n) => {
                s.push(b'q');
                count(s, *n);
            }
            Op::QuitSilent(n) => {
                s.push(b'Q');
                count(s, *n);
            }
            Op::Next => s.push(b'n'),
            Op::NextAppend => s.push(b'N'),
            Op::Print => s.push(b'p'),
            Op::PrintFirst => s.push(b'P'),
            Op::Read(name, _) => {
                s.extend_from_slice(b"r ");
                s.extend_from_slice(name.as_bytes());
            }
            Op::ReadLine(i) => {
                s.extend_from_slice(b"R ");
                s.extend_from_slice(self.rfiles[*i].name.as_bytes());
            }
            Op::Subst(sub) => {
                s.push(b's');
                self.debug_subst(s, sub);
            }
            Op::Write(o) => {
                s.push(b'w');
                self.debug_output_name(s, *o);
            }
            Op::WriteFirst(o) => {
                s.push(b'W');
                self.debug_output_name(s, *o);
            }
            Op::Exchange => s.push(b'x'),
            Op::Translate(pairs) => {
                s.extend_from_slice(b"y/");
                pairs.iter().for_each(|(from, _)| s.extend_from_slice(from));
                s.push(b'/');
                pairs.iter().for_each(|(_, to)| s.extend_from_slice(to));
                s.push(b'/');
            }
            Op::Zap => s.push(b'z'),
            Op::LineNumber => s.push(b'='),
            Op::FileName => s.push(b'F'),
        }
    }

    /// GNU's `debug_print_subst`.
    fn debug_subst(&self, s: &mut Vec<u8>, sub: &Subst) {
        self.debug_regex(s, sub.regex);
        let mut last = 0;
        for part in &sub.parts {
            if part.kind != last {
                // A case conversion, shown before the text it applies to.
                s.push(b'\\');
                if part.kind == 0 {
                    s.push(b'E');
                } else if part.kind == REPL_UPPERCASE {
                    s.push(b'U');
                } else if part.kind == REPL_LOWERCASE {
                    s.push(b'L');
                } else if part.kind & REPL_MODIFIERS == REPL_UPPERCASE_FIRST {
                    s.push(b'u');
                } else if part.kind & REPL_MODIFIERS == REPL_LOWERCASE_FIRST {
                    s.push(b'l');
                }
                last = part.kind;
            }
            s.extend_from_slice(&part.prefix);
            match part.id {
                Some(0) => s.push(b'&'),
                Some(n) => s.extend_from_slice(format!("\\{n}").as_bytes()),
                None => {}
            }
        }
        s.push(b'/');
        self.debug_flags(s, sub.regex, false);
        if sub.global {
            s.push(b'g');
        }
        if sub.eval {
            s.push(b'e');
        }
        if sub.print != 0 {
            s.push(b'p');
        }
        if sub.numb != 0 {
            s.extend_from_slice(sub.numb.to_string().as_bytes());
        }
        if let Some(o) = sub.outf {
            s.push(b'w');
            self.debug_output_name(s, o);
        }
    }

    /// The name a `w` file was given.
    fn debug_output_name(&self, s: &mut Vec<u8>, o: Out) {
        match o {
            Out::Main => {}
            Out::Stdout => s.extend_from_slice(b"/dev/stdout"),
            Out::Stderr => s.extend_from_slice(b"/dev/stderr"),
            Out::File(i) => s.extend_from_slice(self.out.files[i].name.as_bytes()),
        }
    }

    /// GNU's `debug_print_input`.
    fn debug_input(&mut self) -> Res<()> {
        let name = if self.input.name == "-" && self.o.in_place.is_none() { "STDIN" } else { self.input.name.as_str() };
        let text = format!("INPUT:   '{name}' line {}\n", self.input.line_number);
        self.out.raw(text.as_bytes(), Out::Stdout)
    }

    /// GNU's `debug_print_line`: the pattern space, or the hold space.
    fn debug_line(&mut self, hold: bool) -> Res<()> {
        if !self.o.debug {
            return Ok(());
        }
        let (label, space): (&[u8], _) = if hold { (b"HOLD:    ", &self.hold) } else { (b"PATTERN: ", &self.line) };
        let mut s = label.to_vec();
        for &b in &space.text {
            debug_char(&mut s, b);
        }
        s.push(b'\n');
        self.out.raw(&s, Out::Stdout)
    }

    fn debug_end_of_cycle(&mut self) -> Res<()> {
        if !self.o.debug {
            return Ok(());
        }
        self.out.raw(b"END-OF-CYCLE:\n", Out::Stdout)
    }

    /// The groups of a substitution's first match, up to the first that
    /// took no part.
    fn debug_registers(&mut self, regs: &[Option<(usize, usize)>]) -> Res<()> {
        let mut s = Vec::new();
        if regs.first().is_some_and(Option::is_some) {
            s.extend_from_slice(b"MATCHED REGEX REGISTERS\n");
        }
        for (i, reg) in regs.iter().enumerate() {
            let Some((start, end)) = *reg else { break };
            s.extend_from_slice(format!("  regex[{i}] = {start}-{end} '").as_bytes());
            s.extend_from_slice(&self.line.text[start..end]);
            s.extend_from_slice(b"'\n");
        }
        self.out.raw(&s, Out::Stdout)
    }

    /// `P` and `W`: the pattern space up to its first line end.
    fn print_first(&mut self, o: Out) -> Res<()> {
        match memchr::memchr(self.o.delim, &self.line.text) {
            Some(i) => self.out.line(&self.line.text[..i], true, o),
            None => self.out.line(&self.line.text, self.line.chomped, o),
        }
    }

    fn dump_append_queue(&mut self) -> Res<()> {
        self.out.missing_newline(Out::Main)?;
        for item in std::mem::take(&mut self.queue) {
            match item {
                Queued::Text(text) => self.out.raw(&text, Out::Main)?,
                Queued::Line(text) => self.out.raw(&text, Out::Main)?,
                Queued::File(name) => self.print_file(&name)?,
            }
        }
        Ok(())
    }

    /// `r`: the whole of a file, if it can be read.
    fn print_file(&mut self, name: &str) -> Res<()> {
        let mut src: Box<dyn Read> = if name == "/dev/stdin" {
            (self.host.stdin)()
        } else if let Some(file) = (self.host.device)(name) {
            Box::new(file)
        } else {
            match File::open((self.host.path)(name)) {
                Ok(f) => Box::new(f),
                Err(_) => return Ok(()),
            }
        };
        let mut buf = vec![0; CHUNK];
        loop {
            match src.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => self.out.raw(&buf[..n], Out::Main)?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Exit::panic(format!("read error on {name}: {}", os_error_text(&e)))),
            }
        }
    }

    /// GNU's `do_list`.
    fn do_list(&mut self, line_len: i64) -> Res<()> {
        self.out.missing_newline(Out::Main)?;
        let delim = self.o.delim;
        let mut text = Vec::with_capacity(self.line.text.len() * 2 + 2);
        let mut width: i64 = 0;
        for &c in &self.line.text {
            let mut o = [0u8; 4];
            let n = if (b' '..=b'~').contains(&c) {
                o[0] = c;
                if c == b'\\' {
                    o[1] = b'\\';
                    2
                } else {
                    1
                }
            } else {
                o[0] = b'\\';
                let named = match c {
                    0x07 => Some(b'a'),
                    0x08 => Some(b'b'),
                    0x0c => Some(b'f'),
                    b'\n' => Some(b'n'),
                    b'\r' => Some(b'r'),
                    b'\t' => Some(b't'),
                    0x0b => Some(b'v'),
                    _ => None,
                };
                match named {
                    Some(letter) => {
                        o[1] = letter;
                        2
                    }
                    None => {
                        o[1] = b'0' + (c >> 6);
                        o[2] = b'0' + ((c >> 3) & 7);
                        o[3] = b'0' + (c & 7);
                        4
                    }
                }
            };
            if 0 < line_len && line_len - n <= width {
                text.extend_from_slice(&[b'\\', delim]);
                width = 0;
            }
            text.extend_from_slice(&o[..n as usize]);
            width += n;
        }
        text.extend_from_slice(&[b'$', delim]);
        self.out.raw(&text, Out::Main)
    }

    /// `y`, character by character.
    fn translate(&mut self, pairs: &[(Vec<u8>, Vec<u8>)]) {
        let line = &self.line.text;
        let mut out = Vec::with_capacity(line.len());
        let mut i = 0;
        while i < line.len() {
            let n = char_len(&line[i..]);
            let c = &line[i..i + n];
            match pairs.iter().find(|(from, _)| from == c) {
                Some((_, to)) => out.extend_from_slice(to),
                None => out.extend_from_slice(c),
            }
            i += n;
        }
        self.line.text = out;
    }

    /// GNU's `do_subst`.
    fn do_subst(&mut self, sub: &Subst) -> Res<()> {
        let r = self.resolve_regex(sub.regex)?;
        let groups = sub.max_id > 0 || self.o.debug;
        let mut regs = std::mem::take(&mut self.regs);
        let found = self.regexes[r].search(&self.line.text, 0, groups, &mut regs).map_err(Exit::panic)?;
        if !found {
            self.regs = regs;
            return Ok(());
        }
        if self.o.debug {
            self.debug_registers(&regs)?;
        }
        // GNU's shortcuts for an empty replacement at either end leave its
        // accumulator (and so `accum_chomped`) alone.
        let shortcut =
            sub.parts.is_empty() && sub.numb <= 1 && regs[0].is_some_and(|(s, e)| (s == 0 && !sub.global) || e == self.line.text.len());
        let (mut start, mut last_end, mut count) = (0, 0, 0);
        let line_len = self.line.text.len();
        let mut accum = Vec::with_capacity(line_len);
        loop {
            let (offset, end) = regs[0].expect("a match");
            let mut matched = end - offset;
            if start < offset {
                accum.extend_from_slice(&self.line.text[start..offset]);
                start = offset;
            }
            let counts = matched > 0 || count == 0 || offset > last_end;
            if counts {
                count += 1;
            }
            let again = if counts && count >= sub.numb {
                self.replaced = true;
                append_replacement(&mut accum, &sub.parts, &regs, &self.line.text);
                sub.global
            } else {
                if matched == 0 {
                    if start < line_len {
                        matched = 1;
                    } else {
                        break;
                    }
                }
                accum.extend_from_slice(&self.line.text[offset..offset + matched]);
                true
            };
            start = offset + matched;
            last_end = end;
            if !(again && start <= line_len && self.regexes[r].search(&self.line.text, start, groups, &mut regs).map_err(Exit::panic)?) {
                break;
            }
        }
        if start < line_len {
            accum.extend_from_slice(&self.line.text[start..]);
        }
        self.line.text = accum;
        self.regs = regs;
        if !shortcut {
            self.accum_chomped = self.line.chomped;
        }
        if count < sub.numb {
            return Ok(());
        }
        if sub.print & 1 != 0 {
            self.out.line(&self.line.text, self.line.chomped, Out::Main)?;
        }
        if sub.eval {
            let mut out = (self.host.exec)(c_string(&self.line.text)).map_err(|_| Exit::panic("error in subprocess"))?;
            if out.last() == Some(&self.o.delim) {
                out.pop();
            }
            self.take_command_output(out);
        }
        if sub.print & 2 != 0 {
            self.out.line(&self.line.text, self.line.chomped, Out::Main)?;
        }
        if let Some(o) = sub.outf {
            self.out.line(&self.line.text, self.line.chomped, o)?;
        }
        Ok(())
    }
}

/// A reader, if the file can be opened. @param host: the shell. @param name: the file.
fn open_reader(host: &Host<'_>, name: &str) -> Option<Reader> {
    if name == "/dev/stdin" {
        return Some(Reader::new((host.stdin)()));
    }
    if let Some(file) = (host.device)(name) {
        return Some(Reader::new(file));
    }
    File::open((host.path)(name)).ok().map(Reader::new)
}

/// `q` and `Q`'s exit status.
fn quit_status(n: i64) -> u8 {
    (n.clamp(0, i64::from(i32::MAX)) & 0xff) as u8
}

/// The length of the character starting `text` (non-empty): a byte that
/// starts none counts as one.
fn char_len(text: &[u8]) -> usize {
    utf8::step(text).0
}

/// GNU's `snarf_char_class`: the rest of a bracket expression in an
/// address or `s` regex, after its `[`, into `b`; returns the character
/// that ended it (`]` when complete), not yet added.
fn snarf_char_class(src: &mut Source<'_>, b: &mut Vec<u8>) -> Option<u8> {
    let mut state = 0;
    let mut delim = 0;
    let mut ch = src.inchar();
    if ch == Some(b'^') {
        b.push(b'^');
        ch = src.inchar();
    }
    if ch == Some(b']') {
        b.push(b']');
        ch = src.inchar();
    }
    loop {
        let Some(c) = ch else { return ch };
        let mut reset = true;
        match c {
            b'\n' => return ch,
            b'.' | b':' | b'=' => {
                if state == 1 {
                    delim = c;
                    state = 2;
                    reset = false;
                } else if state == 2 && c == delim {
                    state = 3;
                    reset = false;
                }
            }
            b'[' => {
                if state == 0 {
                    state = 1;
                }
                reset = false;
            }
            b']' => {
                if state == 0 || state == 1 {
                    return ch;
                } else if state == 3 {
                    state = 0;
                }
            }
            _ => {}
        }
        if reset {
            state &= !1;
        }
        b.push(c);
        ch = src.inchar();
    }
}

/// `strverscmp(a, b) > 0` for the dotted numbers `v` takes.
fn version_newer(a: &[u8], b: &[u8]) -> bool {
    let parts = |v: &[u8]| -> Vec<u64> {
        v.split(|&c| c == b'.').map(|p| std::str::from_utf8(p).ok().and_then(|s| s.parse().ok()).unwrap_or(0)).collect()
    };
    parts(a) > parts(b)
}

/// A new file for an in-place edit: `sedXXXXXX`. @param dir: where.
fn temp_file(dir: &Path) -> Result<(PathBuf, File), (PathBuf, io::Error)> {
    let mut seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()) as u64
        ^ u64::from(std::process::id()).rotate_left(32);
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut last = dir.join("sedXXXXXX");
    for _ in 0..100 {
        let mut name = String::from("sed");
        for _ in 0..6 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            name.push(char::from(CHARS[(seed >> 33) as usize % CHARS.len()]));
        }
        last = dir.join(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&last) {
            Ok(f) => return Ok((last, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err((last, e)),
        }
    }
    Err((last, io::Error::from(io::ErrorKind::AlreadyExists)))
}

/// `--follow-symlinks`: the file a chain of links ends at.
fn follow_symlink(mut path: PathBuf) -> PathBuf {
    for _ in 0..40 {
        match std::fs::read_link(&path) {
            Ok(target) => {
                path = match path.parent() {
                    Some(dir) if target.is_relative() => dir.join(target),
                    _ => target,
                };
            }
            Err(_) => break,
        }
    }
    path
}

/// GNU's `debug_print_char`: printable ASCII as is (but `\`), C escapes,
/// and any other byte as `\o` and its octal value as a signed `char`
/// widened to `unsigned int`, as GNU prints it.
fn debug_char(s: &mut Vec<u8>, b: u8) {
    if (0x20..0x7f).contains(&b) && b != b'\\' {
        s.push(b);
        return;
    }
    s.push(b'\\');
    match b {
        0x07 => s.push(b'a'),
        0x0c => s.push(b'f'),
        b'\r' => s.push(b'r'),
        b'\t' => s.push(b't'),
        0x0b => s.push(b'v'),
        b'\n' => s.push(b'n'),
        b'\\' => s.push(b'\\'),
        _ => s.extend_from_slice(format!("o{:03o}", i32::from(b.cast_signed()).cast_unsigned()).as_bytes()),
    }
}

/// The text up to its first NUL, as a C string ends (what `popen` runs).
fn c_string(text: &[u8]) -> &[u8] {
    &text[..memchr::memchr(0, text).unwrap_or(text.len())]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_become_characters() {
        let n = |t: &str, k| normalize_text(t.as_bytes(), k, Posix::Extended).unwrap();
        assert_eq!(n(r"a\tb\nc", TextKind::Buffer), b"a\tb\nc");
        assert_eq!(n(r"\x41\o101\d65\cA", TextKind::Buffer), b"AAA\x01");
        // A produced `&` or `\` stays literal in a replacement.
        assert_eq!(n(r"\x26\x5c", TextKind::Replacement), b"\\&\\\\");
        // Other escapes are kept for the regex and the replacement.
        assert_eq!(n(r"\w\.", TextKind::Regex), br"\w\.");
        assert_eq!(n(r"\q", TextKind::Buffer), b"q");
        // No digits: the letter itself.
        assert_eq!(n(r"\xg", TextKind::Buffer), b"xg");
        assert!(normalize_text(br"\c\d", TextKind::Buffer, Posix::Extended).is_err());
    }

    #[test]
    fn replacement_parts_follow_gnu() {
        let (parts, max_id) = setup_replacement(br"a\1&\Ub\E", Posix::Extended).unwrap();
        assert_eq!(max_id, 1);
        let shape: Vec<(&[u8], Option<usize>, u8)> = parts.iter().map(|p| (p.prefix.as_slice(), p.id, p.kind)).collect();
        assert_eq!(shape, vec![(&b"a"[..], Some(1), 0), (&b""[..], Some(0), 0), (&b""[..], None, 0), (&b"b"[..], None, REPL_UPPERCASE)]);
    }

    #[test]
    fn case_conversions() {
        let m = |t: &str, k| {
            let mut v = Vec::new();
            append_modified(&mut v, t.as_bytes(), k);
            String::from_utf8(v).unwrap()
        };
        assert_eq!(m("héllo", REPL_UPPERCASE), "HÉLLO");
        assert_eq!(m("HELLO", REPL_LOWERCASE | REPL_UPPERCASE_FIRST), "Hello");
        assert_eq!(m("hello", REPL_UPPERCASE_FIRST), "Hello");
        assert_eq!(m("ß", REPL_UPPERCASE), "ß");
    }

    #[test]
    fn long_options_abbreviate_unless_ambiguous() {
        let args: Vec<String> = ["--qu", "--s", "--expr=p"].iter().map(|s| (*s).to_owned()).collect();
        let mut g = GetOpt { args: &args, next: 0, cluster: None, operands: Vec::new(), in_order: false, done: false };
        assert_eq!(g.next_option().unwrap().unwrap(), ('n', None));
        assert_eq!(g.next_option().unwrap().unwrap_err(), "option '--s' is ambiguous; possibilities: '--silent' '--sandbox' '--separate'");
        assert_eq!(g.next_option().unwrap().unwrap(), ('e', Some("p".into())));
    }
}
