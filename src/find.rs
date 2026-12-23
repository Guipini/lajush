//! `find` built in: GNU findutils 4.11.0's `find`, run in process.
//!
//! The command line is read as GNU reads it: leading `-H`, `-L`, `-P`, `-D`
//! and `-O`; then the starting points (every word up to the first that
//! looks like an expression); then the expression. Options, tests, actions
//! and the operators `( )`, `!` / `-not`, `-a` / `-and`, `-o` / `-or` and
//! `,` combine with GNU's precedence, an implicit `-a` between primaries and
//! a default `-print` when no action prints; a malformed expression gets
//! GNU's message for it.
//!
//! The tree is walked depth first in the order Windows lists a directory
//! (alphabetical on NTFS; GNU on Linux follows the file system's own order),
//! each directory before its entries unless `-depth` or `-delete`.
//!
//! Every test and action of findutils 4.11.0 is here except `-context`,
//! refused as GNU refuses it without SELinux (`%Z` prints nothing). Windows
//! has no Unix modes, owners or inodes, so:
//! - a mode is the one `ls -l` shows here (Cygwin's): `rw-r--r--`,
//!   `r--r--r--` when read-only, `x` for directories and `.exe`, `.com`,
//!   `.bat` and `.cmd`; `-perm`, `%m` and `%M` read it, `-executable`
//!   and `-writable` follow it;
//! - `-user` and `-group` take an account name (compared ignoring case) or
//!   the number `ls -n` shows; `%u`, `%g`, `%U` and `%G` print the same;
//! - `%i`, `-inum` and `-samefile` use the file index, `%D` the volume serial
//!   number; `-fstype` and `%F` the volume's file system in lower case
//!   (`ntfs`, `refs`, `fat32`, `exfat`).
//!
//! `-exec`, `-execdir`, `-ok` and `-okdir` run their command as GNU's
//! `execvp` would find it ([`crate::program`]): a program on PATH or a
//! built-in that stands for one, never a shell function or a shell-only
//! built-in such as `cd`. Built-ins run in process, `-execdir`'s in the
//! file's directory. `-execdir` does not check PATH for relative
//! directories as GNU does. Warnings are off unless `-warn` is given (GNU
//! turns them on when standard input is a terminal); `-D` and `-O` are
//! accepted and do nothing.

use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::future::Future;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::SystemTime;

use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{self, CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::{ExecutionResult, rawbytes};
use regex_automata::meta;
use regex_syntax::hir::{Hir, Look};

use crate::backtrack::Backtrack;
use crate::builtin_io::{BROKEN_PIPE_STATUS, gnu_quote, os_error_text};
use crate::fnmatch::fnmatch;
use crate::gnu_regex::{self, Syntax};
use crate::ls::{self, Stat};
use crate::program::findable;
use crate::stop::Watched;

/// Seconds in a day, and nanoseconds in a second: times are nanoseconds
/// since the epoch.
const DAY: i128 = 86_400;
const NANOS: i128 = 1_000_000_000;

/// The most bytes of file names one `-exec ... +` command takes: Windows
/// limits a command line to 32767 characters.
const MAX_BATCH: usize = 30_000;

/// GNU's usage text.
const USAGE: &str = "Usage: find [-H] [-L] [-P] [-Olevel] [-D debugopts] [path...] [expression]

Default path is the current directory; default expression is -print.
Expression may consist of: operators, options, tests, and actions.

Operators (decreasing precedence; -and is implicit where no others are given):
      ( EXPR )   ! EXPR   -not EXPR   EXPR1 -a EXPR2   EXPR1 -and EXPR2
      EXPR1 -o EXPR2   EXPR1 -or EXPR2   EXPR1 , EXPR2

Positional options (always true):
      -daystart -follow -nowarn -regextype -warn

Normal options (always true, specified before other expressions):
      -depth -files0-from FILE -maxdepth LEVELS -mindepth LEVELS
      -mount -noleaf -xdev -ignore_readdir_race -noignore_readdir_race

Tests (N can be +N or -N or N):
      -amin N -anewer FILE -atime N -cmin N -cnewer FILE -context CONTEXT
      -ctime N -empty -false -fstype TYPE -gid N -group NAME -ilname PATTERN
      -iname PATTERN -inum N -iwholename PATTERN -iregex PATTERN
      -links N -lname PATTERN -mmin N -mtime N -name PATTERN -newer FILE
      -newerXY REFERENCE -nouser -nogroup -path PATTERN -perm [-/]MODE
      -regex PATTERN -readable -writable -executable
      -wholename PATTERN -size N[bcwkMG] -true -type [bcdpflsD] -uid N
      -used N -user NAME -xtype [bcdpfls]

Actions:
      -delete -print0 -printf FORMAT -fprintf FILE FORMAT -print
      -fprint0 FILE -fprint FILE -ls -fls FILE -prune -quit
      -exec COMMAND ; -exec COMMAND {} + -ok COMMAND ;
      -execdir COMMAND ; -execdir COMMAND {} + -okdir COMMAND ;

Other common options:
      --help                   display this help and exit
      --version                output version information and exit


In -newerXY, XY stands for the combination [aBcm][aBcmt]; see find(1).

";

/// The regular expression syntaxes `-regextype` names, in GNU's order.
const REGEX_TYPES: &[(&str, RegexType)] = &[
    ("findutils-default", RegexType::Emacs),
    ("awk", RegexType::Extended),
    ("ed", RegexType::Basic),
    ("egrep", RegexType::Extended),
    ("emacs", RegexType::Emacs),
    ("gnu-awk", RegexType::Extended),
    ("grep", RegexType::Basic),
    ("posix-awk", RegexType::Extended),
    ("posix-basic", RegexType::Basic),
    ("posix-egrep", RegexType::Extended),
    ("posix-extended", RegexType::Extended),
    ("posix-minimal-basic", RegexType::Basic),
    ("sed", RegexType::Basic),
];

/// A failure that ends `find` before it walks: the whole text for standard
/// error, each line with its `find: ` prefix.
#[derive(Debug)]
struct Fatal(String);

fn fatal(message: impl std::fmt::Display) -> Fatal {
    Fatal(format!("find: {message}\n"))
}

/// A file name quoted for a message.
fn quoted(name: &str) -> String {
    gnu_quote(&rawbytes::encode(name))
}

/// An error's text as GNU prints it.
fn error_text(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotADirectory => "Not a directory".into(),
        io::ErrorKind::DirectoryNotEmpty => "Directory not empty".into(),
        _ => os_error_text(e),
    }
}

/// Nanoseconds since the epoch.
fn nanos(t: SystemTime) -> i128 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => i128::try_from(d.as_nanos()).unwrap_or(i128::MAX),
        Err(e) => -i128::try_from(e.duration().as_nanos()).unwrap_or(i128::MAX),
    }
}

/// A comparison `+N`, `-N` or `N` asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cmp {
    Lt,
    Eq,
    Gt,
}

impl Cmp {
    /// The comparison a leading `+` or `-` asks for, and the rest.
    fn split(text: &str) -> (Cmp, &str) {
        match text.as_bytes().first() {
            Some(b'+') => (Cmp::Gt, &text[1..]),
            Some(b'-') => (Cmp::Lt, &text[1..]),
            _ => (Cmp::Eq, text),
        }
    }

    fn holds(self, limit: u64, value: u64) -> bool {
        match self {
            Cmp::Gt => value > limit,
            Cmp::Lt => value < limit,
            Cmp::Eq => value == limit,
        }
    }
}

/// One of a file's times.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Which {
    Access,
    Birth,
    Change,
    Modify,
}

/// Which symbolic links are followed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Follow {
    /// `-P`, the default.
    Never,
    /// `-H`: the starting points only.
    Args,
    /// `-L` or `-follow`.
    Always,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RegexType {
    /// GNU Emacs syntax, `find`'s default: BRE with `+` and `?` as operators.
    Emacs,
    Basic,
    Extended,
}

/// A compiled `-regex`: it must match the whole path.
enum PathRegex {
    Automata(meta::Regex),
    Backtrack(Backtrack),
}

impl PathRegex {
    fn new(pattern: &str, syntax: RegexType, fold: bool) -> Result<PathRegex, String> {
        let text = if syntax == RegexType::Emacs { emacs_to_basic(pattern) } else { pattern.to_string() };
        let kind = if syntax == RegexType::Extended { Syntax::Extended } else { Syntax::Basic };
        let parsed = gnu_regex::parse_sed(&text, kind, fold, false)?;
        let hir = Hir::concat(vec![Hir::look(Look::Start), parsed.hir, Hir::look(Look::End)]);
        if parsed.backrefs {
            return Ok(PathRegex::Backtrack(Backtrack::new(&hir, fold)));
        }
        meta::Regex::builder().build_from_hir(&hir).map(PathRegex::Automata).map_err(|e| e.to_string())
    }

    fn is_match(&self, hay: &[u8]) -> bool {
        match self {
            PathRegex::Automata(re) => re.is_match(hay),
            PathRegex::Backtrack(b) => b.search(hay, 0, hay.len()).is_some(),
        }
    }
}

/// An Emacs pattern in GNU BRE: the same but for `+` and `?`, operators
/// bare in Emacs and escaped in BRE.
fn emacs_to_basic(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 4);
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => match chars.get(i + 1) {
                Some(&c @ ('+' | '?')) => {
                    out.push(c);
                    i += 2;
                }
                Some(&c) => {
                    out.push('\\');
                    out.push(c);
                    i += 2;
                }
                None => {
                    out.push('\\');
                    i += 1;
                }
            },
            c @ ('+' | '?') => {
                out.push('\\');
                out.push(c);
                i += 1;
            }
            '[' => {
                // A bracket expression is copied as it is.
                let start = i;
                i += 1;
                if chars.get(i) == Some(&'^') {
                    i += 1;
                }
                if chars.get(i) == Some(&']') {
                    i += 1;
                }
                while i < chars.len() && chars[i] != ']' {
                    if chars[i] == '[' && matches!(chars.get(i + 1), Some(':' | '.' | '=')) {
                        let close = chars[i + 1];
                        let mut j = i + 2;
                        while j + 1 < chars.len() && (chars[j] != close || chars[j + 1] != ']') {
                            j += 1;
                        }
                        i = j + 2;
                    } else {
                        i += 1;
                    }
                }
                i = (i + 1).min(chars.len());
                out.extend(&chars[start..i]);
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// How `-perm` compares.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PermKind {
    /// `MODE`: exactly these bits.
    Exact,
    /// `-MODE`: all of these bits.
    All,
    /// `/MODE`: any of these bits.
    Any,
}

/// Where an action writes.
#[derive(Clone, Copy, Debug)]
enum Out {
    Stdout,
    Stderr,
    File(usize),
}

/// A piece of a `-printf` format.
#[derive(Debug)]
enum Segment {
    Plain(Vec<u8>),
    /// Text, then the end of the format (`\c`).
    Stop(Vec<u8>),
    /// `%` with its flags, width and precision, its letter and, for `%A`,
    /// `%B`, `%C` and `%T`, the time letter.
    Directive {
        spec: String,
        conv: char,
        aux: char,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExecKind {
    Exec,
    ExecDir,
    Ok,
    OkDir,
}

/// `-exec` and its kin.
#[derive(Debug)]
struct Exec {
    kind: ExecKind,
    /// The command's words; with `+`, without the final `{}`.
    words: Vec<String>,
    /// Ended by `+`: file names are gathered into one command.
    multiple: bool,
    batch: Vec<String>,
    batch_len: usize,
    batch_dir: Option<PathBuf>,
}

impl Exec {
    fn in_dir(&self) -> bool {
        matches!(self.kind, ExecKind::ExecDir | ExecKind::OkDir)
    }
}

/// A test or an action.
enum Test {
    True,
    False,
    Name {
        pattern: Vec<char>,
        fold: bool,
    },
    Path {
        pattern: Vec<char>,
        fold: bool,
    },
    LinkName {
        pattern: Vec<char>,
        fold: bool,
    },
    Regex(Box<PathRegex>),
    Type {
        letters: Vec<char>,
        xtype: bool,
    },
    Size {
        cmp: Cmp,
        n: u64,
        unit: u64,
    },
    /// `-atime` and kin: `reference` and the comparison as GNU's
    /// `pred_timewindow` takes them.
    Window {
        which: Which,
        cmp: Cmp,
        reference: i128,
        window: i128,
    },
    Newer {
        which: Which,
        reference: i128,
    },
    Used {
        cmp: Cmp,
        reference: i128,
    },
    Empty,
    Readable,
    Writable,
    Executable,
    Links(Cmp, u64),
    Inum(Cmp, u64),
    Uid(Cmp, u64),
    Gid(Cmp, u64),
    User(String),
    Group(String),
    NoUser,
    NoGroup,
    SameFile {
        dev: u64,
        ino: u64,
    },
    Perm {
        kind: PermKind,
        file: u32,
        dir: u32,
    },
    FsType(String),
    Prune,
    Quit,
    Delete,
    Print {
        out: Out,
        zero: bool,
    },
    Printf {
        out: Out,
        format: Vec<Segment>,
    },
    Ls(Out),
    Exec(Box<Exec>),
}

impl Test {
    /// Whether it stands in for the default `-print`.
    fn prints(&self) -> bool {
        matches!(self, Test::Print { .. } | Test::Printf { .. } | Test::Ls(_) | Test::Exec(_) | Test::Delete)
    }
}

/// A token of the expression as typed.
enum Kind {
    Primary(Option<Box<Test>>),
    Not,
    And,
    Or,
    Comma,
    Open,
    Close,
}

struct Tok {
    kind: Kind,
    name: String,
    /// Added by `find`, not typed.
    artificial: bool,
}

impl Tok {
    fn new(kind: Kind, name: &str, artificial: bool) -> Tok {
        Tok { kind, name: name.to_string(), artificial }
    }

    /// GNU's precedence: higher binds tighter.
    fn prec(&self) -> u8 {
        match self.kind {
            Kind::Comma => 1,
            Kind::Or => 2,
            Kind::And => 3,
            Kind::Not => 4,
            _ => 0,
        }
    }

    fn is_operator(&self) -> bool {
        matches!(self.kind, Kind::Not | Kind::And | Kind::Or | Kind::Comma)
    }
}

/// The expression tree.
enum Expr {
    Test(Box<Test>),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Comma(Box<Expr>, Box<Expr>),
}

impl Expr {
    /// Every `-exec`-like action, left to right.
    fn execs<'e>(&'e mut self, all: &mut Vec<&'e mut Exec>) {
        match self {
            Expr::Test(t) => {
                if let Test::Exec(x) = &mut **t {
                    all.push(x);
                }
            }
            Expr::Not(a) => a.execs(all),
            Expr::And(a, b) | Expr::Or(a, b) | Expr::Comma(a, b) => {
                a.execs(all);
                b.execs(all);
            }
        }
    }
}

/// Builds the tree from the tokens as GNU's `get_expr` and `scan_rest` do,
/// with their messages.
struct TreeBuilder {
    toks: Vec<Tok>,
    at: usize,
}

impl TreeBuilder {
    fn get_expr(&mut self, prev_prec: u8, prev: Option<usize>) -> Result<Expr, Fatal> {
        let Some(this) = self.toks.get(self.at) else { return Err(fatal("invalid expression")) };
        let expr = match this.kind {
            Kind::And | Kind::Or | Kind::Comma => {
                return Err(fatal(format!("invalid expression; you have used a binary operator '{}' with nothing before it.", this.name)));
            }
            Kind::Close => {
                let Some(p) = prev else {
                    return Err(fatal(format!("invalid expression: expected expression before closing parentheses '{}'.", this.name)));
                };
                let p = &self.toks[p];
                if p.is_operator() && !this.artificial {
                    return Err(fatal(format!("expected an expression between '{}' and ')'", p.name)));
                }
                if this.artificial {
                    return Err(fatal(format!("expected an expression after '{}'", p.name)));
                }
                return Err(fatal("invalid expression; you have too many ')'"));
            }
            Kind::Primary(_) => {
                let Kind::Primary(test) = &mut self.toks[self.at].kind else { unreachable!() };
                let test = test.take().expect("a primary is read once");
                self.at += 1;
                Expr::Test(test)
            }
            Kind::Not => {
                let me = self.at;
                self.at += 1;
                Expr::Not(Box::new(self.get_expr(4, Some(me))?))
            }
            Kind::Open => {
                let me = self.at;
                if self.toks.get(me + 1).is_none_or(|n| n.artificial) {
                    return Err(fatal(format!(
                        "invalid expression; expected to find a ')' but didn't see one. Perhaps you need an extra predicate after '{}'",
                        this.name
                    )));
                }
                self.at += 1;
                if matches!(self.toks[self.at].kind, Kind::Close) {
                    if self.toks[me].artificial {
                        return Err(fatal(format!(
                            "invalid expression: expected expression before closing parentheses '{}'.",
                            self.toks[self.at].name
                        )));
                    }
                    return Err(fatal("invalid expression; empty parentheses are not allowed."));
                }
                let inner = self.get_expr(0, Some(me))?;
                if !self.toks.get(self.at).is_some_and(|t| matches!(t.kind, Kind::Close)) {
                    return Err(fatal("invalid expression; I was expecting to find a ')' somewhere but did not see one."));
                }
                self.at += 1;
                inner
            }
        };
        match self.toks.get(self.at) {
            Some(t) if t.prec() > prev_prec => self.scan_rest(expr, prev_prec),
            _ => Ok(expr),
        }
    }

    fn scan_rest(&mut self, head: Expr, prev_prec: u8) -> Result<Expr, Fatal> {
        let mut tree = head;
        while let Some(t) = self.toks.get(self.at) {
            if t.prec() <= prev_prec {
                break;
            }
            let op = self.at;
            let prec = t.prec();
            let make: fn(Box<Expr>, Box<Expr>) -> Expr = match t.kind {
                Kind::And => Expr::And,
                Kind::Or => Expr::Or,
                Kind::Comma => Expr::Comma,
                Kind::Close => return Ok(tree),
                _ => return Err(fatal("invalid expression")),
            };
            self.at += 1;
            let right = self.get_expr(prec, Some(op))?;
            tree = make(Box::new(tree), Box::new(right));
        }
        Ok(tree)
    }
}

/// GNU's `looks_like_expression`: whether `arg` starts the expression
/// rather than naming a file; `leading` while reading starting points.
fn looks_like_expression(arg: &str, leading: bool) -> bool {
    match arg.as_bytes() {
        [b'-', _, ..] => true,
        [b')' | b',', rest @ ..] => rest.is_empty() && !leading,
        [b'!' | b'(', rest @ ..] => rest.is_empty(),
        _ => false,
    }
}

/// What a word of the expression is, as GNU's parser table classes it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Option,
    Positional,
    Punctuation,
    Test,
    Action,
}

/// The class of a primary named without its first `-`.
fn class_of(key: &str) -> Option<Class> {
    Some(match key {
        "d"
        | "depth"
        | "files0-from"
        | "ignore_readdir_race"
        | "maxdepth"
        | "mindepth"
        | "mount"
        | "noleaf"
        | "noignore_readdir_race"
        | "xdev"
        | "help"
        | "-help"
        | "version"
        | "-version" => Class::Option,
        "daystart" | "follow" | "nowarn" | "regextype" | "warn" => Class::Positional,
        "!" | "not" | "(" | ")" | "," | "a" | "and" | "o" | "or" => Class::Punctuation,
        "amin" | "anewer" | "atime" | "cmin" | "cnewer" | "ctime" | "context" | "empty" | "executable" | "false" | "fstype" | "gid"
        | "group" | "ilname" | "iname" | "inum" | "ipath" | "iregex" | "iwholename" | "links" | "lname" | "mmin" | "mtime" | "name"
        | "newer" | "nogroup" | "nouser" | "path" | "perm" | "readable" | "regex" | "samefile" | "size" | "true" | "type" | "uid"
        | "used" | "user" | "wholename" | "writable" | "xtype" => Class::Test,
        "delete" | "exec" | "execdir" | "fls" | "fprint" | "fprint0" | "fprintf" | "ls" | "ok" | "okdir" | "print" | "print0"
        | "printf" | "prune" | "quit" => Class::Action,
        _ => return None,
    })
}

/// What `find` needs from the shell to read its command line.
struct Host {
    /// The shell's working directory.
    base: PathBuf,
    tz: jiff::tz::TimeZone,
    now: SystemTime,
}

impl Host {
    /// @param name: a path as written; `/c/dir` is `C:/dir`, as the shell reads it.
    fn path(&self, name: &str) -> PathBuf {
        let name = rawbytes::lossy(name);
        let path = Path::new(name.as_ref());
        brush_core::sys::fs::msys_drive_path(path).unwrap_or_else(|| self.base.join(path))
    }

    /// @param t: nanoseconds since the Unix epoch.
    fn zoned(&self, t: i128) -> Option<jiff::Zoned> {
        Some(jiff::Timestamp::from_nanosecond(t).ok()?.to_zoned(self.tz.clone()))
    }
}

/// Global options.
struct Options {
    maxdepth: usize,
    mindepth: usize,
    /// Each directory after its entries (`-depth`, `-delete`).
    depth_first: bool,
    explicit_depth: bool,
    follow: Follow,
    xdev: bool,
    warnings: bool,
    regex: RegexType,
    /// GNU's `cur_day_start`: a day before now, or the start of tomorrow
    /// after `-daystart`.
    day_start: i128,
    full_days: bool,
    files0_from: Option<String>,
}

/// A command line read.
enum Parsed {
    Run(Box<Program>),
    Help,
    Version,
}

struct Program {
    starts: Vec<String>,
    expr: Expr,
    o: Options,
    files: Vec<BufWriter<File>>,
    /// Whether some `-execdir ... +` gathers names.
    execdir_batches: bool,
}

/// Reads the command line as GNU does.
struct Parser<'a> {
    args: &'a [String],
    at: usize,
    host: &'a Host,
    toks: Vec<Tok>,
    o: Options,
    first_nonoption: Option<String>,
    /// Warnings so far, each line `find: `-prefixed.
    messages: String,
    files: Vec<(PathBuf, BufWriter<File>)>,
}

/// Reads `args`; returns the warnings to print, then the result.
fn parse(args: &[String], host: &Host) -> (String, Result<Parsed, Fatal>) {
    let now = nanos(host.now);
    let mut p = Parser {
        args,
        at: 0,
        host,
        toks: Vec::new(),
        o: Options {
            maxdepth: usize::MAX,
            mindepth: 0,
            depth_first: false,
            explicit_depth: false,
            follow: Follow::Never,
            xdev: false,
            warnings: false,
            regex: RegexType::Emacs,
            day_start: now - DAY * NANOS,
            full_days: false,
            files0_from: None,
        },
        first_nonoption: None,
        messages: String::new(),
        files: Vec::new(),
    };
    let result = p.run();
    (p.messages, result)
}

impl Parser<'_> {
    fn warn(&mut self, text: impl std::fmt::Display) {
        self.messages.push_str(&format!("find: {text}\n"));
    }

    fn arg(&mut self) -> Option<String> {
        let a = self.args.get(self.at)?.clone();
        self.at += 1;
        Some(a)
    }

    /// Adds a token, with the implicit `-a` GNU puts before a primary, `!`
    /// or `(` that follows a primary or `)`.
    fn push(&mut self, kind: Kind) {
        let joins = matches!(kind, Kind::Primary(_) | Kind::Not | Kind::Open);
        if joins && self.toks.last().is_some_and(|t| matches!(t.kind, Kind::Primary(_) | Kind::Close)) {
            self.toks.push(Tok::new(Kind::And, "-a", false));
        }
        self.toks.push(Tok::new(kind, "", false));
    }

    fn primary(&mut self, test: Test) -> Result<bool, Fatal> {
        self.push(Kind::Primary(Some(Box::new(test))));
        Ok(true)
    }

    /// GNU's `parse_noop`: an option stands in the expression as `-true`.
    fn noop(&mut self) -> Result<bool, Fatal> {
        self.primary(Test::True)
    }

    fn run(&mut self) -> Result<Parsed, Fatal> {
        while let Some(a) = self.args.get(self.at) {
            match a.as_str() {
                "-H" => self.o.follow = Follow::Args,
                "-L" => self.o.follow = Follow::Always,
                "-P" => self.o.follow = Follow::Never,
                "--" => {
                    self.at += 1;
                    break;
                }
                "-D" => {
                    if self.at + 1 >= self.args.len() {
                        return Err(Fatal("find: Missing argument after the -D option.\nTry 'find --help' for more information.\n".into()));
                    }
                    self.at += 1;
                }
                a if a.starts_with("-O") => {}
                _ => break,
            }
            self.at += 1;
        }
        let mut starts = Vec::new();
        while let Some(a) = self.args.get(self.at).filter(|a| !looks_like_expression(a, true)) {
            starts.push(a.clone());
            self.at += 1;
        }
        self.toks.push(Tok::new(Kind::Open, "(", true));
        while let Some(arg) = self.args.get(self.at).cloned() {
            if !looks_like_expression(&arg, false) {
                let mut text = format!("find: paths must precede expression: `{arg}'\n");
                if fs::symlink_metadata(self.host.path(&arg)).is_ok() {
                    let last = self.toks.last().map_or("", |t| t.name.as_str());
                    text.push_str(&format!("find: possible unquoted pattern after predicate `{last}'?\n"));
                }
                return Err(Fatal(text));
            }
            let newer_xy = arg.starts_with("-newer") && arg.len() == 8;
            let key = arg.strip_prefix('-').unwrap_or(&arg).to_string();
            let class = if newer_xy {
                Class::Test
            } else {
                let Some(class) = class_of(&key) else {
                    return Err(fatal(format!("unknown predicate `{arg}'")));
                };
                if arg.starts_with('-') && matches!(key.as_str(), "!" | "," | "(" | ")") {
                    self.warn(format!(
                        "warning: operator '{arg}' (with leading dash '-') will no longer be accepted in future findutils releases!"
                    ));
                }
                class
            };
            match class {
                Class::Positional => {}
                Class::Option => {
                    if let Some(first) = &self.first_nonoption
                        && self.o.warnings
                    {
                        let first = first.clone();
                        self.warn(format!(
                            "warning: you have specified the global option {arg} after the argument {first}, but global options are not positional, i.e., {arg} affects tests specified before it as well as those specified after it.  Please specify global options before other arguments."
                        ));
                    }
                }
                _ => {
                    if self.first_nonoption.is_none() {
                        self.first_nonoption = Some(arg.clone());
                    }
                }
            }
            if !newer_xy {
                self.at += 1;
            }
            let before = self.at;
            let done = if newer_xy { self.newer_xy(&arg)? } else { self.predicate(&key, &arg)? };
            match done {
                Some(Stop::Help) => return Ok(Parsed::Help),
                Some(Stop::Version) => return Ok(Parsed::Version),
                None => {}
                Some(Stop::Invalid) => {
                    return Err(match self.args.get(self.at) {
                        Some(_) if newer_xy && self.at == before => fatal(format!("invalid predicate `{arg}'")),
                        Some(a) => fatal(format!("invalid argument `{a}' to `{arg}'")),
                        None => fatal(format!("missing argument to `{arg}'")),
                    });
                }
            }
            if let Some(last) = self.toks.last_mut() {
                last.name = arg.clone();
            }
        }
        // The tree: `( expression ) -print` unless an action prints.
        if self.toks.len() == 1 {
            self.toks.clear();
            self.push(Kind::Primary(Some(Box::new(Test::Print { out: Out::Stdout, zero: false }))));
            if let Some(last) = self.toks.last_mut() {
                last.name = "-print".into();
            }
        } else if self.toks.iter().any(|t| matches!(&t.kind, Kind::Primary(Some(t)) if t.prints())) {
            self.toks.remove(0);
        } else {
            // `( expression ) -a -print`: the `-a` comes as after any `)`.
            self.toks.push(Tok::new(Kind::Close, ")", true));
            self.push(Kind::Primary(Some(Box::new(Test::Print { out: Out::Stdout, zero: false }))));
            if let Some(last) = self.toks.last_mut() {
                last.name = "-print".into();
                last.artificial = true;
            }
        }
        let has = |toks: &[Tok], f: fn(&Test) -> bool| toks.iter().any(|t| matches!(&t.kind, Kind::Primary(Some(test)) if f(test)));
        if has(&self.toks, |t| matches!(t, Test::Delete)) && has(&self.toks, |t| matches!(t, Test::Prune)) && !self.o.explicit_depth {
            return Err(fatal(
                "The -delete action automatically turns on -depth, but -prune does nothing when -depth is in effect.  If you want to carry on anyway, just explicitly use the -depth option.",
            ));
        }
        let execdir_batches = has(&self.toks, |t| matches!(t, Test::Exec(x) if x.multiple && x.in_dir()));
        let mut builder = TreeBuilder { toks: std::mem::take(&mut self.toks), at: 0 };
        let expr = builder.get_expr(0, None)?;
        if let Some(left) = builder.toks.get(builder.at) {
            if matches!(left.kind, Kind::Close) {
                return Err(fatal("you have too many ')'"));
            }
            return Err(fatal(format!("unexpected extra predicate '{}'", left.name)));
        }
        let o = std::mem::replace(
            &mut self.o,
            Options {
                maxdepth: 0,
                mindepth: 0,
                depth_first: false,
                explicit_depth: false,
                follow: Follow::Never,
                xdev: false,
                warnings: false,
                regex: RegexType::Emacs,
                day_start: 0,
                full_days: false,
                files0_from: None,
            },
        );
        let files = std::mem::take(&mut self.files).into_iter().map(|(_, w)| w).collect();
        Ok(Parsed::Run(Box::new(Program { starts, expr, o, files, execdir_batches })))
    }

    /// Reads one primary after its name; `Some(Stop::Invalid)` when its
    /// argument is missing or bad (GNU then says which).
    fn predicate(&mut self, key: &str, name: &str) -> Result<Option<Stop>, Fatal> {
        let ok = match key {
            "help" | "-help" => return Ok(Some(Stop::Help)),
            "version" | "-version" => return Ok(Some(Stop::Version)),
            "d" => {
                if self.o.warnings {
                    self.warn(
                        "warning: the -d option is deprecated; please use -depth instead, because the latter is a POSIX-compliant feature.",
                    );
                }
                self.o.depth_first = true;
                self.o.explicit_depth = true;
                self.noop()?
            }
            "depth" => {
                self.o.depth_first = true;
                self.o.explicit_depth = true;
                self.noop()?
            }
            "files0-from" => match self.arg() {
                Some(file) => {
                    self.o.files0_from = Some(file);
                    true
                }
                None => false,
            },
            "ignore_readdir_race" | "noignore_readdir_race" | "noleaf" => self.noop()?,
            "maxdepth" | "mindepth" => {
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let depth = (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse::<usize>().ok()).flatten();
                let Some(depth) = depth else {
                    return Err(fatal(format!("Expected a positive decimal integer argument to {name}, but got {}", quoted(&text))));
                };
                if key == "maxdepth" {
                    self.o.maxdepth = depth;
                } else {
                    self.o.mindepth = depth;
                }
                self.noop()?
            }
            "mount" | "xdev" => {
                self.o.xdev = true;
                self.noop()?
            }
            "daystart" => {
                if !self.o.full_days {
                    let tomorrow = self.o.day_start + DAY * NANOS;
                    let whole = tomorrow.div_euclid(NANOS) * NANOS;
                    let into_day = self.host.zoned(whole).map_or(whole.div_euclid(NANOS).rem_euclid(DAY), |z| {
                        i128::from(z.hour()) * 3600 + i128::from(z.minute()) * 60 + i128::from(z.second())
                    });
                    self.o.day_start = whole - into_day * NANOS;
                    self.o.full_days = true;
                }
                true
            }
            "follow" => {
                self.o.follow = Follow::Always;
                self.noop()?
            }
            "nowarn" => {
                self.o.warnings = false;
                self.noop()?
            }
            "warn" => {
                self.o.warnings = true;
                self.noop()?
            }
            "regextype" => {
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let Some(&(_, kind)) = REGEX_TYPES.iter().find(|(n, _)| *n == text) else {
                    let valid: Vec<String> = REGEX_TYPES.iter().map(|(n, _)| quoted(n)).collect();
                    return Err(fatal(format!("Unknown regular expression type {}; valid types are {}.", quoted(&text), valid.join(", "))));
                };
                self.o.regex = kind;
                self.noop()?
            }
            "!" | "not" => {
                self.push(Kind::Not);
                true
            }
            "(" => {
                self.push(Kind::Open);
                true
            }
            ")" => {
                self.toks.push(Tok::new(Kind::Close, "", false));
                true
            }
            "," => {
                self.toks.push(Tok::new(Kind::Comma, "", false));
                true
            }
            "a" | "and" => {
                self.toks.push(Tok::new(Kind::And, "", false));
                true
            }
            "o" | "or" => {
                self.toks.push(Tok::new(Kind::Or, "", false));
                true
            }
            "true" => self.primary(Test::True)?,
            "false" => self.primary(Test::False)?,
            "name" | "iname" => {
                let Some(pattern) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                if self.o.warnings && pattern.contains('/') && pattern != "/" {
                    let alt = if key == "name" { "-wholename" } else { "-iwholename" };
                    self.warn(format!(
                        "warning: {} matches against basenames only, but the given pattern contains a directory separator ({}), thus the expression will evaluate to false all the time.  Did you mean {}?",
                        quoted(name),
                        quoted("/"),
                        quoted(alt)
                    ));
                }
                self.primary(Test::Name { pattern: pattern.chars().collect(), fold: key == "iname" })?
            }
            "path" | "wholename" | "ipath" | "iwholename" => {
                let Some(pattern) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                self.primary(Test::Path { pattern: pattern.chars().collect(), fold: key.starts_with('i') })?
            }
            "lname" | "ilname" => {
                let Some(pattern) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                self.primary(Test::LinkName { pattern: pattern.chars().collect(), fold: key == "ilname" })?
            }
            "regex" | "iregex" => {
                let Some(pattern) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let re = PathRegex::new(&pattern, self.o.regex, key == "iregex").map_err(fatal)?;
                self.primary(Test::Regex(Box::new(re)))?
            }
            "type" | "xtype" => {
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let letters = type_letters(&text, name)?;
                self.primary(Test::Type { letters, xtype: key == "xtype" })?
            }
            "size" => {
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let test = size_test(&text)?;
                self.primary(test)?
            }
            "empty" => self.primary(Test::Empty)?,
            "readable" => self.primary(Test::Readable)?,
            "writable" => self.primary(Test::Writable)?,
            "executable" => self.primary(Test::Executable)?,
            "nouser" => self.primary(Test::NoUser)?,
            "nogroup" => self.primary(Test::NoGroup)?,
            "links" | "inum" | "uid" | "gid" => {
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let (cmp, digits) = Cmp::split(&text);
                let Some(n) = number(digits) else {
                    self.at -= 1;
                    return Ok(Some(Stop::Invalid));
                };
                let test = match key {
                    "links" => Test::Links(cmp, n),
                    "inum" => Test::Inum(cmp, n),
                    "uid" => Test::Uid(cmp, n),
                    _ => Test::Gid(cmp, n),
                };
                self.primary(test)?
            }
            "user" | "group" => {
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                if text.is_empty() {
                    let what = if key == "user" { "user name or UID" } else { "group name or GID" };
                    return Err(fatal(format!("invalid {what} argument to -{key}: {}", quoted(&text))));
                }
                self.primary(if key == "user" { Test::User(text) } else { Test::Group(text) })?
            }
            "perm" => {
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let test = self.perm(&text)?;
                self.primary(test)?
            }
            "newer" | "anewer" | "cnewer" => {
                let Some(file) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let reference = self.file_time(&file, Which::Modify)?;
                let which = match key {
                    "anewer" => Which::Access,
                    "cnewer" => Which::Change,
                    _ => Which::Modify,
                };
                self.primary(Test::Newer { which, reference })?
            }
            "atime" | "ctime" | "mtime" | "amin" | "cmin" | "mmin" => {
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let which = match key.as_bytes()[0] {
                    b'a' => Which::Access,
                    b'c' => Which::Change,
                    _ => Which::Modify,
                };
                let minutes = key.ends_with("min");
                let (origin, unit) = if minutes {
                    (self.o.day_start + DAY * NANOS, 60)
                } else if text.starts_with('-') {
                    (self.o.day_start + (DAY - 1) * NANOS, DAY)
                } else {
                    (self.o.day_start, DAY)
                };
                let Some((cmp, reference)) = relative(&text, origin, unit)? else {
                    self.at -= 1;
                    return Ok(Some(Stop::Invalid));
                };
                let window = if minutes { 60 } else { DAY } * NANOS;
                self.primary(Test::Window { which, cmp, reference, window })?
            }
            "used" => {
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let Some((cmp, reference)) = relative(&text, 0, DAY)? else {
                    self.at -= 1;
                    return Ok(Some(Stop::Invalid));
                };
                self.primary(Test::Used { cmp, reference })?
            }
            "samefile" => {
                let Some(file) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let follow = self.o.follow != Follow::Never;
                let stat = ls::win::stat(&self.host.path(&file), follow, false)
                    .map_err(|e| fatal(format!("{}: {}", quoted(&file), error_text(&e))))?;
                self.primary(Test::SameFile { dev: stat.dev, ino: stat.ino })?
            }
            "fstype" => {
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                self.primary(Test::FsType(text))?
            }
            "context" => return Err(fatal("invalid predicate -context: SELinux is not enabled.")),
            "delete" => {
                self.o.depth_first = true;
                self.primary(Test::Delete)?
            }
            "exec" => return self.exec(ExecKind::Exec),
            "execdir" => return self.exec(ExecKind::ExecDir),
            "ok" => return self.exec(ExecKind::Ok),
            "okdir" => return self.exec(ExecKind::OkDir),
            "print" => self.primary(Test::Print { out: Out::Stdout, zero: false })?,
            "print0" => self.primary(Test::Print { out: Out::Stdout, zero: true })?,
            "ls" => self.primary(Test::Ls(Out::Stdout))?,
            "fprint" | "fprint0" | "fls" => {
                let Some(file) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let out = self.output(&file)?;
                self.primary(match key {
                    "fls" => Test::Ls(out),
                    _ => Test::Print { out, zero: key == "fprint0" },
                })?
            }
            "printf" => {
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let format = self.format(&text)?;
                self.primary(Test::Printf { out: Out::Stdout, format })?
            }
            "fprintf" => {
                let Some(file) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let out = self.output(&file)?;
                let Some(text) = self.arg() else { return Ok(Some(Stop::Invalid)) };
                let format = self.format(&text)?;
                self.primary(Test::Printf { out, format })?
            }
            "prune" => self.primary(Test::Prune)?,
            "quit" => self.primary(Test::Quit)?,
            _ => return Err(fatal(format!("unknown predicate `{name}'"))),
        };
        Ok((!ok).then_some(Stop::Invalid))
    }

    /// `-newerXY REFERENCE`.
    fn newer_xy(&mut self, name: &str) -> Result<Option<Stop>, Fatal> {
        let b = name.as_bytes();
        let valid = |c: u8| b"aBcmt".contains(&c);
        if b[6] == b't' || !valid(b[6]) || !valid(b[7]) {
            return Ok(Some(Stop::Invalid));
        }
        self.at += 1;
        let Some(reference) = self.arg() else {
            return Err(fatal(format!("The {} test needs to be followed by an argument", quoted(name))));
        };
        let which = match b[6] {
            b'a' => Which::Access,
            b'B' => Which::Birth,
            b'c' => Which::Change,
            _ => Which::Modify,
        };
        let time = if b[7] == b't' {
            let date = self
                .host
                .zoned(nanos(self.host.now))
                .and_then(|now| parse_datetime::parse_datetime_at_date(now, reference.as_str()).ok()?.as_zoned().cloned());
            let Some(date) = date else {
                return Err(fatal(format!("I cannot figure out how to interpret {} as a date or time", quoted(&reference))));
            };
            date.timestamp().as_nanosecond()
        } else {
            let y = match b[7] {
                b'a' => Which::Access,
                b'B' => Which::Birth,
                b'c' => Which::Change,
                _ => Which::Modify,
            };
            self.file_time(&reference, y)?
        };
        self.primary(Test::Newer { which, reference: time })?;
        Ok(None)
    }

    /// A reference file's time, for `-newer` and kin.
    fn file_time(&self, file: &str, which: Which) -> Result<i128, Fatal> {
        let path = self.host.path(file);
        let follow = self.o.follow != Follow::Never;
        let missing = |e: io::Error| fatal(format!("{}: {}", quoted(file), error_text(&e)));
        let meta = if follow { fs::metadata(&path) } else { fs::symlink_metadata(&path) }.map_err(missing)?;
        let time = match which {
            Which::Access => meta.accessed().ok(),
            Which::Birth => meta.created().ok(),
            Which::Modify => meta.modified().ok(),
            Which::Change => ls::win::stat(&path, follow, false).map_err(missing)?.ctime,
        };
        match time {
            Some(t) => Ok(nanos(t)),
            None => Err(fatal(format!("Cannot obtain birth time of file {}", quoted(file)))),
        }
    }

    /// `-exec` and kin: the command up to `;`, or to `+` after a lone `{}`.
    fn exec(&mut self, kind: ExecKind) -> Result<Option<Stop>, Fatal> {
        let start = self.at;
        let plus_ok = matches!(kind, ExecKind::Exec | ExecKind::ExecDir);
        let in_dir = matches!(kind, ExecKind::ExecDir | ExecKind::OkDir);
        let mut end = start;
        let mut prev_braces = false;
        let mut braces = 0;
        let mut multiple = false;
        while let Some(a) = self.args.get(end) {
            if a == ";" {
                break;
            }
            if plus_ok && prev_braces && a == "+" {
                multiple = true;
                break;
            }
            prev_braces = false;
            if a.contains("{}") {
                prev_braces = a == "{}";
                braces += 1;
                if start == end && in_dir {
                    return Err(fatal(
                        "You may not use {} within the utility name for -execdir and -okdir, because this is a potential security problem.",
                    ));
                }
            }
            end += 1;
        }
        if end == start || end >= self.args.len() {
            // Nothing to run, or no `;`: GNU reads the end of the words.
            self.at = if end == start { start } else { end };
            return Ok(Some(Stop::Invalid));
        }
        if multiple && braces > 1 {
            let suffix = if kind == ExecKind::ExecDir { "dir" } else { "" };
            return Err(fatal(format!("Only one instance of {{}} is supported with -exec{suffix} ... +")));
        }
        let words = self.args[start..if multiple { end - 1 } else { end }].to_vec();
        self.at = end + 1;
        self.primary(Test::Exec(Box::new(Exec { kind, words, multiple, batch: Vec::new(), batch_len: 0, batch_dir: None })))?;
        Ok(None)
    }

    /// Where `-fprint` and kin write: one stream per file however often it
    /// is named.
    fn output(&mut self, file: &str) -> Result<Out, Fatal> {
        match file {
            "/dev/stdout" => return Ok(Out::Stdout),
            "/dev/stderr" => return Ok(Out::Stderr),
            _ => {}
        }
        let path = self.host.path(file);
        if let Some(i) = self.files.iter().position(|(p, _)| *p == path) {
            return Ok(Out::File(i));
        }
        let f = File::create(&path).map_err(|e| fatal(format!("{}: {}", quoted(file), error_text(&e))))?;
        self.files.push((path, BufWriter::new(f)));
        Ok(Out::File(self.files.len() - 1))
    }

    /// GNU's `insert_fprintf`: the format in pieces, with its warnings.
    fn format(&mut self, text: &str) -> Result<Vec<Segment>, Fatal> {
        let f = rawbytes::encode(text).into_owned();
        let mut segments = Vec::new();
        let mut plain = Vec::new();
        let mut i = 0;
        while i < f.len() {
            match f[i] {
                b'\\' => match f.get(i + 1).copied() {
                    Some(b'c') => {
                        segments.push(Segment::Stop(plain));
                        return Ok(segments);
                    }
                    None => {
                        self.warn("warning: escape `\\' followed by nothing at all");
                        plain.push(b'\\');
                        i += 1;
                    }
                    Some(d @ b'0'..=b'7') => {
                        let mut n = u32::from(d - b'0');
                        let mut j = i + 2;
                        while j < f.len() && j < i + 4 && (b'0'..=b'7').contains(&f[j]) {
                            n = n * 8 + u32::from(f[j] - b'0');
                            j += 1;
                        }
                        plain.push((n & 0xff) as u8);
                        i = j;
                    }
                    Some(d) => {
                        let value = match d {
                            b'a' => Some(7),
                            b'b' => Some(8),
                            b'f' => Some(12),
                            b'n' => Some(b'\n'),
                            b'r' => Some(b'\r'),
                            b't' => Some(b'\t'),
                            b'v' => Some(11),
                            b'\\' => Some(b'\\'),
                            _ => None,
                        };
                        match value {
                            Some(v) => plain.push(v),
                            None => {
                                self.warn(format!("warning: unrecognized escape `\\{}'", char::from(d)));
                                plain.extend([b'\\', d]);
                            }
                        }
                        i += 2;
                    }
                },
                b'%' => {
                    if i + 1 >= f.len() {
                        return Err(fatal("error: % at end of format string"));
                    }
                    if f[i + 1] == b'%' {
                        plain.push(b'%');
                        i += 2;
                        continue;
                    }
                    let mut j = i + 1;
                    while j < f.len() && b"-+ #".contains(&f[j]) {
                        j += 1;
                    }
                    while j < f.len() && f[j].is_ascii_digit() {
                        j += 1;
                    }
                    if j < f.len() && f[j] == b'.' {
                        j += 1;
                        while j < f.len() && f[j].is_ascii_digit() {
                            j += 1;
                        }
                    }
                    let spec = String::from_utf8_lossy(&f[i + 1..j]).into_owned();
                    match f.get(j).copied() {
                        Some(k) if b"abcdDfFgGhHiklmMnpPsStuUyYZ%".contains(&k) => {
                            segments.push(Segment::Plain(std::mem::take(&mut plain)));
                            segments.push(Segment::Directive { spec, conv: char::from(k), aux: '\0' });
                            i = j + 1;
                        }
                        Some(k) if b"ABCT".contains(&k) => match f.get(j + 1).copied() {
                            Some(a) => {
                                segments.push(Segment::Plain(std::mem::take(&mut plain)));
                                segments.push(Segment::Directive { spec, conv: char::from(k), aux: char::from(a) });
                                i = j + 2;
                            }
                            None => {
                                self.warn(format!(
                                    "warning: format directive `%{}' should be followed by another character",
                                    char::from(k)
                                ));
                                plain.extend(&f[i..=j]);
                                i = j + 1;
                            }
                        },
                        Some(k) if b"{[(".contains(&k) => {
                            return Err(fatal(format!("error: the format directive `%{}' is reserved for future use", char::from(k))));
                        }
                        Some(k) => {
                            self.warn(format!("warning: unrecognized format directive `%{}'", char::from(k)));
                            plain.extend(&f[i..=j]);
                            i = j + 1;
                        }
                        None => return Err(fatal("error: the format directive `%' is reserved for future use")),
                    }
                }
                c => {
                    plain.push(c);
                    i += 1;
                }
            }
        }
        if !plain.is_empty() {
            segments.push(Segment::Plain(plain));
        }
        Ok(segments)
    }

    /// `-perm MODE`, `-perm -MODE`, `-perm /MODE`.
    fn perm(&mut self, text: &str) -> Result<Test, Fatal> {
        let (kind, body) = match text.as_bytes().first() {
            Some(b'-') => (PermKind::All, &text[1..]),
            Some(b'/') => (PermKind::Any, &text[1..]),
            _ => (PermKind::Exact, text),
        };
        let numeric_plus = text.starts_with('+') && text.as_bytes().get(1).is_some_and(|b| (b'0'..b'8').contains(b));
        let Some(changes) = mode_compile(body).filter(|_| !numeric_plus) else {
            return Err(fatal(format!("invalid file mode {}", quoted(text))));
        };
        let file = mode_adjust(&changes, false);
        let dir = mode_adjust(&changes, true);
        if kind == PermKind::Any && file == 0 && dir == 0 {
            self.warn(format!(
                "warning: you have specified a mode pattern {text} (which is equivalent to /000). The meaning of -perm /000 was changed in 2007 to be consistent with -perm -000; that is, while it used to match no files, it now matches all files. This warning message will be removed in a future findutils release."
            ));
        }
        Ok(Test::Perm { kind, file, dir })
    }
}

/// Why reading a primary stopped short.
enum Stop {
    Help,
    Version,
    /// Its argument is missing or bad.
    Invalid,
}

/// `-type`'s letters, with GNU's checks.
fn type_letters(text: &str, name: &str) -> Result<Vec<char>, Fatal> {
    if text.is_empty() {
        return Err(fatal(format!("Arguments to {name} should contain at least one letter")));
    }
    let chars: Vec<char> = text.chars().collect();
    let mut letters = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            'b' | 'c' | 'd' | 'f' | 'l' | 'p' | 's' => {}
            'D' => {
                return Err(fatal(format!(
                    "{name} {c} is not supported because Solaris doors are not supported on the platform find was compiled on."
                )));
            }
            _ => return Err(fatal(format!("Unknown argument to {name}: {c}"))),
        }
        if letters.contains(&c) {
            return Err(fatal(format!("Duplicate file type '{c}' in the argument list to {name}.")));
        }
        letters.push(c);
        i += 1;
        if i < chars.len() {
            if chars[i] != ',' {
                return Err(fatal(format!("Must separate multiple arguments to {name} using: ','")));
            }
            i += 1;
            if i == chars.len() {
                return Err(fatal(format!("Last file type in list argument to {name} is missing, i.e., list is ending on: ','")));
            }
        }
    }
    Ok(letters)
}

/// `-size N[bcwkMG]`.
fn size_test(text: &str) -> Result<Test, Fatal> {
    let Some(last) = text.chars().last() else { return Err(fatal("invalid null argument to -size")) };
    let (unit, body) = match last {
        'b' => (512, &text[..text.len() - 1]),
        'c' => (1, &text[..text.len() - 1]),
        'w' => (2, &text[..text.len() - 1]),
        'k' => (1024, &text[..text.len() - 1]),
        'M' => (1024 * 1024, &text[..text.len() - 1]),
        'G' => (1024 * 1024 * 1024, &text[..text.len() - 1]),
        '0'..='9' => (512, text),
        c => return Err(fatal(format!("invalid -size type `{c}'"))),
    };
    let (cmp, digits) = Cmp::split(body);
    let Some(n) = number(digits) else { return Err(fatal(format!("Invalid argument `{text}' to -size"))) };
    Ok(Test::Size { cmp, n, unit })
}

/// A decimal number as `xstrtoumax` reads it, whole.
fn number(text: &str) -> Option<u64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok()).flatten()
}

/// GNU's `get_relative_timestamp`: the comparison and reference time for
/// `[+-]N` units before `origin`, the comparison inverted (more days ago is
/// an earlier time). `None` if `text` is not a number.
fn relative(text: &str, origin: i128, unit: i128) -> Result<Option<(Cmp, i128)>, Fatal> {
    let (cmp, rest) = Cmp::split(text);
    let cmp = match cmp {
        Cmp::Gt => Cmp::Lt,
        Cmp::Lt => Cmp::Gt,
        Cmp::Eq => Cmp::Eq,
    };
    let Ok(offset) = rest.trim_start().parse::<f64>() else { return Ok(None) };
    if offset.is_nan() {
        return Err(fatal(format!("invalid not-a-number argument: `{rest}'")));
    }
    let total = offset * unit as f64;
    let seconds = total.trunc();
    let fraction = ((total - seconds) * 1e9) as i128;
    Ok(Some((cmp, origin - (seconds as i128 * NANOS + fraction))))
}

/// One clause of a symbolic mode, or a numeric mode.
#[derive(Debug)]
enum Change {
    Set(u32),
    Symbolic { who: u32, op: char, bits: u32, cap_x: bool, copy: Option<char> },
}

/// GNU's `mode_compile`: `None` if `text` is not a mode.
fn mode_compile(text: &str) -> Option<Vec<Change>> {
    if !text.is_empty() && text.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        let v = u32::from_str_radix(text, 8).ok()?;
        return (v <= 0o7777).then(|| vec![Change::Set(v)]);
    }
    let mut changes = Vec::new();
    for clause in text.split(',') {
        let chars: Vec<char> = clause.chars().collect();
        let mut i = 0;
        let mut who = 0;
        while let Some(&c) = chars.get(i) {
            who |= match c {
                'u' => 0o4700,
                'g' => 0o2070,
                'o' => 0o1007,
                'a' => 0o7777,
                _ => break,
            };
            i += 1;
        }
        if !matches!(chars.get(i), Some('+' | '-' | '=')) {
            return None;
        }
        while let Some(&op) = chars.get(i).filter(|c| matches!(c, '+' | '-' | '=')) {
            i += 1;
            let mut bits = 0;
            let mut cap_x = false;
            let mut copy = None;
            if let Some(&c @ ('u' | 'g' | 'o')) = chars.get(i) {
                copy = Some(c);
                i += 1;
            } else {
                while let Some(&c) = chars.get(i) {
                    bits |= match c {
                        'r' => 0o444,
                        'w' => 0o222,
                        'x' => 0o111,
                        'X' => {
                            cap_x = true;
                            0
                        }
                        's' => 0o6000,
                        't' => 0o1000,
                        _ => break,
                    };
                    i += 1;
                }
            }
            changes.push(Change::Symbolic { who, op, bits, cap_x, copy });
        }
        if i != chars.len() {
            return None;
        }
    }
    Some(changes)
}

/// GNU's `mode_adjust` from 0 with no umask: the bits `changes` give a
/// file (or a directory, for `X`).
fn mode_adjust(changes: &[Change], dir: bool) -> u32 {
    let mut mode = 0u32;
    for change in changes {
        match *change {
            Change::Set(v) => mode = v,
            Change::Symbolic { who, op, bits, cap_x, copy } => {
                let who = if who == 0 { 0o7777 } else { who };
                let mut add = match copy {
                    Some(class) => {
                        let v = match class {
                            'u' => (mode >> 6) & 7,
                            'g' => (mode >> 3) & 7,
                            _ => mode & 7,
                        };
                        v | (v << 3) | (v << 6)
                    }
                    None => bits | if cap_x && (dir || mode & 0o111 != 0) { 0o111 } else { 0 },
                };
                add &= who;
                match op {
                    '+' => mode |= add,
                    '-' => mode &= !add,
                    _ => mode = (mode & !(who & 0o777)) | add,
                }
            }
        }
    }
    mode
}

/// The bits of a mode string such as `-rw-r--r--`.
#[cfg(any(windows, test))]
fn mode_bits(mode: &str) -> u32 {
    mode.chars().skip(1).take(9).enumerate().fold(0, |m, (i, c)| if c == '-' { m } else { m | 1 << (8 - i) })
}

/// GNU's `base_name`: the last component, trailing slashes kept.
fn base_name(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return if path.is_empty() { path } else { "/" };
    }
    match trimmed.rfind('/') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

/// The name `-name` matches: the last component without trailing slashes.
fn match_name(path: &str) -> &str {
    let base = base_name(path);
    let trimmed = base.trim_end_matches('/');
    if trimmed.is_empty() { base } else { trimmed }
}

/// `%h`: the leading directories, or `.`.
fn leading_dirs(path: &str) -> String {
    let mut end = path.len();
    while end > 1 && path.as_bytes()[end - 1] == b'/' {
        end -= 1;
    }
    let p = &path[..end];
    match p.rfind('/') {
        None => ".".into(),
        Some(i) => p[..i].to_string(),
    }
}

/// A child's path: GNU's fts adds no `/` after one already there.
fn join_path(parent: &str, name: &str) -> String {
    if parent.ends_with('/') || parent.ends_with('\\') { format!("{parent}{name}") } else { format!("{parent}/{name}") }
}

/// A file being considered, its status read when first needed.
struct Entry {
    path: String,
    fs: PathBuf,
    depth: usize,
    /// The length of its starting point in `path`.
    start_len: usize,
    /// Whether a symbolic link here is followed.
    follow: bool,
    lmeta: Metadata,
    fmeta: Option<Option<Metadata>>,
    stat: Option<(bool, Option<Stat>)>,
}

impl Entry {
    /// The status as `find` sees it: the link's target when followed.
    fn meta(&mut self) -> &Metadata {
        if self.follow && self.lmeta.file_type().is_symlink() {
            if self.fmeta.is_none() {
                self.fmeta = Some(fs::metadata(&self.fs).ok());
            }
            if let Some(Some(m)) = &self.fmeta {
                return m;
            }
        }
        &self.lmeta
    }

    /// The status `-xtype` reads: the other choice for a symbolic link.
    fn other_meta(&mut self) -> Metadata {
        if !self.lmeta.file_type().is_symlink() || self.follow {
            return self.lmeta.clone();
        }
        fs::metadata(&self.fs).unwrap_or_else(|_| self.lmeta.clone())
    }

    fn is_dir(&mut self) -> bool {
        self.meta().is_dir()
    }

    /// The Windows status `ls` reads; `owner` when names are needed.
    fn stat(&mut self, owner: bool) -> Option<&Stat> {
        let stale = match &self.stat {
            Some((had_owner, _)) => owner && !had_owner,
            None => true,
        };
        if stale {
            self.stat = Some((owner, ls::win::stat(&self.fs, self.follow, owner).ok()));
        }
        self.stat.as_ref().and_then(|(_, s)| s.as_ref())
    }

    fn time(&mut self, which: Which) -> i128 {
        let t = match which {
            Which::Access => self.meta().accessed().ok(),
            Which::Birth => self.meta().created().ok(),
            Which::Modify => self.meta().modified().ok(),
            Which::Change => self.stat(false).and_then(|s| s.ctime),
        };
        t.map_or(0, nanos)
    }

    fn mode_string(&mut self) -> String {
        let m = self.meta().clone();
        #[cfg(unix)]
        let stat = ls::win::from_metadata(&m, false);
        #[cfg(windows)]
        let stat =
            Stat { is_dir: m.is_dir(), is_symlink: m.file_type().is_symlink(), readonly: m.permissions().readonly(), ..Stat::default() };
        ls::stat_mode_string(&stat, ls::exec_extension(&rawbytes::encode(match_name(&self.path))))
    }

    /// The permission bits `-perm` and `%m` read, set-id and sticky bits
    /// included where the file system has them.
    fn perm_bits(&mut self) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            self.meta().mode() & 0o7777
        }
        #[cfg(windows)]
        mode_bits(&self.mode_string())
    }
}

/// The letter `-type` and `%y` give a status.
fn type_letter(m: &Metadata) -> char {
    let t = m.file_type();
    if t.is_symlink() {
        'l'
    } else if t.is_dir() {
        'd'
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if t.is_fifo() {
                return 'p';
            } else if t.is_socket() {
                return 's';
            } else if t.is_block_device() {
                return 'b';
            } else if t.is_char_device() {
                return 'c';
            }
        }
        'f'
    }
}

/// A `printf` conversion's flags, width and precision.
#[derive(Default)]
struct Spec {
    left: bool,
    plus: bool,
    space: bool,
    alt: bool,
    zero: bool,
    width: usize,
    precision: Option<usize>,
}

impl Spec {
    fn parse(text: &str) -> Spec {
        let mut s = Spec::default();
        let mut chars = text.chars().peekable();
        while let Some(&c) = chars.peek() {
            match c {
                '-' => s.left = true,
                '+' => s.plus = true,
                ' ' => s.space = true,
                '#' => s.alt = true,
                '0' => s.zero = true,
                _ => break,
            }
            chars.next();
        }
        let rest: String = chars.collect();
        let (width, precision) = match rest.split_once('.') {
            Some((w, p)) => (w, Some(p.parse().unwrap_or(0))),
            None => (rest.as_str(), None),
        };
        s.width = width.parse().unwrap_or(0);
        s.precision = precision;
        s
    }

    fn pad(&self, body: Vec<u8>, zeros_after: usize) -> Vec<u8> {
        if body.len() >= self.width {
            return body;
        }
        let fill = self.width - body.len();
        if self.left {
            let mut v = body;
            v.extend(std::iter::repeat_n(b' ', fill));
            v
        } else if self.zero && self.precision.is_none() && zeros_after <= body.len() {
            let mut v = body[..zeros_after].to_vec();
            v.extend(std::iter::repeat_n(b'0', fill));
            v.extend(&body[zeros_after..]);
            v
        } else {
            let mut v = vec![b' '; fill];
            v.extend(body);
            v
        }
    }

    /// `%s`.
    fn text(&self, bytes: &[u8]) -> Vec<u8> {
        let body = match self.precision {
            Some(p) if p < bytes.len() => bytes[..p].to_vec(),
            _ => bytes.to_vec(),
        };
        Spec { zero: false, ..*self }.pad(body, 0)
    }

    /// `%d`.
    fn int(&self, v: i128) -> Vec<u8> {
        let mut digits = v.unsigned_abs().to_string();
        if let Some(p) = self.precision {
            while digits.len() < p {
                digits.insert(0, '0');
            }
            if p == 0 && v == 0 {
                digits.clear();
            }
        }
        let sign = if v < 0 {
            "-"
        } else if self.plus {
            "+"
        } else if self.space {
            " "
        } else {
            ""
        };
        self.pad(format!("{sign}{digits}").into_bytes(), sign.len())
    }

    /// `%o`.
    fn octal(&self, v: u32) -> Vec<u8> {
        let mut digits = format!("{v:o}");
        if let Some(p) = self.precision {
            while digits.len() < p {
                digits.insert(0, '0');
            }
        }
        if self.alt && !digits.starts_with('0') {
            digits.insert(0, '0');
        }
        self.pad(digits.into_bytes(), 0)
    }

    /// `%g`.
    fn general(&self, v: f64) -> Vec<u8> {
        let p = self.precision.unwrap_or(6).max(1);
        let body = if v.is_infinite() {
            if v < 0.0 { "-inf".to_string() } else { "inf".to_string() }
        } else if v == 0.0 {
            "0".to_string()
        } else {
            let exp = v.abs().log10().floor() as i32;
            let p = i32::try_from(p).unwrap_or(6);
            let trim = |s: String| {
                if s.contains('.') && !self.alt { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
            };
            if exp < -4 || exp >= p {
                let s = format!("{:.*e}", usize::try_from(p - 1).unwrap_or(0), v);
                let (mantissa, e) = s.split_once('e').unwrap_or((&s, "0"));
                let e: i32 = e.parse().unwrap_or(0);
                format!("{}e{}{:02}", trim(mantissa.to_string()), if e < 0 { '-' } else { '+' }, e.abs())
            } else {
                trim(format!("{:.*}", usize::try_from(p - 1 - exp).unwrap_or(0), v))
            }
        };
        self.pad(body.into_bytes(), 0)
    }
}

/// The running search.
struct Finder<'c, SE: ShellExtensions> {
    ctx: ExecutionContext<'c, SE>,
    out: BufWriter<Box<dyn Write + Send>>,
    err: Box<dyn Write + Send>,
    files: Vec<BufWriter<File>>,
    o: Options,
    host: Host,
    status: u8,
    quit: bool,
    pruned: bool,
    /// The depth of the last entry seen, for `-execdir ... +`.
    level: Option<usize>,
    execdir_batches: bool,
    fs_types: HashMap<PathBuf, String>,
    start_dev: Option<u64>,
}

type Eval<'x> = Pin<Box<dyn Future<Output = bool> + Send + 'x>>;

/// Evaluates `e` for `ent`, left to right with short circuits.
fn eval<'x, 'c: 'x, SE: ShellExtensions>(f: &'x mut Finder<'c, SE>, e: &'x mut Expr, ent: &'x mut Entry) -> Eval<'x> {
    Box::pin(async move {
        match e {
            Expr::Test(t) => match &mut **t {
                Test::Exec(x) => f.exec(x, ent).await,
                t => f.test(t, ent),
            },
            Expr::Not(a) => !eval(&mut *f, a, &mut *ent).await,
            Expr::And(a, b) => {
                let left = eval(&mut *f, a, &mut *ent).await;
                if !left || f.quit {
                    return left;
                }
                eval(f, b, ent).await
            }
            Expr::Or(a, b) => {
                let left = eval(&mut *f, a, &mut *ent).await;
                if left || f.quit {
                    return left;
                }
                eval(f, b, ent).await
            }
            Expr::Comma(a, b) => {
                let left = eval(&mut *f, a, &mut *ent).await;
                if f.quit {
                    return left;
                }
                eval(f, b, ent).await
            }
        }
    })
}

/// A step of the walk.
enum Step {
    Enter(Entry),
    Leave(Entry),
}

impl<SE: ShellExtensions> Finder<'_, SE> {
    fn error(&mut self, path: &str, e: &io::Error) {
        let _ = writeln!(self.err, "find: {}: {}", quoted(path), error_text(e));
        self.status = 1;
    }

    fn write(&mut self, out: Out, bytes: &[u8]) {
        let result = match out {
            Out::Stdout => self.out.write_all(bytes),
            Out::Stderr => self.err.write_all(bytes),
            Out::File(i) => self.files[i].write_all(bytes),
        };
        if let Err(e) = result {
            if matches!(out, Out::Stdout) && e.kind() == io::ErrorKind::BrokenPipe {
                self.status = BROKEN_PIPE_STATUS;
            } else {
                let _ = writeln!(self.err, "find: write error: {}", error_text(&e));
                self.status = 1;
            }
            self.quit = true;
        }
    }

    /// Walks one starting point.
    async fn start(&mut self, expr: &mut Expr, text: &str) {
        if text.is_empty() {
            self.error(text, &io::Error::from_raw_os_error(2));
            return;
        }
        let fs_path = self.host.path(text);
        let trimmed = text.trim_end_matches(['/', '\\']);
        // `file/` names a directory that is not there.
        if trimmed.len() < text.len()
            && !trimmed.is_empty()
            && let Ok(m) = fs::metadata(self.host.path(trimmed))
            && !m.is_dir()
        {
            self.error(text, &io::Error::from(io::ErrorKind::NotADirectory));
            return;
        }
        let follow = self.o.follow != Follow::Never;
        let lmeta = match fs::symlink_metadata(&fs_path) {
            Ok(m) => m,
            Err(e) => {
                self.error(text, &e);
                return;
            }
        };
        let mut root =
            Entry { path: text.to_string(), fs: fs_path, depth: 0, start_len: text.len(), follow, lmeta, fmeta: None, stat: None };
        self.start_dev = if self.o.xdev { root.stat(false).map(|s| s.dev) } else { None };
        self.walk(expr, root).await;
    }

    /// Visits a starting point and what is below it. @param expr: evaluated for each. @param root: the starting point.
    async fn walk(&mut self, expr: &mut Expr, root: Entry) {
        let tracking = self.o.follow == Follow::Always;
        let mut ancestors: Vec<(PathBuf, String)> = Vec::new();
        let mut stack = vec![Step::Enter(root)];
        while let Some(step) = stack.pop() {
            crate::stop::check();
            if self.quit {
                break;
            }
            match step {
                Step::Enter(mut e) => {
                    self.level(expr, e.depth).await;
                    let mut descend = e.is_dir() && e.depth < self.o.maxdepth;
                    if descend
                        && e.depth > 0
                        && let Some(dev) = self.start_dev
                        && e.stat(false).is_some_and(|s| s.dev != dev)
                    {
                        descend = false;
                    }
                    let mut canonical = None;
                    if descend
                        && tracking
                        && let Ok(c) = fs::canonicalize(&e.fs)
                    {
                        if let Some((_, first)) = ancestors.iter().find(|(a, _)| *a == c) {
                            let _ = writeln!(
                                self.err,
                                "find: File system loop detected; {} is part of the same file system loop as {}.",
                                quoted(&e.path),
                                quoted(first)
                            );
                            self.status = 1;
                            descend = false;
                        }
                        canonical = Some(c);
                    }
                    if !self.o.depth_first {
                        if e.depth >= self.o.mindepth {
                            self.pruned = false;
                            eval(self, expr, &mut e).await;
                            if self.pruned {
                                descend = false;
                            }
                        }
                        if self.quit {
                            break;
                        }
                    }
                    if descend {
                        match self.children(&e) {
                            Ok(kids) => {
                                if tracking {
                                    ancestors.push((canonical.unwrap_or_default(), e.path.clone()));
                                }
                                stack.push(Step::Leave(e));
                                stack.extend(kids.into_iter().rev().map(Step::Enter));
                            }
                            Err(err) => {
                                self.error(&e.path, &err);
                                if self.o.depth_first && e.depth >= self.o.mindepth {
                                    eval(self, expr, &mut e).await;
                                }
                            }
                        }
                    } else if self.o.depth_first && e.depth >= self.o.mindepth {
                        eval(self, expr, &mut e).await;
                    }
                }
                Step::Leave(mut e) => {
                    if tracking {
                        ancestors.pop();
                    }
                    self.level(expr, e.depth).await;
                    if self.o.depth_first && e.depth >= self.o.mindepth {
                        eval(self, expr, &mut e).await;
                    }
                }
            }
        }
    }

    /// A directory's entries, in the order Windows lists them.
    fn children(&mut self, dir: &Entry) -> io::Result<Vec<Entry>> {
        let mut kids = Vec::new();
        for item in fs::read_dir(&dir.fs)? {
            let item = match item {
                Ok(item) => item,
                Err(e) => {
                    self.error(&dir.path, &e);
                    continue;
                }
            };
            let name = item.file_name().to_string_lossy().into_owned();
            let path = join_path(&dir.path, &name);
            let fs_path = dir.fs.join(item.file_name());
            let lmeta = match item.metadata().or_else(|_| fs::symlink_metadata(&fs_path)) {
                Ok(m) => m,
                Err(e) => {
                    self.error(&path, &e);
                    continue;
                }
            };
            kids.push(Entry {
                path,
                fs: fs_path,
                depth: dir.depth + 1,
                start_len: dir.start_len,
                follow: self.o.follow == Follow::Always,
                lmeta,
                fmeta: None,
                stat: None,
            });
        }
        Ok(kids)
    }

    /// GNU runs pending `-execdir ... +` commands whenever the depth of the
    /// entries it reads changes.
    async fn level(&mut self, expr: &mut Expr, depth: usize) {
        if self.level == Some(depth) {
            return;
        }
        self.level = Some(depth);
        if self.execdir_batches {
            self.flush_batches(expr, true).await;
        }
    }

    /// Runs the gathered `+` commands (only `-execdir`'s when `dirs_only`).
    async fn flush_batches(&mut self, expr: &mut Expr, dirs_only: bool) {
        let mut all = Vec::new();
        expr.execs(&mut all);
        for x in all {
            if x.multiple && (!dirs_only || x.in_dir()) {
                self.run_batch(x).await;
            }
        }
    }

    async fn run_batch(&mut self, x: &mut Exec) {
        if x.batch.is_empty() {
            return;
        }
        let mut words = x.words.clone();
        words.append(&mut x.batch);
        x.batch_len = 0;
        let dir = x.batch_dir.take();
        if self.run(&words, dir, false).await != 0 {
            self.status = 1;
        }
    }

    async fn exec(&mut self, x: &mut Exec, e: &mut Entry) -> bool {
        let (name, dir) = if x.in_dir() {
            let base = match_name(&e.path);
            (format!("./{base}"), e.fs.parent().map(Path::to_path_buf))
        } else {
            (e.path.clone(), None)
        };
        if x.multiple {
            if !x.batch.is_empty() && (x.batch_dir != dir || x.batch_len + name.len() + 1 > MAX_BATCH) {
                self.run_batch(x).await;
            }
            x.batch_len += name.len() + 1;
            x.batch.push(name);
            x.batch_dir = dir;
            return true;
        }
        let words: Vec<String> = x.words.iter().map(|w| w.replace("{}", &name)).collect();
        let ask = matches!(x.kind, ExecKind::Ok | ExecKind::OkDir);
        if ask && !self.confirm(&words[0], &e.path) {
            return false;
        }
        self.run(&words, dir, ask).await == 0
    }

    /// `-ok`'s question; true for an answer starting with `y` or `Y`.
    fn confirm(&mut self, command: &str, path: &str) -> bool {
        let _ = self.out.flush();
        let _ = write!(self.err, "< {command} ... {path} > ? ");
        let _ = self.err.flush();
        let mut stdin = self.ctx.stdin();
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while let Ok(1) = stdin.read(&mut byte) {
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        matches!(line.first(), Some(b'y' | b'Y'))
    }

    /// Runs a command as `execvp` would find it; returns its status. @param words: its name and arguments.
    /// @param dir: the folder it runs in, if not this one. @param null_stdin: whether it reads the null device, not `find`'s input.
    async fn run(&mut self, words: &[String], dir: Option<PathBuf>, null_stdin: bool) -> u8 {
        let _ = self.out.flush();
        if let Err((_, why)) = findable(self.ctx.shell, &words[0]) {
            let _ = writeln!(self.err, "find: {}: {why}", quoted(&words[0]));
            return 1;
        }
        let mut params = self.ctx.params.clone();
        if null_stdin && let Ok(null) = brush_core::openfiles::null() {
            params.set_fd(0, null);
        }
        let args: Vec<CommandArg> = words.iter().cloned().map(CommandArg::String).collect();
        let name = words[0].clone();
        let result = match dir {
            None => {
                let mut cmd =
                    commands::SimpleCommand::new(commands::ShellForCommand::ParentShell(&mut *self.ctx.shell), params, name, args);
                cmd.use_functions = false;
                cmd.execute().await
            }
            Some(dir) => {
                let mut sub = (*self.ctx.shell).clone();
                if let Err(e) = sub.set_working_dir(dir) {
                    let _ = writeln!(self.err, "find: {e}");
                    return 1;
                }
                let mut cmd = commands::SimpleCommand::new(
                    commands::ShellForCommand::OwnedShell { target: Box::new(sub), parent: &mut *self.ctx.shell },
                    params,
                    name,
                    args,
                );
                cmd.use_functions = false;
                cmd.execute().await
            }
        };
        match result {
            Ok(spawned) => match spawned.wait().await {
                Ok(done) => ExecutionResult::from(done).exit_code.into(),
                Err(e) => {
                    let _ = writeln!(self.err, "find: {e}");
                    1
                }
            },
            Err(e) => {
                let _ = writeln!(self.err, "find: {e}");
                1
            }
        }
    }

    /// Evaluates a test on an entry.
    /// @param t: the test. @param e: the entry.
    fn test(&mut self, t: &mut Test, e: &mut Entry) -> bool {
        match t {
            Test::True => true,
            Test::False => false,
            Test::Name { pattern, fold } => {
                let name: Vec<char> = match_name(&e.path).chars().collect();
                fnmatch(pattern, &name, *fold)
            }
            Test::Path { pattern, fold } => {
                let path: Vec<char> = e.path.chars().collect();
                fnmatch(pattern, &path, *fold)
            }
            Test::LinkName { pattern, fold } => {
                if !e.lmeta.file_type().is_symlink() {
                    return false;
                }
                match fs::read_link(&e.fs) {
                    Ok(target) => {
                        let target: Vec<char> = target.to_string_lossy().chars().collect();
                        fnmatch(pattern, &target, *fold)
                    }
                    Err(_) => false,
                }
            }
            Test::Regex(re) => re.is_match(&rawbytes::encode(&e.path)),
            Test::Type { letters, xtype } => {
                let letter = if *xtype { type_letter(&e.other_meta()) } else { type_letter(e.meta()) };
                letters.contains(&letter)
            }
            Test::Size { cmp, n, unit } => {
                let size = e.meta().len();
                cmp.holds(*n, size / *unit + u64::from(!size.is_multiple_of(*unit)))
            }
            Test::Window { which, cmp, reference, window } => {
                let t = e.time(*which);
                window_holds(*cmp, t, *reference, *window)
            }
            Test::Newer { which, reference } => e.time(*which) > *reference,
            Test::Used { cmp, reference } => {
                let delta = e.time(Which::Access) - e.time(Which::Change);
                window_holds(*cmp, delta, *reference, DAY * NANOS)
            }
            Test::Empty => {
                if e.is_dir() {
                    match fs::read_dir(&e.fs) {
                        Ok(mut items) => items.next().is_none(),
                        Err(err) => {
                            let path = e.path.clone();
                            self.error(&path, &err);
                            false
                        }
                    }
                } else {
                    e.meta().is_file() && e.meta().len() == 0
                }
            }
            #[cfg(unix)]
            Test::Readable => crate::system::may(&e.fs, libc::R_OK),
            #[cfg(unix)]
            Test::Writable => crate::system::may(&e.fs, libc::W_OK),
            #[cfg(unix)]
            Test::Executable => crate::system::may(&e.fs, libc::X_OK),
            #[cfg(windows)]
            Test::Readable => true,
            #[cfg(windows)]
            Test::Writable => e.is_dir() || !e.meta().permissions().readonly(),
            #[cfg(windows)]
            Test::Executable => e.is_dir() || ls::exec_extension(&rawbytes::encode(match_name(&e.path))),
            Test::Links(cmp, n) => e.stat(false).is_some_and(|s| cmp.holds(*n, s.nlink)),
            Test::Inum(cmp, n) => e.stat(false).is_some_and(|s| cmp.holds(*n, s.ino)),
            Test::Uid(cmp, n) => e.stat(true).is_some_and(|s| cmp.holds(*n, s.owner_id)),
            Test::Gid(cmp, n) => e.stat(true).is_some_and(|s| cmp.holds(*n, s.group_id)),
            Test::User(name) => e.stat(true).is_some_and(|s| account_is(name, s.owner.as_deref(), s.owner_id)),
            Test::Group(name) => e.stat(true).is_some_and(|s| account_is(name, s.group.as_deref(), s.group_id)),
            Test::NoUser => e.stat(true).is_some_and(|s| s.owner.is_none()),
            Test::NoGroup => e.stat(true).is_some_and(|s| s.group.is_none()),
            Test::SameFile { dev, ino } => e.stat(false).is_some_and(|s| s.dev == *dev && s.ino == *ino),
            Test::Perm { kind, file, dir } => {
                let want = if e.is_dir() { *dir } else { *file };
                let mode = e.perm_bits();
                match kind {
                    PermKind::Exact => mode == want,
                    PermKind::All => mode & want == want,
                    PermKind::Any => want == 0 || mode & want != 0,
                }
            }
            Test::FsType(name) => {
                let path = e.fs.clone();
                self.fs_type(&path) == *name
            }
            Test::Prune => {
                if !self.o.depth_first && e.is_dir() {
                    self.pruned = true;
                }
                true
            }
            Test::Quit => {
                self.quit = true;
                true
            }
            Test::Delete => self.delete(e),
            Test::Print { out, zero } => {
                let mut bytes = rawbytes::encode(&e.path).into_owned();
                bytes.push(if *zero { 0 } else { b'\n' });
                self.write(*out, &bytes);
                true
            }
            Test::Printf { out, format } => {
                let out = *out;
                let mut bytes = Vec::new();
                for segment in format.iter() {
                    match segment {
                        Segment::Plain(text) => bytes.extend(text),
                        Segment::Stop(text) => {
                            bytes.extend(text);
                            break;
                        }
                        Segment::Directive { spec, conv, aux } => {
                            let piece = self.directive(&Spec::parse(spec), *conv, *aux, e);
                            bytes.extend(piece);
                        }
                    }
                }
                self.write(out, &bytes);
                true
            }
            Test::Ls(out) => {
                let out = *out;
                let line = self.ls_line(e);
                self.write(out, &line);
                true
            }
            Test::Exec(_) => unreachable!("evaluated by exec"),
        }
    }

    /// `-delete`: whether the entry is gone. @param e: the entry.
    fn delete(&mut self, e: &mut Entry) -> bool {
        if e.depth == 0 && match_name(&e.path) == "." {
            return true;
        }
        let ft = e.lmeta.file_type();
        let mut result = if ft.is_dir() { fs::remove_dir(&e.fs) } else { fs::remove_file(&e.fs) };
        if result.is_err() && ft.is_symlink() {
            result = fs::remove_dir(&e.fs);
        }
        if let Err(err) = &result
            && err.kind() == io::ErrorKind::PermissionDenied
            && e.lmeta.permissions().readonly()
            && !ft.is_dir()
        {
            let mut perms = e.lmeta.permissions();
            #[expect(clippy::permissions_set_readonly_false, reason = "deleting a read-only file, as Cygwin's unlink does")]
            perms.set_readonly(false);
            if fs::set_permissions(&e.fs, perms).is_ok() {
                result = fs::remove_file(&e.fs);
            }
        }
        match result {
            Ok(()) => true,
            Err(err) => {
                let _ = writeln!(self.err, "find: cannot delete {}: {}", quoted(&e.path), error_text(&err));
                self.status = 1;
                false
            }
        }
    }

    /// @param t: nanoseconds since the Unix epoch.
    fn zoned(&self, t: i128) -> Option<jiff::Zoned> {
        self.host.zoned(t)
    }

    /// GNU's `ctime_format`: `Thu Jan  2 03:04:05.0000000000 2020`.
    fn ctime(&self, t: i128) -> String {
        let Some(z) = self.zoned(t) else { return self.date(t, '@') };
        let names = ls::strftime(&z, "%a %b").unwrap_or_default();
        format!("{} {:2} {:02}:{:02}:{:02}.{:09}0 {:04}", names, z.day(), z.hour(), z.minute(), z.second(), z.subsec_nanosecond(), z.year())
    }

    /// GNU's `format_date`: `%Tk` and kin.
    fn date(&self, t: i128, kind: char) -> String {
        let ns = format!(".{:09}0", t.rem_euclid(NANOS));
        let with_ns = matches!(kind, '+' | 'S' | 'T' | 'X' | '@');
        if kind != '@'
            && let Some(z) = self.zoned(t)
        {
            let format = if kind == '+' { "%Y-%m-%d+%H:%M:%S".to_string() } else { format!("%{kind}") };
            if let Some(s) = ls::strftime(&z, &format) {
                return if with_ns { s + &ns } else { s };
            }
        }
        let mut s = t.div_euclid(NANOS).to_string();
        if with_ns {
            s.push_str(&ns);
        }
        s
    }

    /// One `-printf` directive's text.
    fn directive(&mut self, spec: &Spec, conv: char, aux: char, e: &mut Entry) -> Vec<u8> {
        let text = |s: &str| spec.text(&rawbytes::encode(s));
        match conv {
            '%' => b"%".to_vec(),
            'a' => text(&self.ctime(e.time(Which::Access))),
            'c' => text(&self.ctime(e.time(Which::Change))),
            't' => text(&self.ctime(e.time(Which::Modify))),
            'A' | 'B' | 'C' | 'T' => {
                let which = match conv {
                    'A' => Which::Access,
                    'B' => Which::Birth,
                    'C' => Which::Change,
                    _ => Which::Modify,
                };
                text(&self.date(e.time(which), aux))
            }
            'b' => text(&e.stat(false).map_or(0, |s| s.blocks).to_string()),
            'k' => text(&e.stat(false).map_or(0, |s| s.blocks.div_ceil(2)).to_string()),
            'd' => spec.int(i128::try_from(e.depth).unwrap_or(i128::MAX)),
            'D' => text(&e.stat(false).map_or(0, |s| s.dev).to_string()),
            'f' => text(base_name(&e.path)),
            'F' => {
                let path = e.fs.clone();
                text(&self.fs_type(&path))
            }
            'g' => match e.stat(true) {
                Some(Stat { group: Some(g), .. }) => text(g),
                s => text(&s.map_or(0, |s| s.group_id).to_string()),
            },
            'G' => text(&e.stat(true).map_or(0, |s| s.group_id).to_string()),
            'u' => match e.stat(true) {
                Some(Stat { owner: Some(o), .. }) => text(o),
                s => text(&s.map_or(0, |s| s.owner_id).to_string()),
            },
            'U' => text(&e.stat(true).map_or(0, |s| s.owner_id).to_string()),
            'h' => text(&leading_dirs(&e.path)),
            'H' => text(&e.path[..e.start_len.min(e.path.len())]),
            'i' => text(&e.stat(false).map_or(0, |s| s.ino).to_string()),
            'l' => {
                let target = if e.lmeta.file_type().is_symlink() {
                    fs::read_link(&e.fs).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default()
                } else {
                    String::new()
                };
                text(&target)
            }
            'm' => spec.octal(e.perm_bits()),
            'M' => text(&e.mode_string()),
            'n' => text(&e.stat(false).map_or(1, |s| s.nlink).to_string()),
            'p' => text(&e.path),
            'P' => {
                let rest = if e.depth > 0 {
                    let r = &e.path[e.start_len.min(e.path.len())..];
                    r.strip_prefix('/').unwrap_or(r)
                } else {
                    ""
                };
                text(rest)
            }
            's' => text(&e.meta().len().to_string()),
            'S' => {
                let size = e.meta().len();
                let blocks = e.stat(false).map_or(0, |s| s.blocks);
                let v = if size == 0 { if blocks == 0 { 1.0 } else { f64::INFINITY } } else { (blocks as f64 * 512.0) / size as f64 };
                spec.general(v)
            }
            'y' => text(&type_letter(e.meta()).to_string()),
            'Y' => {
                let letter = if e.lmeta.file_type().is_symlink() {
                    match fs::metadata(&e.fs) {
                        Ok(m) => type_letter(&m),
                        Err(_) => 'N',
                    }
                } else {
                    type_letter(e.meta())
                };
                text(&letter.to_string())
            }
            _ => text(""),
        }
    }

    /// A `-ls` line, as GNU's `list_file` writes it.
    /// @param e: the entry.
    fn ls_line(&mut self, e: &mut Entry) -> Vec<u8> {
        let mode = e.mode_string();
        let size = e.meta().len();
        let mtime = e.time(Which::Modify);
        let (ino, blocks, nlink, owner, group, device) = match e.stat(true) {
            Some(s) => (
                s.ino,
                s.blocks.div_ceil(2),
                s.nlink,
                s.owner.clone().unwrap_or_else(|| s.owner_id.to_string()),
                s.group.clone().unwrap_or_else(|| s.group_id.to_string()),
                s.device(),
            ),
            None => (0, 0, 1, "?".into(), "?".into(), None),
        };
        let size = device.map_or_else(|| size.to_string(), |(major, minor)| format!("{major:>3}, {minor:>3}"));
        let now = nanos(self.host.now);
        let six_months = 31_556_952 / 2 * NANOS;
        let recent = now - six_months < mtime && mtime <= now;
        let date = self.zoned(mtime).and_then(|z| ls::strftime(&z, if recent { "%b %e %H:%M" } else { "%b %e  %Y" })).unwrap_or_default();
        let mut line = format!("{ino:>9} {blocks:>6} {mode} {nlink:>3} {owner:<8} {group:<8} {size:>8} {date} ").into_bytes();
        line.extend(rawbytes::encode(&e.path).iter());
        if e.lmeta.file_type().is_symlink()
            && let Ok(target) = fs::read_link(&e.fs)
        {
            line.extend(b" -> ");
            line.extend(target.to_string_lossy().as_bytes());
        }
        line.push(b'\n');
        line
    }

    /// The file system type of the volume holding `path`, in lower case.
    fn fs_type(&mut self, path: &Path) -> String {
        let root = volume_root(path).unwrap_or_default();
        if let Some(t) = self.fs_types.get(&root) {
            return t.clone();
        }
        let name = volume_fs_name(&root).unwrap_or_else(|| "unknown".into());
        self.fs_types.insert(root, name.clone());
        name
    }
}

/// `-timewindow` comparisons, as GNU's `pred_timewindow` makes them.
fn window_holds(cmp: Cmp, t: i128, reference: i128, window: i128) -> bool {
    match cmp {
        Cmp::Gt => t > reference,
        Cmp::Lt => t < reference,
        Cmp::Eq => {
            let delta = t - reference;
            delta > 0 && delta <= window
        }
    }
}

/// Whether an account `name` (or number) is the file's.
fn account_is(name: &str, actual: Option<&str>, id: u64) -> bool {
    if actual.is_some_and(|a| a.eq_ignore_ascii_case(name)) {
        return true;
    }
    number(name).is_some_and(|n| n == id)
}

/// The root of the volume holding `path`.
#[cfg(windows)]
fn volume_root(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = [0u16; 1024];
    // SAFETY: `wide` ends in a NUL; `root` is writable for its length.
    let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) };
    if ok == 0 {
        return None;
    }
    let len = root.iter().position(|&c| c == 0).unwrap_or(root.len());
    Some(PathBuf::from(std::ffi::OsString::from_wide(&root[..len])))
}

/// The file system name of the volume at `root`, in lower case.
#[cfg(windows)]
fn volume_fs_name(root: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    let wide: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut name = [0u16; 64];
    // SAFETY: `wide` ends in a NUL; the null pointers are optional outputs;
    // `name` is writable for its length.
    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..len]).to_lowercase())
}

#[cfg(not(windows))]
fn volume_root(_path: &Path) -> Option<PathBuf> {
    None
}

#[cfg(not(windows))]
fn volume_fs_name(_root: &Path) -> Option<String> {
    None
}

/// The `find` builtin.
pub struct Find {
    args: Vec<CommandArg>,
}

impl ParseArgs for Find {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - search for files in a directory hierarchy\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

impl<SE: ShellExtensions> Builtin<SE> for Find {
    type Error = brush_core::Error;

    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let args: Vec<String> = self.args.iter().map(ToString::to_string).collect();
        let host = Host {
            base: context.shell.absolute_path("."),
            tz: ls::time_zone(context.shell.env_str("TZ").as_deref()),
            now: SystemTime::now(),
        };
        let mut err: Box<dyn Write + Send> = Box::new(context.stderr());
        let (messages, parsed) = parse(&args, &host);
        let _ = err.write_all(messages.as_bytes());
        let program = match parsed {
            Ok(Parsed::Run(program)) => program,
            Ok(Parsed::Help) => {
                let _ = context.stdout().write_all(USAGE.as_bytes());
                return Ok(ExecutionResult::new(0));
            }
            Ok(Parsed::Version) => {
                let _ = writeln!(context.stdout(), "find (lajush) {}", env!("CARGO_PKG_VERSION"));
                return Ok(ExecutionResult::new(0));
            }
            Err(Fatal(text)) => {
                let _ = err.write_all(text.as_bytes());
                return Ok(ExecutionResult::new(1));
            }
        };
        let Program { mut starts, mut expr, o, files, execdir_batches } = *program;
        if let Some(from) = &o.files0_from {
            if !starts.is_empty() {
                let _ = writeln!(err, "find: extra operand {}", quoted(&starts[0]));
                let _ = writeln!(err, "find: file operands cannot be combined with -files0-from");
                return Ok(ExecutionResult::new(1));
            }
            let mut bytes = Vec::new();
            let read = if from == "-" {
                Watched(context.stdin()).read_to_end(&mut bytes)
            } else {
                File::open(host.path(from)).and_then(|mut f| f.read_to_end(&mut bytes))
            };
            if let Err(e) = read {
                let _ = writeln!(err, "find: cannot open {} for reading: {}", quoted(from), error_text(&e));
                return Ok(ExecutionResult::new(1));
            }
            if bytes.last() == Some(&0) {
                bytes.pop();
            }
            if !bytes.is_empty() {
                starts = bytes.split(|&b| b == 0).map(rawbytes::decode).collect();
            }
        } else if starts.is_empty() {
            starts.push(".".into());
        }
        let out: Box<dyn Write + Send> = Box::new(context.stdout());
        let mut finder = Finder {
            ctx: context,
            out: BufWriter::with_capacity(64 * 1024, out),
            err,
            files,
            o,
            host,
            status: 0,
            quit: false,
            pruned: false,
            level: None,
            execdir_batches,
            fs_types: HashMap::new(),
            start_dev: None,
        };
        for (n, start) in starts.iter().enumerate() {
            if finder.quit {
                break;
            }
            if finder.o.files0_from.is_some() && start.is_empty() {
                let from = finder.o.files0_from.clone().unwrap_or_default();
                let _ = writeln!(finder.err, "find: {}:{}: invalid zero-length file name", quoted(&from), n + 1);
                finder.status = 1;
                continue;
            }
            finder.level = None;
            finder.start(&mut expr, start).await;
        }
        finder.flush_batches(&mut expr, false).await;
        if let Err(e) = finder.out.flush() {
            if e.kind() == io::ErrorKind::BrokenPipe {
                finder.status = BROKEN_PIPE_STATUS;
            } else {
                let _ = writeln!(finder.err, "find: write error: {}", error_text(&e));
                finder.status = 1;
            }
        }
        for f in &mut finder.files {
            let _ = f.flush();
        }
        Ok(ExecutionResult::new(finder.status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emacs_patterns_become_gnu_bre() {
        assert_eq!(emacs_to_basic(".*/b/.+"), ".*/b/.\\+");
        assert_eq!(emacs_to_basic("a\\+b?"), "a+b\\?");
        assert_eq!(emacs_to_basic("[+?]x"), "[+?]x");
        assert_eq!(emacs_to_basic(".*/\\(one\\|deep\\)\\.txt"), ".*/\\(one\\|deep\\)\\.txt");
    }

    #[test]
    fn the_whole_path_must_match() {
        let re = PathRegex::new(".*\\.txt", RegexType::Emacs, false).unwrap();
        assert!(re.is_match(b"t/a/one.txt"));
        assert!(!re.is_match(b"t/a/one.txt~"));
        let re = PathRegex::new("a.*", RegexType::Emacs, false).unwrap();
        assert!(!re.is_match(b"t/a"));
    }

    fn host() -> Host {
        Host { base: std::env::temp_dir(), tz: jiff::tz::TimeZone::UTC, now: SystemTime::now() }
    }

    fn error_of(args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        match parse(&args, &host()).1 {
            Err(Fatal(text)) => text,
            Ok(_) => String::new(),
        }
    }

    #[test]
    fn malformed_expressions_get_gnu_messages() {
        assert_eq!(
            error_of(&["t", "("]),
            "find: invalid expression; expected to find a ')' but didn't see one. Perhaps you need an extra predicate after '('\n"
        );
        assert_eq!(
            error_of(&["t", "-o", "-print"]),
            "find: invalid expression; you have used a binary operator '-o' with nothing before it.\n"
        );
        assert_eq!(error_of(&["t", "-name", "x", "-o"]), "find: expected an expression after '-o'\n");
        assert_eq!(error_of(&["t", "!"]), "find: expected an expression after '!'\n");
        assert_eq!(error_of(&["t", "(", ")"]), "find: invalid expression; empty parentheses are not allowed.\n");
        assert_eq!(error_of(&["t", "-name"]), "find: missing argument to `-name'\n");
        assert_eq!(error_of(&["t", "-bogus"]), "find: unknown predicate `-bogus'\n");
        assert_eq!(error_of(&["t", "-exec"]), "find: missing argument to `-exec'\n");
        assert_eq!(error_of(&["t", "-exec", "echo", "{}"]), "find: missing argument to `-exec'\n");
        assert_eq!(error_of(&["t", "-mtime", "x"]), "find: invalid argument `x' to `-mtime'\n");
        assert_eq!(error_of(&["t", "-type", "x"]), "find: Unknown argument to -type: x\n");
        assert_eq!(error_of(&["t", "-size", "5q"]), "find: invalid -size type `q'\n");
        assert_eq!(error_of(&["t", "-printf", "%"]), "find: error: % at end of format string\n");
        assert_eq!(error_of(&["t", "-exec", "echo", "{}", "{}", "+"]), "find: Only one instance of {} is supported with -exec ... +\n");
        assert_eq!(error_of(&["t", "-maxdepth", "-1"]), "find: Expected a positive decimal integer argument to -maxdepth, but got '-1'\n");
        assert_eq!(error_of(&["t", "-print"]), "");
        assert_eq!(error_of(&["t", "-name", "a", "-print", ",", "-true"]), "");
    }

    #[test]
    fn printf_formats_pad_and_truncate_like_c() {
        assert_eq!(Spec::parse("-10").text(b"one.txt"), b"one.txt   ");
        assert_eq!(Spec::parse("10").text(b"one.txt"), b"   one.txt");
        assert_eq!(Spec::parse(".2").text(b"one.txt"), b"on");
        assert_eq!(Spec::parse("05").text(b"6"), b"    6");
        assert_eq!(Spec::parse("05").int(6), b"00006");
        assert_eq!(Spec::parse("+").int(6), b"+6");
        assert_eq!(Spec::parse("#").octal(0o644), b"0644");
        assert_eq!(Spec::parse("").general(1.0), b"1");
        assert_eq!(Spec::parse("").general(0.5), b"0.5");
    }

    #[test]
    fn symbolic_and_numeric_modes() {
        assert_eq!(mode_adjust(&mode_compile("644").unwrap(), false), 0o644);
        assert_eq!(mode_adjust(&mode_compile("u+w").unwrap(), false), 0o200);
        assert_eq!(mode_adjust(&mode_compile("a=r,u+w").unwrap(), false), 0o644);
        assert_eq!(mode_adjust(&mode_compile("go+X").unwrap(), true), 0o011);
        assert!(mode_compile("q").is_none());
        assert_eq!(mode_bits("-rw-r--r--"), 0o644);
        assert_eq!(mode_bits("drwxr-xr-x"), 0o755);
    }

    #[test]
    fn paths_split_as_gnu_splits_them() {
        assert_eq!(base_name("t/a/one.txt"), "one.txt");
        assert_eq!(base_name("t/"), "t/");
        assert_eq!(match_name("t/"), "t");
        assert_eq!(leading_dirs("t/a/one.txt"), "t/a");
        assert_eq!(leading_dirs("t"), ".");
        assert_eq!(join_path("t/", "a"), "t/a");
        assert_eq!(join_path("t//a", "b"), "t//a/b");
    }

    #[test]
    fn relative_times_invert_the_comparison() {
        let (cmp, r) = relative("+2", 10 * DAY * NANOS, DAY).unwrap().unwrap();
        assert_eq!((cmp, r), (Cmp::Lt, 8 * DAY * NANOS));
        let (cmp, _) = relative("-2", 0, DAY).unwrap().unwrap();
        assert_eq!(cmp, Cmp::Gt);
        assert!(relative("x", 0, DAY).unwrap().is_none());
    }
}
