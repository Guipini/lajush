//! In-process `grep`: GNU `grep` with nothing started and no fallback. In [`crate::gnu_regex`]'s syntaxes a whole block of lines is searched at once,
//! by regex-automata or for back-references [`crate::backtrack`]; for `-P` each line by [`crate::pcre`]. Context lines follow GNU grep's `prtext`, `--include` and `--exclude` gnulib's `exclude`.

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use regex_automata::nfa::thompson::{self, pikevm, pikevm::PikeVM};
use regex_automata::{Anchored, Input, MatchKind, hybrid, meta};
use regex_syntax::hir::{Hir, Look};
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::backtrack::Backtrack;
use crate::builtin_io::{BROKEN_PIPE_STATUS, CHUNK, describe, device, os_error_text, read_some};
use crate::fnmatch::fnmatch;
use crate::getopt::{Item, Spec, argmatch, scan_with_origins};
use crate::gnu_regex::{self, Syntax};
use crate::pcre::Pcre;

/// `grep`'s options.
const SPEC: Spec = Spec {
    flags: "EFGPiyvwxclLqsnhHorR0123456789IaVbUTZz",
    valued: "efmABCdD",
    optional: &["color", "colour"],
    long: &[
        ("basic-regexp", false),
        ("extended-regexp", false),
        ("fixed-regexp", false),
        ("fixed-strings", false),
        ("perl-regexp", false),
        ("after-context", true),
        ("before-context", true),
        ("binary-files", true),
        ("byte-offset", false),
        ("context", true),
        ("color", false),
        ("colour", false),
        ("count", false),
        ("devices", true),
        ("directories", true),
        ("exclude", true),
        ("exclude-from", true),
        ("exclude-dir", true),
        ("file", true),
        ("files-with-matches", false),
        ("files-without-match", false),
        ("group-separator", true),
        ("help", false),
        ("include", true),
        ("ignore-case", false),
        ("no-ignore-case", false),
        ("initial-tab", false),
        ("label", true),
        ("line-buffered", false),
        ("line-number", false),
        ("line-regexp", false),
        ("max-count", true),
        ("no-filename", false),
        ("no-group-separator", false),
        ("no-messages", false),
        ("null", false),
        ("null-data", false),
        ("only-matching", false),
        ("quiet", false),
        ("recursive", false),
        ("dereference-recursive", false),
        ("regexp", true),
        ("invert-match", false),
        ("silent", false),
        ("text", false),
        ("binary", false),
        ("unix-byte-offsets", false),
        ("version", false),
        ("with-filename", false),
        ("word-regexp", false),
    ],
};

/// The name shown for standard input.
const STDIN_NAME: &str = "(standard input)";

/// How patterns are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Basic,
    Extended,
    Fixed,
    Perl,
}

/// What `grep` prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The selected lines (or, with `-o`, their matches).
    Lines,
    /// `-c`: how many lines each file has selected.
    Count,
    /// `-l`: the files with a selected line.
    FilesWith,
    /// `-L`: the files without one.
    FilesWithout,
    /// `-q`: nothing; the status says whether any line was selected.
    Quiet,
}

/// How an input holding a NUL byte is treated (`--binary-files`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BinaryFiles {
    Binary,
    Text,
    WithoutMatch,
}

/// Where patterns come from, in order.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PatternSource {
    Text(String),
    File(String),
}

/// A parsed `grep` command line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Options {
    pub kind: Kind,
    pub patterns: Vec<PatternSource>,
    pub ignore_case: bool,
    pub invert: bool,
    pub word: bool,
    pub line: bool,
    pub mode: Mode,
    pub no_messages: bool,
    pub line_number: bool,
    /// `-H` (true) or `-h` (false); otherwise names show for several files.
    pub with_filename: Option<bool>,
    pub only_matching: bool,
    pub max_count: Option<u64>,
    /// `-r` (`Some(false)`) or `-R`, which also follows symbolic links met
    /// on the way (`Some(true)`).
    pub recursive: Option<bool>,
    /// Lines of context before (`-B`) and after (`-A`) each selected line.
    pub before: usize,
    pub after: usize,
    /// What goes between groups of lines that are not next to each other:
    /// `--` once any context length is given, `None` for nothing.
    pub group_separator: Option<String>,
    /// `--include` (true) and `--exclude` (false) globs, in order.
    pub selections: Vec<(bool, String)>,
    pub exclude_dirs: Vec<String>,
    pub binary: BinaryFiles,
    pub byte_offset: bool,
    /// `-d skip`: directory operands are passed over silently.
    pub dir_skip: bool,
    /// `--devices=skip`: device operands are passed over silently.
    pub devices_skip: bool,
    /// `--exclude-from` files holding exclude globs.
    pub exclude_from: Vec<(usize, String)>,
    /// `-z`: NUL line delimiter (not implemented).
    pub null_data: bool,
    /// `--null`/`-Z`: NUL after file names.
    pub null_sep: bool,
    /// `-T`: tab after prefixes.
    pub initial_tab: bool,
    /// Which stdin reader comes first: pattern file (true) or exclude-from.
    pub stdin_first: Option<bool>,
    /// `--label`: the name shown for standard input.
    pub label: Option<String>,
    pub files: Vec<String>,
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Parsed {
    Run(Options),
    Help(Vec<String>),
    Version(Vec<String>),
}

/// A command line `grep` cannot run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ParseError {
    /// Followed by the usage line and a pointer to `--help`.
    Usage(String),
    /// Reported alone.
    Plain(String),
    /// Like `Usage`, but the status is 1, as GNU's argmatch errors.
    Usage1(String),
}

/// @param text: `-m` argument, read as GNU `strtol` with no trailing junk.
fn parse_max_count(text: &str) -> Result<Option<u64>, ParseError> {
    let trimmed = text.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (sign, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (-1i128, rest),
        None => (1, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ParseError::Plain("invalid max count".into()));
    }
    let mut value: i128 = 0;
    for byte in digits.bytes() {
        value = value.saturating_mul(10).saturating_add(i128::from(byte - b'0'));
    }
    let value = sign * value;
    Ok(if value < 0 { None } else { Some(value.min(i128::from(u64::MAX)) as u64) })
}

/// @param args: command-line arguments after `grep`.
pub(crate) fn parse(args: &[&str]) -> Result<Parsed, ParseError> {
    let mut o = Options {
        kind: Kind::Basic,
        patterns: Vec::new(),
        ignore_case: false,
        invert: false,
        word: false,
        line: false,
        mode: Mode::Lines,
        no_messages: false,
        line_number: false,
        with_filename: None,
        only_matching: false,
        max_count: None,
        recursive: None,
        before: 0,
        after: 0,
        group_separator: None,
        selections: Vec::new(),
        exclude_dirs: Vec::new(),
        binary: BinaryFiles::Binary,
        byte_offset: false,
        dir_skip: false,
        devices_skip: false,
        exclude_from: Vec::new(),
        null_data: false,
        null_sep: false,
        initial_tab: false,
        stdin_first: None,
        label: None,
        files: Vec::new(),
    };
    let mut operands = Vec::new();
    let (mut quiet, mut count) = (false, false);
    let (mut before, mut after, mut context) = (None, None, None);
    let mut separator = Some("--".to_string());
    let (mut help, mut version, mut unsupported, mut color_help) = (false, false, None, false);
    // GNU's get_nondigit_option joins digits in a row within one argument
    // (`-12` is 12); a new argument or another option starts afresh (`-1 -2`
    // and `-1n2` are 2). The run holds the argument it came from.
    let mut digits: Option<(usize, String)> = None;
    let mut kind = None;
    for item in scan_with_origins(args, &SPEC) {
        let (origin, item) = item.map_err(ParseError::Usage)?;
        if !matches!(item, Item::Short('0'..='9', _)) || digits.as_ref().is_some_and(|(from, _)| *from != origin) {
            digits = None;
        }
        match item {
            Item::Operand(s) => operands.push(s),
            Item::Short(d @ '0'..='9', _) => {
                let (_, run) = digits.get_or_insert_with(|| (origin, String::new()));
                if run == "0" {
                    run.clear();
                }
                run.push(d);
                context = Some(context_length(run)?);
            }
            Item::Short('A', Some(n)) | Item::Long("after-context", Some(n)) => after = Some(context_length(&n)?),
            Item::Short('B', Some(n)) | Item::Long("before-context", Some(n)) => before = Some(context_length(&n)?),
            Item::Short('C', Some(n)) | Item::Long("context", Some(n)) => context = Some(context_length(&n)?),
            Item::Long("group-separator", Some(s)) => separator = Some(s),
            Item::Long("no-group-separator", _) => separator = None,
            // -R follows every symbolic link, and a later -r does not undo it.
            Item::Short('R', _) | Item::Long("dereference-recursive", _) => {
                o.dir_skip = false;
                o.recursive = Some(true);
            }
            Item::Short('r', _) | Item::Long("recursive", _) => {
                o.dir_skip = false;
                o.recursive = Some(o.recursive.unwrap_or(false));
            }
            Item::Long("include", Some(g)) => o.selections.push((true, g)),
            Item::Long("exclude", Some(g)) => o.selections.push((false, g)),
            Item::Long("exclude-dir", Some(g)) => {
                // As GNU strip_trailing_slashes: a lone "/" stays.
                let kept = g.trim_end_matches('/');
                o.exclude_dirs.push(if kept.is_empty() && !g.is_empty() { "/".into() } else { kept.into() });
            }
            Item::Long("color" | "colour", when) => match when.map(|w| w.to_ascii_lowercase()).as_deref() {
                // Output is never coloured: `auto` colours only a terminal.
                None | Some("never" | "no" | "none" | "auto" | "tty" | "if-tty") => {}
                Some("always" | "yes" | "force") => {
                    unsupported = Some(ParseError::Plain("--color=always is not supported".into()));
                }
                Some(_) => color_help = true,
            },
            Item::Short('E' | 'F' | 'G' | 'P', _)
            | Item::Long("extended-regexp" | "fixed-strings" | "fixed-regexp" | "basic-regexp" | "perl-regexp", _) => {
                o.kind = match item {
                    Item::Short('E', _) | Item::Long("extended-regexp", _) => Kind::Extended,
                    Item::Short('G', _) | Item::Long("basic-regexp", _) => Kind::Basic,
                    Item::Short('P', _) | Item::Long("perl-regexp", _) => Kind::Perl,
                    _ => Kind::Fixed,
                };
                if kind.replace(o.kind).is_some_and(|kind| kind != o.kind) {
                    return Err(ParseError::Plain("conflicting matchers specified".into()));
                }
            }
            Item::Short('e', Some(p)) | Item::Long("regexp", Some(p)) => o.patterns.push(PatternSource::Text(p)),
            Item::Short('f', Some(f)) | Item::Long("file", Some(f)) => {
                if f == "-" && o.stdin_first.is_none() {
                    o.stdin_first = Some(true);
                }
                o.patterns.push(PatternSource::File(f));
            }
            Item::Short('i' | 'y', _) | Item::Long("ignore-case", _) => o.ignore_case = true,
            Item::Long("no-ignore-case", _) => o.ignore_case = false,
            Item::Short('v', _) | Item::Long("invert-match", _) => o.invert = true,
            Item::Short('w', _) | Item::Long("word-regexp", _) => o.word = true,
            Item::Short('x', _) | Item::Long("line-regexp", _) => o.line = true,
            Item::Short('c', _) | Item::Long("count", _) => count = true,
            Item::Short('l', _) | Item::Long("files-with-matches", _) => o.mode = Mode::FilesWith,
            Item::Short('L', _) | Item::Long("files-without-match", _) => o.mode = Mode::FilesWithout,
            Item::Short('q', _) | Item::Long("quiet" | "silent", _) => quiet = true,
            Item::Short('s', _) | Item::Long("no-messages", _) => o.no_messages = true,
            Item::Short('n', _) | Item::Long("line-number", _) => o.line_number = true,
            Item::Short('h', _) | Item::Long("no-filename", _) => o.with_filename = Some(false),
            Item::Short('H', _) | Item::Long("with-filename", _) => o.with_filename = Some(true),
            Item::Short('o', _) | Item::Long("only-matching", _) => o.only_matching = true,
            Item::Short('m', Some(n)) | Item::Long("max-count", Some(n)) => {
                o.max_count = parse_max_count(&n)?;
            }
            Item::Short('I', _) => o.binary = BinaryFiles::WithoutMatch,
            Item::Short('a', _) | Item::Long("text", _) => o.binary = BinaryFiles::Text,
            Item::Long("binary-files", Some(kind)) => {
                o.binary = match kind.as_str() {
                    "binary" => BinaryFiles::Binary,
                    "text" => BinaryFiles::Text,
                    "without-match" => BinaryFiles::WithoutMatch,
                    _ => return Err(ParseError::Plain("unknown binary-files type".into())),
                };
            }
            Item::Short('b', _) | Item::Long("byte-offset", _) => o.byte_offset = true,
            Item::Long("unix-byte-offsets", _) => o.byte_offset = true,
            Item::Short('U', _) | Item::Long("binary", _) => {}
            Item::Long("line-buffered", _) => {}
            Item::Short('d', Some(action)) | Item::Long("directories", Some(action)) => {
                let table = [("read", 0), ("recurse", 1), ("skip", 2)];
                match argmatch("--directories", &action, &table).map_err(ParseError::Usage1)? {
                    0 => {
                        o.dir_skip = false;
                        o.recursive = None;
                    }
                    2 => {
                        o.dir_skip = true;
                        o.recursive = None;
                    }
                    _ => {
                        o.dir_skip = false;
                        o.recursive = Some(o.recursive.unwrap_or(false));
                    }
                }
            }
            Item::Long("label", Some(name)) => o.label = Some(name),
            Item::Short('D', Some(method)) | Item::Long("devices", Some(method)) => match method.as_str() {
                "read" => o.devices_skip = false,
                "skip" => o.devices_skip = true,
                _ => return Err(ParseError::Plain("unknown devices method".into())),
            },
            Item::Long("exclude-from", Some(file)) => {
                if file == "-" && o.stdin_first.is_none() {
                    o.stdin_first = Some(false);
                }
                o.exclude_from.push((o.selections.len(), file));
            }
            Item::Short('T', _) | Item::Long("initial-tab", _) => o.initial_tab = true,
            Item::Short('Z', _) | Item::Long("null", _) => o.null_sep = true,
            Item::Short('z', _) | Item::Long("null-data", _) => o.null_data = true,
            Item::Long("help", _) => help = true,
            Item::Short('V', _) | Item::Long("version", _) => version = true,
            other => unreachable!("{other:?} is in SPEC but not handled"),
        }
    }
    let mut excluded = Vec::new();
    for entry in &o.exclude_from {
        excluded.push(entry.1.clone());
    }
    if version {
        return Ok(Parsed::Version(excluded));
    }
    if help {
        return Ok(Parsed::Help(excluded));
    }
    if color_help {
        return Ok(Parsed::Help(excluded));
    }
    if let Some(error) = unsupported {
        return Err(error);
    }
    // As in GNU grep: quiet wins over the other output modes, and -l or -L
    // (the last given) over -c, whatever the order.
    if quiet {
        o.mode = Mode::Quiet;
    } else if count && o.mode == Mode::Lines {
        o.mode = Mode::Count;
    }
    // -A and -B win over -C (and -NUM) whatever the order; groups are
    // separated once any of them is given, even as 0.
    let any_context = before.is_some() || after.is_some() || context.is_some();
    o.before = before.or(context).unwrap_or(0);
    o.after = after.or(context).unwrap_or(0);
    o.group_separator = if any_context { separator } else { None };
    let mut operands = operands.into_iter();
    if o.patterns.is_empty() {
        let Some(pattern) = operands.next() else {
            return Err(ParseError::Usage(String::new()));
        };
        o.patterns.push(PatternSource::Text(pattern));
    }
    o.files = operands.collect();
    Ok(Parsed::Run(o))
}

/// A context length (`-A`, `-B`, `-C`, `-NUM`), read as GNU `xstrtoimax`
/// reads it: optional blanks and sign, decimal digits, nothing after; too
/// big is as big as can be, below 0 is an error.
fn context_length(text: &str) -> Result<usize, ParseError> {
    let t = text.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (negative, number) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) || (negative && number.bytes().any(|b| b != b'0')) {
        return Err(ParseError::Plain(format!("{text}: invalid context length argument")));
    }
    Ok(number.bytes().fold(0usize, |n, b| n.saturating_mul(10).saturating_add(usize::from(b - b'0'))))
}

/// The compiled patterns.
pub(crate) struct Matcher {
    re: Engine,
    /// What ends a line.
    delim: u8,
    /// For `-o`: finds the longest match at a start, as POSIX asks (the
    /// regex crate prefers the first alternative).
    longest: Option<Longest>,
}

/// What runs the patterns.
enum Engine {
    Automata(meta::Regex),
    /// For back-references; its matches are already leftmost-longest.
    Backtrack(Backtrack),
    Perl(Pcre),
}

/// Why a search ends early.
enum Failure {
    Read(io::Error),
    Write(io::Error),
    /// The pattern asked for too much; then `grep` ends.
    Pattern(String),
}

impl From<crate::builtin_io::Failure> for Failure {
    /// @param failure: that of a read or write.
    fn from(failure: crate::builtin_io::Failure) -> Self {
        match failure {
            crate::builtin_io::Failure::Read(e) => Self::Read(e),
            crate::builtin_io::Failure::Write(e) => Self::Write(e),
        }
    }
}

impl Matcher {
    /// @param o: the options. @param patterns: what to search for, each one line. @param warnings: gets GNU's warnings about them.
    pub(crate) fn new(o: &Options, patterns: &[String], warnings: &mut Vec<String>) -> Result<Matcher, String> {
        let delim = if o.null_data { 0 } else { b'\n' };
        if o.kind == Kind::Perl
            && let Some((first, others)) = patterns.split_first()
        {
            if others.iter().any(|other| other != first) {
                return Err("the -P option only supports a single pattern".to_owned());
            }
            let re = Pcre::new(first.as_bytes(), o.ignore_case, o.line, o.word)?;
            re.find(b"", 0).map_err(|why| format!("{STDIN_NAME}: {why}"))?;
            return Ok(Matcher { re: Engine::Perl(re), delim, longest: None });
        }
        let mut branches = Vec::with_capacity(patterns.len());
        let mut backrefs = false;
        for p in patterns {
            let syntax = match o.kind {
                Kind::Fixed => {
                    branches.push(gnu_regex::literal(p, o.ignore_case));
                    continue;
                }
                Kind::Basic => Syntax::Basic,
                _ => Syntax::Extended,
            };
            let parsed = gnu_regex::parse(p, syntax, o.ignore_case, warnings)?;
            backrefs |= parsed.backrefs;
            branches.push(parsed.hir);
        }
        let mut hir = if branches.is_empty() { Hir::fail() } else { Hir::alternation(branches) };
        if o.line {
            hir = Hir::concat(vec![Hir::look(Look::StartLF), hir, Hir::look(Look::EndLF)]);
        } else if o.word {
            // GNU's -w: no word character just before or just after.
            hir = Hir::concat(vec![Hir::look(Look::WordStartHalfUnicode), hir, Hir::look(Look::WordEndHalfUnicode)]);
        }
        if backrefs {
            return Ok(Matcher { re: Engine::Backtrack(Backtrack::new(&hir, o.ignore_case)), delim, longest: None });
        }
        let re = Engine::Automata(meta::Regex::builder().build_from_hir(&hir).map_err(|e| e.to_string())?);
        let longest = if o.only_matching {
            let nfa = thompson::Compiler::new().build_from_hir(&hir).map_err(|e| e.to_string())?;
            let config = hybrid::dfa::Config::new().match_kind(MatchKind::All).unicode_word_boundary(true);
            let dfa = hybrid::dfa::DFA::builder().configure(config).build_from_nfa(nfa.clone()).map_err(|e| e.to_string())?;
            let pike =
                PikeVM::builder().configure(PikeVM::config().match_kind(MatchKind::All)).build_from_nfa(nfa).map_err(|e| e.to_string())?;
            Some(Longest { dfa, pike })
        } else {
            None
        };
        Ok(Matcher { re, delim, longest })
    }

    /// The first match in a line. @param hay: what holds the line. @param line: where it starts and ends. @param from: where to look first. @returns its start and end.
    fn find(&self, hay: &[u8], line: (usize, usize), from: usize) -> Result<Option<(usize, usize)>, Failure> {
        Ok(match &self.re {
            Engine::Automata(re) => re.search(&Input::new(hay).range(from..line.1)).map(|m| (m.start(), m.end())),
            Engine::Backtrack(b) => b.search(hay, from, line.1).and_then(|slots| slots[0].zip(slots[1])),
            Engine::Perl(re) => {
                let found = re.find(&hay[line.0..line.1], from - line.0).map_err(Failure::Pattern)?;
                found.map(|(start, end)| (line.0 + start, line.0 + end))
            }
        })
    }

    /// The end of some match in the first line that has one. @param hay: what to search. @param from: the start of a line. @param to: the end of the last.
    fn first_end(&self, hay: &[u8], from: usize, to: usize) -> Result<Option<usize>, Failure> {
        Ok(match &self.re {
            Engine::Automata(re) => re.search_half(&Input::new(hay).range(from..to).earliest(true)).map(|m| m.offset()),
            Engine::Backtrack(_) => self.find(hay, (from, to), from)?.map(|(_, end)| end),
            Engine::Perl(_) => {
                let mut start = from;
                while start < to {
                    crate::stop::check();
                    let end = memchr::memchr(self.delim, &hay[start..to]).map_or(to, |at| start + at);
                    if let Some((_, end)) = self.find(hay, (start, end), start)? {
                        return Ok(Some(end));
                    }
                    start = end + 1;
                }
                None
            }
        })
    }

    /// @param hay: what holds the line. @param from: where it starts. @param to: where it ends.
    fn is_match(&self, hay: &[u8], from: usize, to: usize) -> Result<bool, Failure> {
        match &self.re {
            Engine::Automata(re) => Ok(re.is_match(Input::new(hay).range(from..to))),
            _ => Ok(self.find(hay, (from, to), from)?.is_some()),
        }
    }

    /// The end of the longest match starting at `start`, no later than `to`
    /// (`end` is where the first-alternative match ends).
    fn longest_end(&self, cache: &mut Option<LongestCache>, hay: &[u8], start: usize, end: usize, to: usize) -> usize {
        let Some(longest) = &self.longest else { return end };
        let cache = cache.get_or_insert_with(|| LongestCache { dfa: longest.dfa.create_cache(), pike: longest.pike.create_cache() });
        let input = Input::new(hay).range(start..to).anchored(Anchored::Yes);
        let found = match longest.dfa.try_search_fwd(&mut cache.dfa, &input) {
            Ok(m) => m.map(|m| m.offset()),
            // The lazy DFA gives up on Unicode word boundaries next to
            // non-ASCII text; the PikeVM handles them, more slowly.
            Err(_) => longest.pike.find(&mut cache.pike, input.clone()).map(|m| m.end()),
        };
        found.map_or(end, |e| e.max(end))
    }
}

/// Finds the longest match at a start: a lazy DFA, and a PikeVM for what the
/// DFA gives up on.
struct Longest {
    dfa: hybrid::dfa::DFA,
    pike: PikeVM,
}

/// Scratch space for [`Longest`].
struct LongestCache {
    dfa: hybrid::dfa::Cache,
    pike: pikevm::Cache,
}

/// One run of `grep` over its inputs.
struct Search<'a, W: Write> {
    o: &'a Options,
    m: &'a Matcher,
    cache: Option<LongestCache>,
    out: W,
    with_filename: bool,
    /// Reports a problem with a file (its name, what went wrong).
    complain: &'a dyn Fn(&str, &str),
    /// `--include` (true) and `--exclude` globs, then `--exclude-dir` ones.
    file_globs: Vec<(bool, Vec<char>)>,
    dir_globs: Vec<(bool, Vec<char>)>,
    /// `-q` found a line: stop everything.
    quit: bool,
    /// Some line was output, in any input: later groups get a separator.
    used: bool,
    /// Some input could not be read; some line was selected.
    error: bool,
    line_width: usize,
    success: bool,
}

/// What one input gave.
struct InputResult {
    selected: u64,
    binary_selected: bool,
}

/// Where the search of one input stands, in its current buffer.
struct InputState {
    delim: u8,
    selected: u64,
    binary: bool,
    binary_selected: bool,
    /// Bytes of this input before the current buffer, for `-b`.
    base: u64,
    /// Just past the last line printed; `None` when that is not in the
    /// buffer (or nothing was printed), as GNU's `lastout`.
    lastout: Option<usize>,
    /// Lines of trailing context still to print.
    pending: usize,
    /// For -n: `lines` lines come before `counted`, a line start.
    lines: u64,
    counted: usize,
}

impl InputState {
    /// @param block: buffer. @param pos: line start offset.
    fn line_no(&mut self, block: &[u8], pos: usize) -> u64 {
        self.lines += memchr::memchr_iter(self.delim, &block[self.counted..pos]).count() as u64;
        self.counted = pos;
        self.lines + 1
    }
}

/// Whether `--include`/`--exclude` (or `--exclude-dir`) leave out `name`,
/// as gnulib's `excluded_file_name`: the last glob that matches decides;
/// when none does, the name is left out only if the first is an include.
/// A command-line name may match after any `/` in it; a name met in a
/// directory is matched whole.
fn excluded(globs: &[(bool, Vec<char>)], name: &str, command_line: bool) -> bool {
    let Some((first_include, _)) = globs.first() else { return false };
    let name: Vec<char> = name.chars().collect();
    let tails = std::iter::once(0)
        .chain((0..name.len()).filter(|&i| command_line && name[i] == '/' && name.get(i + 1).is_some_and(|&c| c != '/')).map(|i| i + 1));
    let tails: Vec<usize> = tails.collect();
    for (include, glob) in globs.iter().rev() {
        if tails.iter().any(|&t| fnmatch(glob, &name[t..], false)) {
            return !include;
        }
    }
    *first_include
}

/// `name` in the directory shown as `dir` ("" for the implied `.`): one
/// trailing `/` of `dir` is dropped, as fts does.
fn child_name(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_owned();
    }
    format!("{}/{name}", dir.strip_suffix('/').unwrap_or(dir))
}

impl<'a, W: Write> Search<'a, W> {
    fn delim(&self) -> u8 {
        if self.o.null_data { 0 } else { b'\n' }
    }

    /// @param o: options. @param m: matcher. @param out: output.
    /// @param with_filename: show names. @param complain: error reporter.
    fn new(o: &'a Options, m: &'a Matcher, out: W, with_filename: bool, complain: &'a dyn Fn(&str, &str)) -> Self {
        let glob = |include: bool, g: &String| (include, g.chars().collect());
        Search {
            o,
            m,
            cache: None,
            out,
            with_filename,
            complain,
            file_globs: o.selections.iter().map(|(include, g)| glob(*include, g)).collect(),
            dir_globs: o.exclude_dirs.iter().map(|g| glob(false, g)).collect(),
            quit: false,
            line_width: 19,
            used: false,
            error: false,
            success: false,
        }
    }

    /// A file that could not be searched.
    fn fail(&mut self, name: &str, what: &str) {
        if !self.o.no_messages {
            (self.complain)(name, what);
        }
        self.error = true;
    }

    /// Whether the globs leave out a file or directory named `name`.
    fn skipped(&self, name: &str, command_line: bool, is_dir: bool) -> bool {
        excluded(if is_dir { &self.dir_globs } else { &self.file_globs }, name, command_line)
    }

    /// @param path: file path. @param name: shown name.
    fn operand(&mut self, path: &Path, name: &str) -> Result<(), Failure> {
        let is_dir = match std::fs::metadata(path) {
            Ok(m) => m.is_dir(),
            Err(e) => {
                self.fail(name, &os_error_text(&e));
                return Ok(());
            }
        };
        if self.skipped(name, true, is_dir) {
            return Ok(());
        }
        if is_dir && self.o.dir_skip {
            return Ok(());
        }
        match (is_dir, self.o.recursive) {
            (true, Some(_)) => self.walk(path, name, &mut Vec::new()),
            (true, None) => {
                self.fail(name, "Is a directory");
                Ok(())
            }
            (false, _) => self.file(path, name),
        }
    }

    /// Searches the files under a directory in the order it lists them. @param dir: the directory. @param shown: how it is shown.
    /// @param inside: for -R, the directories being walked; a link back to one is a loop.
    fn walk(&mut self, dir: &Path, shown: &str, inside: &mut Vec<PathBuf>) -> Result<(), Failure> {
        let follow = self.o.recursive == Some(true);
        let depth = inside.len();
        if follow && let Ok(real) = std::fs::canonicalize(dir) {
            if inside.contains(&real) {
                if !self.o.no_messages {
                    (self.complain)(shown, "warning: recursive directory loop");
                }
                return Ok(());
            }
            inside.push(real);
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                self.fail(if shown.is_empty() { "." } else { shown }, &os_error_text(&e));
                return Ok(());
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    self.fail(if shown.is_empty() { "." } else { shown }, &os_error_text(&e));
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let child = child_name(shown, &name);
            let path = entry.path();
            let is_dir = match entry.file_type() {
                // -r passes over links met on the way; -R follows them.
                Ok(t) if t.is_symlink() && !follow => continue,
                Ok(t) if t.is_symlink() => match std::fs::metadata(&path) {
                    Ok(m) => m.is_dir(),
                    Err(e) => {
                        self.fail(&child, &os_error_text(&e));
                        continue;
                    }
                },
                Ok(t) => t.is_dir(),
                Err(e) => {
                    self.fail(&child, &os_error_text(&e));
                    continue;
                }
            };
            if self.skipped(&name, false, is_dir) {
                continue;
            }
            if is_dir {
                self.walk(&path, &child, inside)?;
            } else {
                self.file(&path, &child)?;
            }
            if self.quit {
                break;
            }
        }
        inside.truncate(depth);
        Ok(())
    }

    /// @param path: file path. @param name: shown name.
    fn file(&mut self, path: &Path, name: &str) -> Result<(), Failure> {
        if self.o.devices_skip
            && let Ok(meta) = std::fs::metadata(path)
            && !meta.is_file()
        {
            return Ok(());
        }
        self.line_width = match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => meta.len().to_string().len(),
            _ => 19,
        };
        match File::open(path) {
            Ok(mut f) => self.whole_input(&mut f, name),
            Err(e) => {
                self.fail(name, &os_error_text(&e));
                Ok(())
            }
        }
    }

    /// Searches one input and writes what follows it; a failed read is reported, any other failure ends `grep`. @param input: what to read. @param name: how it is shown.
    fn whole_input(&mut self, input: &mut impl Read, name: &str) -> Result<(), Failure> {
        let result = match self.input(input, name) {
            Ok(r) => r,
            Err(Failure::Read(e)) => {
                self.fail(name, &os_error_text(&e));
                return Ok(());
            }
            Err(Failure::Pattern(why)) => return Err(Failure::Pattern(format!("{name}: {why}"))),
            Err(other) => return Err(other),
        };
        if self.quit {
            return Ok(());
        }
        self.finish_input(name, &result)?;
        // Success is a selected line, with -L too (GNU grep 3.5 restored
        // this after 3.2-3.4 made it a listed file).
        self.success |= result.selected > 0;
        Ok(())
    }

    /// @param input: bytes to search. @param name: name shown in output.
    fn input(&mut self, input: &mut impl Read, name: &str) -> Result<InputResult, Failure> {
        let mut st = InputState {
            delim: self.delim(),
            selected: 0,
            binary: false,
            binary_selected: false,
            base: 0,
            lastout: None,
            pending: 0,
            lines: 0,
            counted: 0,
        };
        if self.o.max_count == Some(0) {
            return Ok(InputResult { selected: 0, binary_selected: false });
        }
        let lines_out = self.o.mode == Mode::Lines;
        let mut buf = vec![0u8; CHUNK];
        // `buf[..keep]`: lines already searched, kept for leading context.
        let (mut len, mut keep) = (0, 0);
        loop {
            if len == buf.len() {
                buf.resize(buf.len() * 2, 0);
            }
            let got = read_some(input, &mut buf[len..])?;
            let eof = got == 0;
            if !self.o.null_data && self.o.binary != BinaryFiles::Text && self.is_binary(&mut buf[len..len + got], &mut st) {
                return Ok(InputResult { selected: 0, binary_selected: false });
            }
            len += got;
            let end = if eof {
                len
            } else {
                match memchr::memrchr(self.delim(), &buf[keep..len]) {
                    Some(at) => keep + at + 1,
                    None => continue,
                }
            };
            let block = &buf[..end];
            let stop = self.block(block, keep, name, &mut st)?;
            if !stop && st.pending > 0 {
                self.pending_to(block, end, name, &mut st)?;
            }
            let maxed = self.o.max_count == Some(st.selected);
            if stop || eof || maxed && st.pending == 0 {
                return Ok(InputResult { selected: st.selected, binary_selected: st.binary_selected });
            }
            // Pass on what this block found before waiting for more input.
            self.out.flush().map_err(Failure::Write)?;
            // Keep the last lines a match in the next block may show before
            // it, back to the last line printed, as GNU grep does.
            let mut beg = end;
            if lines_out {
                let mut kept = 0;
                while kept < self.o.before && beg > 0 && st.lastout != Some(beg) {
                    kept += 1;
                    beg = match memchr::memrchr(self.delim(), &buf[..beg - 1]) {
                        Some(at) => at + 1,
                        None => 0,
                    };
                }
            }
            st.lastout = (st.lastout == Some(beg)).then_some(0);
            if self.o.line_number {
                debug_assert!(st.counted <= beg);
                st.lines += memchr::memchr_iter(self.delim(), &buf[st.counted..beg]).count() as u64;
                st.counted = 0;
            }
            buf.copy_within(beg..len, 0);
            st.base += beg as u64;
            len -= beg;
            keep = end - beg;
        }
    }

    /// Looks for NUL bytes, which make an input binary; each then ends a line, as in GNU grep. @param read: what was just read. @param st: input state.
    /// @returns whether the input is to be left (`-I`).
    fn is_binary(&self, read: &mut [u8], st: &mut InputState) -> bool {
        st.binary |= memchr::memchr(0, read).is_some();
        if st.binary {
            read.iter_mut().filter(|byte| **byte == 0).for_each(|byte| *byte = b'\n');
        }
        st.binary && self.o.binary == BinaryFiles::WithoutMatch
    }

    /// @param block: buffer. @param from: first whole line offset.
    /// @param name: shown name. @param st: input state.
    fn block(&mut self, block: &[u8], from: usize, name: &str, st: &mut InputState) -> Result<bool, Failure> {
        let mut swapped: Vec<u8> = Vec::new();
        if self.o.null_data && self.o.kind != Kind::Perl {
            for byte in block {
                swapped.push(match byte {
                    0 => b'\n',
                    b'\n' => 0,
                    _ => *byte,
                });
            }
        }
        let hay: &[u8] = if self.o.null_data && self.o.kind != Kind::Perl { &swapped } else { block };
        let max = self.o.max_count;
        let maxed = |st: &InputState| max == Some(st.selected);
        if self.o.invert {
            let mut start = from;
            while start < block.len() && !maxed(st) {
                let end = match memchr::memchr(self.delim(), &block[start..]) {
                    Some(i) => start + i,
                    None => block.len(),
                };
                if !self.m.is_match(hay, start, end)? && self.select(block, start, end, name, st)? {
                    return Ok(true);
                }
                start = end + 1;
            }
            return Ok(false);
        }
        let mut pos = from;
        while pos < block.len() && !maxed(st) {
            // The line holding a match end `e` (a non-empty match has its
            // last character at e-1, never a line end, so e is in its line).
            let Some(e) = self.m.first_end(hay, pos, block.len())? else { break };
            if e == block.len() && block.last() == Some(&self.delim()) {
                // An empty match after the last line end: no line there.
                break;
            }
            let start = match memchr::memrchr(self.delim(), &block[pos..e]) {
                Some(i) => pos + i + 1,
                None => pos,
            };
            let end = match memchr::memchr(self.delim(), &block[e..]) {
                Some(i) => e + i,
                None => block.len(),
            };
            if self.select(block, start, end, name, st)? {
                return Ok(true);
            }
            pos = end + 1;
        }
        Ok(false)
    }

    /// @param block: buffer. @param start: line start. @param end: line end. @param name: shown name. @param st: input state.
    fn select(&mut self, block: &[u8], start: usize, end: usize, name: &str, st: &mut InputState) -> Result<bool, Failure> {
        st.selected += 1;
        if st.binary {
            st.binary_selected = true;
        }
        if st.binary && self.o.mode == Mode::Lines {
            return Ok(self.o.max_count.is_none());
        }
        match self.o.mode {
            Mode::Quiet => {
                self.quit = true;
                return Ok(true);
            }
            Mode::FilesWith => {
                self.write_name_line(name)?;
                return Ok(true);
            }
            Mode::FilesWithout => return Ok(true),
            Mode::Count => {}
            Mode::Lines => {
                // GNU grep's prtext: the trailing context still owed, the
                // leading context, a separator when the group does not
                // follow the last line printed, then the line.
                if st.pending > 0 {
                    self.pending_to(block, start, name, st)?;
                }
                let bound = st.lastout.unwrap_or(0);
                let mut p = start;
                for _ in 0..self.o.before {
                    if p <= bound {
                        break;
                    }
                    p = match memchr::memrchr(self.delim(), &block[..p - 1]) {
                        Some(at) => at + 1,
                        None => 0,
                    };
                }
                if let Some(separator) = &self.o.group_separator
                    && self.used
                    && st.lastout != Some(p)
                {
                    self.out.write_all(separator.as_bytes()).map_err(Failure::Write)?;
                    self.out.write_all(&[self.delim()]).map_err(Failure::Write)?;
                }
                while p < start {
                    let line_end = match memchr::memchr(self.delim(), &block[p..]) {
                        Some(i) => p + i,
                        None => block.len(),
                    };
                    self.line(block, p, line_end, false, name, st)?;
                    p = line_end + 1;
                }
                self.line(block, start, end, true, name, st)?;
                st.pending = self.o.after;
                self.used = true;
            }
        }
        Ok(false)
    }

    /// @param block: buffer. @param lim: print before this offset. @param name: shown name. @param st: input state.
    fn pending_to(&mut self, block: &[u8], lim: usize, name: &str, st: &mut InputState) -> Result<(), Failure> {
        if st.binary && self.o.binary != BinaryFiles::Text {
            st.pending = 0;
            return Ok(());
        }
        let mut p = st.lastout.unwrap_or(0);
        while st.pending > 0 && p < lim {
            let end = match memchr::memchr(self.delim(), &block[p..]) {
                Some(i) => p + i,
                None => block.len(),
            };
            self.line(block, p, end, false, name, st)?;
            st.pending -= 1;
            p = end + 1;
        }
        Ok(())
    }

    /// @param block: buffer. @param start: line start. @param end: line end.
    /// @param selected: match or context. @param name: shown name. @param st: state.
    fn line(&mut self, block: &[u8], start: usize, end: usize, selected: bool, name: &str, st: &mut InputState) -> Result<(), Failure> {
        let line_no = if self.o.line_number { st.line_no(block, start) } else { 0 };
        if self.o.only_matching {
            // As GNU grep: -o shows the matches of matching lines, which
            // with -v are the context lines.
            if selected != self.o.invert {
                let sep = if self.o.invert { b'-' } else { b':' };
                self.print_matches(block, (start, end), line_no, name, sep, st)?;
            }
        } else {
            let offset = self.o.byte_offset.then_some(st.base + start as u64);
            self.prefix(name, line_no, offset, if selected { b':' } else { b'-' })?;
            self.out.write_all(&block[start..end]).map_err(Failure::Write)?;
            self.out.write_all(&[self.delim()]).map_err(Failure::Write)?;
        }
        st.lastout = Some((end + 1).min(block.len()));
        Ok(())
    }

    /// @param block: buffer. @param span: line start and end. @param line_no: line number.
    /// @param name: shown name. @param sep: separator byte. @param st: input state.
    fn print_matches(
        &mut self,
        block: &[u8],
        span: (usize, usize),
        line_no: u64,
        name: &str,
        sep: u8,
        st: &mut InputState,
    ) -> Result<(), Failure> {
        let (start, end) = span;
        let mut at = start;
        while at <= end {
            let Some((s, e)) = self.m.find(block, span, at)? else { break };
            // Longest first: the first alternative may match empty where a
            // later one matches more.
            let e = self.m.longest_end(&mut self.cache, block, s, e, end);
            if s == e {
                at = e + char_len(block, e);
                continue;
            }
            let offset = self.o.byte_offset.then_some(st.base + s as u64);
            self.prefix(name, line_no, offset, sep)?;
            self.out.write_all(&block[s..e]).map_err(Failure::Write)?;
            self.out.write_all(&[self.delim()]).map_err(Failure::Write)?;
            at = e;
        }
        Ok(())
    }

    /// @param name: shown name. @param line_no: line number. @param offset: byte offset. @param sep: separator.
    fn prefix(&mut self, name: &str, line_no: u64, offset: Option<u64>, sep: u8) -> Result<(), Failure> {
        let sep = char::from(sep);
        if self.with_filename {
            if self.o.null_sep {
                write!(self.out, "{name}").map_err(Failure::Write)?;
                self.out.write_all(&[0]).map_err(Failure::Write)?;
            } else {
                write!(self.out, "{name}{sep}").map_err(Failure::Write)?;
            }
        }
        if self.o.line_number {
            if self.o.initial_tab {
                write!(self.out, "{line_no:>width$}{sep}", width = self.line_width).map_err(Failure::Write)?;
            } else {
                write!(self.out, "{line_no}{sep}").map_err(Failure::Write)?;
            }
        }
        if let Some(offset) = offset {
            if self.o.initial_tab {
                write!(self.out, "{offset:>width$}{sep}", width = self.line_width).map_err(Failure::Write)?;
            } else {
                write!(self.out, "{offset}{sep}").map_err(Failure::Write)?;
            }
        }
        let prefix_shown = self.with_filename || self.o.line_number;
        if self.o.initial_tab && (prefix_shown || offset.is_some()) {
            self.out.write_all(b"\t").map_err(Failure::Write)?;
        }
        Ok(())
    }

    /// @param name: shown name.
    fn write_name_line(&mut self, name: &str) -> Result<(), Failure> {
        if self.o.null_sep {
            self.out.write_all(name.as_bytes()).map_err(Failure::Write)?;
            return self.out.write_all(&[0]).map_err(Failure::Write);
        }
        writeln!(self.out, "{name}").map_err(Failure::Write)
    }

    /// @param name: shown name. @param result: what the input gave.
    fn finish_input(&mut self, name: &str, result: &InputResult) -> Result<(), Failure> {
        if self.o.mode == Mode::Lines && self.o.binary == BinaryFiles::Binary && result.binary_selected {
            (self.complain)(name, "binary file matches");
        }
        match self.o.mode {
            Mode::Count if self.with_filename && self.o.null_sep => {
                self.out.write_all(name.as_bytes()).map_err(Failure::Write)?;
                self.out.write_all(&[0]).map_err(Failure::Write)?;
                writeln!(self.out, "{}", result.selected).map_err(Failure::Write)
            }
            Mode::Count if self.with_filename => writeln!(self.out, "{name}:{}", result.selected).map_err(Failure::Write),
            Mode::Count => writeln!(self.out, "{}", result.selected).map_err(Failure::Write),
            Mode::FilesWithout if result.selected == 0 => self.write_name_line(name),
            _ => Ok(()),
        }
    }
}

/// The length of the character at an offset: 1 past the end, and for a byte that is none. @param hay: what holds it. @param at: the offset.
fn char_len(hay: &[u8], at: usize) -> usize {
    let bytes = &hay[at.min(hay.len())..];
    (1..=4).find(|len| bytes.get(..*len).is_some_and(|bytes| std::str::from_utf8(bytes).is_ok())).unwrap_or(1)
}

/// The `grep` builtin.
pub struct Grep {
    args: Vec<CommandArg>,
}

impl ParseArgs for Grep {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - print lines that match patterns\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

const USAGE_LINE: &str = "Usage: grep [OPTION]... PATTERNS [FILE]...";

const HELP: &str = "Usage: grep [OPTION]... PATTERNS [FILE]...
Search for PATTERNS in each FILE.

Pattern selection and interpretation:
  -E, --extended-regexp     PATTERNS are extended regular expressions
  -F, --fixed-strings       PATTERNS are strings
  -G, --basic-regexp        PATTERNS are basic regular expressions
  -P, --perl-regexp         PATTERNS are Perl regular expressions
  -e, --regexp=PATTERNS     use PATTERNS for matching
  -f, --file=FILE           take PATTERNS from FILE
  -i, --ignore-case         ignore case distinctions in patterns and data
      --no-ignore-case      do not ignore case distinctions (default)
  -w, --word-regexp         match only whole words
  -x, --line-regexp         match only whole lines

Miscellaneous:
  -s, --no-messages         suppress error messages
  -v, --invert-match        select non-matching lines
  -V, --version             display version information and exit
      --help                display this help text and exit

Output control:
  -m, --max-count=NUM       stop after NUM selected lines
  -b, --byte-offset         print the byte offset with output lines
  -n, --line-number         print line number with output lines
      --line-buffered       flush output on every line
      --label=LABEL         use LABEL as the standard input file name prefix
      --binary-files=TYPE   assume that binary files are TYPE;
                            TYPE is 'binary', 'text', or 'without-match'
  -a, --text                equivalent to --binary-files=text
  -I                        equivalent to --binary-files=without-match
  -d, --directories=ACTION  how to handle directories;
                            ACTION is 'read', 'recurse' or 'skip'
  -U, --binary              do not strip CR characters at EOL
  -H, --with-filename       print file name with output lines
  -h, --no-filename         suppress the file name prefix on output
  -o, --only-matching       show only nonempty parts of lines that match
  -q, --quiet, --silent     suppress all normal output
  -L, --files-without-match  print only names of FILEs with no selected lines
  -l, --files-with-matches  print only names of FILEs with selected lines
  -c, --count               print only a count of selected lines per FILE
  -r, --recursive           search directories recursively
  -R, --dereference-recursive  likewise, but follow all symlinks
      --include=GLOB        search only files that match GLOB (a file pattern)
      --exclude=GLOB        skip files that match GLOB
      --exclude-dir=GLOB    skip directories that match GLOB

Context control:
  -B, --before-context=NUM  print NUM lines of leading context
  -A, --after-context=NUM   print NUM lines of trailing context
  -C, --context=NUM         print NUM lines of output context
  -NUM                      same as --context=NUM
      --group-separator=SEP  print SEP on line between matches with context
      --no-group-separator  do not print separator for matches with context
      --color[=WHEN],
      --colour[=WHEN]       accepted; WHEN is 'never' or 'auto' (no colour)

When FILE is '-', read standard input.  With no FILE, read '.' if
recursive, '-' otherwise.
Exit status is 0 if any line is selected, 1 otherwise;
if any error occurs and -q is not given, the exit status is 2.
";

impl<SE: ShellExtensions> Builtin<SE> for Grep {
    type Error = brush_core::Error;

    /// @param context: execution context.
    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let mut args = crate::builtin_io::arg_texts(&self.args);
        // `egrep` and `fgrep` are `grep -E "$@"` and `grep -F "$@"`, as GNU's scripts.
        match context.command_name.as_str() {
            "egrep" => args.insert(0, "-E".to_owned()),
            "fgrep" => args.insert(0, "-F".to_owned()),
            _ => {}
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if let Some(status) = exclude_before_error(&context, &args) {
            return Ok(ExecutionResult::new(status));
        }
        let status = match parse(&args) {
            Ok(Parsed::Run(o)) => run(&context, &o),
            Ok(Parsed::Help(files)) => match check_exclude_from(&context, &files) {
                Some(status) => status,
                None => print(&context, HELP),
            },
            Ok(Parsed::Version(files)) => match check_exclude_from(&context, &files) {
                Some(status) => status,
                None => print(&context, &format!("grep (lajush) {}\n", env!("CARGO_PKG_VERSION"))),
            },
            Err(ParseError::Usage(message)) => {
                let mut err = context.stderr();
                if !message.is_empty() {
                    let _ = writeln!(err, "grep: {message}");
                }
                let _ = writeln!(err, "{USAGE_LINE}\nTry 'grep --help' for more information.");
                2
            }
            Err(ParseError::Plain(message)) => {
                if let Some(program) = crate::system::program(&context) {
                    return crate::system::run(context, program, self.args).await;
                }
                let _ = writeln!(context.stderr(), "grep: {message}");
                2
            }
            Err(ParseError::Usage1(message)) => {
                let mut err = context.stderr();
                let _ = writeln!(err, "grep: {message}");
                let _ = writeln!(err, "{USAGE_LINE}\nTry 'grep --help' for more information.");
                1
            }
        };
        Ok(ExecutionResult::new(status))
    }
}

/// @param context: execution context. @param args: arguments.
fn exclude_before_error<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, args: &[&str]) -> Option<u8> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        i += 1;
        if arg == "--" {
            break;
        }
        if let Some(file) = arg
            .strip_prefix("--exclude-from=")
            .or_else(|| if arg.starts_with("--exclude-f") && !arg.contains('=') { args.get(i).copied() } else { None })
        {
            if file != "-"
                && let Err(e) = std::fs::read_to_string(context.shell.absolute_path(file))
            {
                let _ = writeln!(context.stderr(), "grep: {file}: {}", os_error_text(&e));
                return Some(2);
            }
            continue;
        }
        if matches!(arg, "-f" | "--file") {
            if let Some(file) = args.get(i)
                && *file != "-"
                && std::fs::read_to_string(context.shell.absolute_path(file)).is_err()
            {
                break;
            }
            i += 1;
            continue;
        }
        if matches!(arg, "-e" | "--regexp") {
            i += 1;
            continue;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 {
            let mut bad = false;
            for c in arg[1..].chars() {
                if !SPEC.flags.contains(c) && !SPEC.valued.contains(c) && !c.is_ascii_digit() {
                    bad = true;
                }
            }
            if bad {
                break;
            }
            if arg.contains('m') {
                let at = arg.find('m').unwrap_or(0);
                let value = if at + 1 < arg.len() { Some(&arg[at + 1..]) } else { args.get(i).copied() };
                if let Some(v) = value
                    && parse_max_count(v).is_err()
                {
                    break;
                }
            }
        }
        if let Some(kind) = arg.strip_prefix("--binary-files=")
            && !matches!(kind, "binary" | "text" | "without-match")
        {
            break;
        }
        if arg == "--binary-files"
            && let Some(kind) = args.get(i)
            && !matches!(*kind, "binary" | "text" | "without-match")
        {
            break;
        }
        if let Some(value) = arg.strip_prefix("--max-count=")
            && parse_max_count(value).is_err()
        {
            break;
        }
        if matches!(arg, "-d" | "--directories")
            && let Some(action) = args.get(i)
            && !matches!(*action, "read" | "recurse" | "skip" | "r" | "s")
        {
            break;
        }
        if matches!(arg, "-A" | "-B" | "-C")
            && let Some(value) = args.get(i)
            && context_length(value).is_err()
        {
            break;
        }
        if let Some(file) = arg.strip_prefix("--file=")
            && file != "-"
            && std::fs::read_to_string(context.shell.absolute_path(file)).is_err()
        {
            break;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            let wanted = rest.split('=').next().unwrap_or("");
            let mut count = 0;
            for entry in SPEC.long {
                if entry.0.starts_with(wanted) && entry.0 != "fixed-strings" {
                    count += 1;
                }
            }
            let mut exact = false;
            for entry in SPEC.long {
                if entry.0 == wanted {
                    exact = true;
                }
            }
            if count != 1 && !exact {
                break;
            }
        }
        if let Some(rest) = arg.strip_prefix("--") {
            let wanted = rest.split('=').next().unwrap_or("");
            let mut known = false;
            for entry in SPEC.long {
                if entry.0.starts_with(wanted) {
                    known = true;
                }
            }
            if !known {
                break;
            }
        }
    }
    None
}

/// @param context: execution context. @param files: exclude-from files.
fn check_exclude_from<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, files: &[String]) -> Option<u8> {
    for file in files {
        if file != "-"
            && let Err(e) = std::fs::read_to_string(context.shell.absolute_path(file))
        {
            let _ = writeln!(context.stderr(), "grep: {file}: {}", os_error_text(&e));
            return Some(2);
        }
    }
    None
}

fn print<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, text: &str) -> u8 {
    let mut out = context.stdout();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => 0,
        Err(e) => write_failed(context, &e),
    }
}

/// @param context: execution context. @param o: parsed options.
fn run<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, o: &Options) -> u8 {
    let complain = |message: &str| {
        let _ = writeln!(context.stderr(), "grep: {message}");
    };
    for source in &o.patterns {
        if let PatternSource::File(name) = source
            && name != "-"
            && device(context, name).is_none()
            && let Err(e) = std::fs::read_to_string(context.shell.absolute_path(name))
        {
            complain(&format!("{name}: {}", os_error_text(&e)));
            return 2;
        }
    }
    let mut pattern_stdin = String::new();
    if o.stdin_first == Some(true) {
        let _ = context.stdin().read_to_string(&mut pattern_stdin);
    }
    let mut exclude_texts: Vec<(usize, String)> = Vec::new();
    for (at, file) in &o.exclude_from {
        let read = if file == "-" && o.stdin_first == Some(true) {
            Ok(String::new())
        } else if file == "-" {
            let mut text = String::new();
            match context.stdin().read_to_string(&mut text) {
                Ok(_) => Ok(text),
                Err(e) => Err(e),
            }
        } else {
            std::fs::read_to_string(context.shell.absolute_path(file))
        };
        match read {
            Ok(text) => exclude_texts.push((*at, text)),
            Err(e) => {
                complain(&format!("{file}: {}", os_error_text(&e)));
                return 2;
            }
        }
    }
    // Patterns: each source may hold several, one per line.
    let mut patterns = Vec::new();
    for source in &o.patterns {
        match source {
            PatternSource::Text(text) => patterns.extend(text.split('\n').map(String::from)),
            PatternSource::File(name) => {
                let read = if name == "-" && o.stdin_first == Some(true) {
                    Ok(std::mem::take(&mut pattern_stdin))
                } else if name == "-" {
                    let mut text = String::new();
                    context.stdin().read_to_string(&mut text).map(|_| text)
                } else if let Some(mut file) = device(context, name) {
                    let mut text = String::new();
                    file.read_to_string(&mut text).map(|_| text)
                } else {
                    std::fs::read_to_string(context.shell.absolute_path(name))
                };
                match read {
                    Ok(text) => patterns.extend(text.lines().map(String::from)),
                    Err(e) => {
                        complain(&format!("{name}: {}", os_error_text(&e)));
                        return 2;
                    }
                }
            }
        }
    }
    let whole = o.line || o.word;
    let nothing = if o.invert { !patterns.is_empty() && !whole && patterns.iter().all(String::is_empty) } else { patterns.is_empty() };
    if (o.max_count == Some(0) || nothing) && o.mode != Mode::FilesWithout {
        return 1;
    }
    // Warnings show only when every pattern is valid, as in GNU grep.
    let mut warnings = Vec::new();
    let matcher = match Matcher::new(o, &patterns, &mut warnings) {
        Ok(m) => m,
        Err(message) => {
            complain(&message);
            return 2;
        }
    };
    for warning in &warnings {
        complain(&format!("warning: {warning}"));
    }
    // -r with no file searches `.`, naming what it finds without `./`.
    let implied_dot = o.files.is_empty() && o.recursive.is_some();
    let files: Vec<&str> = if o.files.is_empty() { vec!["-"] } else { o.files.iter().map(String::as_str).collect() };
    // Names show for several files, and for -r when its one file is a
    // directory (GNU: "grep -r PATTERN NONDIRECTORY" shows none).
    let with_filename = o.with_filename.unwrap_or_else(|| match files.as_slice() {
        _ if implied_dot => true,
        [one] if o.recursive.is_some() && *one != "-" => std::fs::metadata(context.shell.absolute_path(one)).is_ok_and(|m| m.is_dir()),
        [_] => false,
        _ => true,
    });
    let complain_about = |name: &str, what: &str| complain(&format!("{name}: {what}"));
    let mut search = Search::new(o, &matcher, BufWriter::with_capacity(CHUNK, context.stdout()), with_filename, &complain_about);
    let mut inserted = 0usize;
    for (at, text) in &exclude_texts {
        for line in text.lines() {
            search.file_globs.insert(at + inserted, (false, line.chars().collect()));
            inserted += 1;
        }
    }
    if implied_dot {
        if let Err(e) = search.walk(&context.shell.absolute_path("."), "", &mut Vec::new()) {
            return failed(context, &e);
        }
    } else {
        for &file in &files {
            if file == "-" {
                search.line_width = 19;
            }
            let searched = if file == "-" {
                search.whole_input(&mut context.stdin(), o.label.as_deref().unwrap_or(STDIN_NAME))
            } else if let Some(mut input) = device(context, file) {
                if o.devices_skip || search.skipped(file, true, false) { Ok(()) } else { search.whole_input(&mut input, file) }
            } else {
                search.operand(&context.shell.absolute_path(file), file)
            };
            if let Err(e) = searched {
                return failed(context, &e);
            }
            if search.quit {
                break;
            }
        }
    }
    if search.quit {
        return 0;
    }
    if let Err(e) = search.out.flush() {
        return write_failed(context, &e);
    }
    match (search.error, search.success) {
        (true, _) => 2,
        (false, true) => 0,
        (false, false) => 1,
    }
}

/// The status for what ended `grep`. @param context: the running command. @param failure: what it was.
fn failed<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, failure: &Failure) -> u8 {
    match failure {
        Failure::Read(e) | Failure::Write(e) => write_failed(context, e),
        Failure::Pattern(why) => {
            let _ = writeln!(context.stderr(), "grep: {why}");
            2
        }
    }
}

/// The status for a failed write: quiet when the reader went away (as the
/// other builtins end), otherwise reported.
fn write_failed<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, e: &io::Error) -> u8 {
    if e.kind() == io::ErrorKind::BrokenPipe {
        return BROKEN_PIPE_STATUS;
    }
    let _ = writeln!(context.stderr(), "grep: write error: {}", describe(e));
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str]) -> Options {
        match parse(args) {
            Ok(Parsed::Run(o)) => o,
            other => panic!("{args:?}: {other:?}"),
        }
    }

    #[test]
    fn options_and_patterns() {
        let o = options(&["-inE", "a|b", "f", "g"]);
        assert_eq!((o.kind, o.ignore_case, o.line_number), (Kind::Extended, true, true));
        assert_eq!(o.patterns, [PatternSource::Text("a|b".into())]);
        assert_eq!(o.files, ["f", "g"]);
        let o = options(&["-e", "x", "-fpats", "f"]);
        assert_eq!(o.patterns, [PatternSource::Text("x".into()), PatternSource::File("pats".into())]);
        assert_eq!(o.files, ["f"]);
        assert_eq!(options(&["-c", "-q", "x"]).mode, Mode::Quiet);
        assert_eq!(options(&["-q", "-c", "x"]).mode, Mode::Quiet);
        assert_eq!(options(&["-qc", "x"]).mode, Mode::Quiet);
        let o = options(&["-e", "-q", "f"]);
        assert_eq!((o.mode, o.patterns), (Mode::Lines, vec![PatternSource::Text("-q".into())]));
        assert_eq!(options(&["-m", "3", "x"]).max_count, Some(3));
        assert_eq!(options(&["--max-count=0", "x"]).max_count, Some(0));
        assert_eq!(options(&["x", "-h"]).with_filename, Some(false));
        assert_eq!((options(&["-FF", "x"]).kind, options(&["-P", "x"]).kind), (Kind::Fixed, Kind::Perl));
        assert_eq!(parse(&["-FG", "x"]), Err(ParseError::Plain("conflicting matchers specified".into())));
    }

    #[test]
    fn errors() {
        assert_eq!(parse(&[]), Err(ParseError::Usage(String::new())));
        assert_eq!(parse(&["-m", "x", "p"]), Err(ParseError::Plain("invalid max count".into())));
        assert_eq!(parse(&["-k", "x"]), Err(ParseError::Usage("invalid option -- 'k'".into())));
        let bad = |n: &str| Err(ParseError::Plain(format!("{n}: invalid context length argument")));
        assert_eq!(parse(&["-A", "x", "p"]), bad("x"));
        assert_eq!(parse(&["-C", "-1", "p"]), bad("-1"));
        assert_eq!(parse(&["--before-context=2x", "p"]), bad("2x"));
        assert_eq!(parse(&["-B", "", "p"]), bad(""));
        assert_eq!(parse(&["--color=sometimes", "p"]), Ok(Parsed::Help(Vec::new())));
        assert_eq!(parse(&["-V", "--color=zzz"]), Ok(Parsed::Version(Vec::new())));
        assert!(parse(&["--color=zzz", "--bogus"]).is_err());
        assert!(matches!(parse(&["--color=always", "p"]), Err(ParseError::Plain(m)) if m.contains("always")));
    }

    #[test]
    fn context_and_file_options() {
        let o = options(&["x"]);
        assert_eq!((o.before, o.after, o.group_separator), (0, 0, None));
        let o = options(&["-C1", "-A0", "x"]);
        assert_eq!((o.before, o.after, o.group_separator.as_deref()), (1, 0, Some("--")));
        let o = options(&["-A0", "-C", "1", "x"]);
        assert_eq!((o.before, o.after), (1, 0));
        assert_eq!((options(&["-12", "x"]).before, options(&["-n2", "x"]).after), (12, 2));
        assert_eq!(options(&["-007", "x"]).after, 7);
        // Digits join only within one argument, with nothing between them.
        assert_eq!(options(&["-1", "-2", "x"]).after, 2);
        assert_eq!(options(&["-1n2", "x"]).after, 2);
        assert_eq!(options(&["-1", "-n", "-2", "x"]).after, 2);
        assert_eq!(options(&["-C", " +3", "x"]).after, 3);
        assert_eq!(options(&["-C", "-0", "x"]).after, 0);
        assert_eq!(options(&["-C", "99999999999999999999999", "x"]).after, usize::MAX);
        assert_eq!(options(&["-C1", "--no-group-separator", "x"]).group_separator, None);
        assert_eq!(options(&["-A1", "--group-separator=::", "x"]).group_separator.as_deref(), Some("::"));
        assert_eq!(options(&["--group-separator=::", "x"]).group_separator, None);
        assert_eq!((options(&["-r", "x"]).recursive, options(&["-R", "-r", "x"]).recursive), (Some(false), Some(true)));
        let o = options(&["--include=*.c", "--exclude", "a*", "--exclude-dir=d//", "--exclude-dir=/", "--color", "--colour=never", "x"]);
        assert_eq!(o.selections, [(true, "*.c".into()), (false, "a*".into())]);
        assert_eq!(o.exclude_dirs, ["d", "/"]);
    }

    #[test]
    fn include_and_exclude_as_gnulib() {
        let globs = |list: &[(bool, &str)]| list.iter().map(|(i, g)| (*i, g.chars().collect())).collect::<Vec<_>>();
        let inc_txt = globs(&[(true, "*.txt")]);
        assert!(!excluded(&inc_txt, "a.txt", false));
        assert!(excluded(&inc_txt, "a.md", false));
        // The last glob that matches decides; with none, the first's opposite.
        let both = globs(&[(false, "*.txt"), (true, "*.txt")]);
        assert!(!excluded(&both, "a.txt", false));
        assert!(!excluded(&both, "a.md", false));
        let narrowed = globs(&[(true, "*.txt"), (false, "one*")]);
        assert!(excluded(&narrowed, "one.txt", false));
        assert!(excluded(&narrowed, "top.md", false));
        assert!(!excluded(&narrowed, "three.txt", false));
        // A command-line name may match after a `/`; one met in a walk not.
        let dirs = globs(&[(false, "deep")]);
        assert!(excluded(&dirs, "rt/a/deep", true));
        assert!(!excluded(&dirs, "rt/a/deep", false));
        assert!(excluded(&dirs, "deep", false));
        assert!(!excluded(&[], "x", true));
        assert_eq!(
            (child_name("", "a"), child_name("rt", "a"), child_name("rt/", "a"), child_name("rt//", "a")),
            ("a".into(), "rt/a".into(), "rt/a".into(), "rt//a".into())
        );
    }

    /// Runs a search over `input` with `args`; returns the output.
    fn grep(args: &[&str], input: &[u8]) -> String {
        let o = options(args);
        let patterns: Vec<String> = o
            .patterns
            .iter()
            .flat_map(|p| match p {
                PatternSource::Text(t) => t.split('\n').map(String::from).collect::<Vec<_>>(),
                PatternSource::File(_) => unreachable!(),
            })
            .collect();
        let m = Matcher::new(&o, &patterns, &mut Vec::new()).unwrap();
        let complain = |_: &str, _: &str| {};
        let mut s = Search::new(&o, &m, Vec::new(), false, &complain);
        let r = s.input(&mut &input[..], "-").ok().unwrap();
        s.finish_input("-", &r).ok().unwrap();
        String::from_utf8(s.out).unwrap()
    }

    #[test]
    fn lines_numbers_and_matches() {
        let text = b"one\ntwo\nthree\n\nfour";
        assert_eq!(grep(&["o"], text), "one\ntwo\nfour\n");
        assert_eq!(grep(&["-n", "o"], text), "1:one\n2:two\n5:four\n");
        assert_eq!(grep(&["-vn", "o"], text), "3:three\n4:\n");
        assert_eq!(grep(&["-c", ""], text), "5\n");
        assert_eq!(grep(&["-n", "^$"], text), "4:\n");
        assert_eq!(grep(&["-n", "r$"], text), "5:four\n");
        assert_eq!(grep(&["-o", "[eo]"], text), "o\ne\no\ne\ne\no\n");
        assert_eq!(grep(&["-on", "e*"], b"xee\ny"), "1:ee\n");
        assert_eq!(grep(&["-oE", "a|ab|abc"], b"abcd"), "abc\n");
        assert_eq!(grep(&["-m", "2", "o"], text), "one\ntwo\n");
        assert_eq!(grep(&["-cm", "2", "o"], text), "2\n");
    }

    /// Lines longer than a read, and line numbers across reads.
    #[test]
    fn long_lines_and_many_reads() {
        let mut text = Vec::new();
        for i in 0..50_000 {
            text.extend_from_slice(format!("line {i}\n").as_bytes());
        }
        text.extend(std::iter::repeat_n(b'x', 3 * CHUNK));
        text.extend_from_slice(b"needle\nlast\n");
        assert_eq!(grep(&["-n", "^line 49999$"], &text), "50000:line 49999\n");
        assert_eq!(grep(&["-c", "needle"], &text), "1\n");
        assert_eq!(grep(&["-n", "last"], &text), "50002:last\n");
        // Context across reads: the lines before a match in the next read.
        assert_eq!(grep(&["-n", "-B2", "-A1", "needle"], &text).lines().count(), 4);
        assert!(grep(&["-n", "-B2", "needle"], &text).starts_with("49999-line 49998\n50000-line 49999\n50001:"));
        assert_eq!(grep(&["-c", "-C3", "line 4999[89]"], &text), "2\n");
        assert_eq!(
            grep(&["-n", "-C1", "^line 1000[05]$"], &text),
            "10000-line 9999\n10001:line 10000\n10002-line 10001\n--\n10005-line 10004\n10006:line 10005\n10007-line 10006\n"
        );
    }

    #[test]
    fn binary_files_and_byte_offset() {
        let bin: &[u8] = b"hello\0world\nhello again\nbye\n";
        assert_eq!(grep(&["hello"], bin), "");
        assert_eq!(grep(&["-I", "hello"], bin), "");
        assert_eq!(grep(&["-a", "hello"], bin), "hello\0world\nhello again\n");
        assert_eq!(grep(&["--binary-files=text", "hello"], bin), "hello\0world\nhello again\n");
        assert_eq!(grep(&["-I", "-c", "hello"], bin), "0\n");
        assert_eq!(grep(&["-c", "hello"], bin), "2\n");
        assert_eq!(grep(&["-I", "-l", "hello"], bin), "");
        assert_eq!(grep(&["-l", "hello"], bin), "-\n");
        assert_eq!(grep(&["-I", "-L", "hello"], bin), "-\n");
        assert_eq!(grep(&["-L", "hello"], bin), "");
        assert_eq!(grep(&["-I", "-v", "hello"], bin), "");
        assert_eq!(grep(&["-Ia", "hello"], bin), "hello\0world\nhello again\n");
        assert_eq!(grep(&["-aI", "hello"], bin), "");
        assert_eq!(options(&["-I", "x"]).binary, BinaryFiles::WithoutMatch);
        assert_eq!(parse(&["--binary-files=zzz", "x"]), Err(ParseError::Plain("unknown binary-files type".into())));
        assert_eq!(parse(&["-V"]), Ok(Parsed::Version(Vec::new())));
        assert_eq!(parse(&["--help", "--version"]), Ok(Parsed::Version(Vec::new())));
        assert_eq!(parse(&["--version", "--help"]), Ok(Parsed::Version(Vec::new())));
        assert!(parse(&["-V", "--bogus"]).is_err());
        assert!(matches!(parse(&["-V", "-d", "foo", "x"]), Err(ParseError::Usage1(_))));
        assert_eq!(parse(&["-V", "-P", "x"]), Ok(Parsed::Version(Vec::new())));
        assert_eq!(options(&["--label=LBL", "x"]).label.as_deref(), Some("LBL"));
        let text = b"bye\nhello x\nhello y\n";
        assert_eq!(grep(&["-b", "hello"], text), "4:hello x\n12:hello y\n");
        assert_eq!(grep(&["-bn", "hello"], text), "2:4:hello x\n3:12:hello y\n");
        assert_eq!(grep(&["-bo", "hello"], text), "4:hello\n12:hello\n");
        assert_eq!(grep(&["-b", "-B1", "hello x"], text), "0-bye\n4:hello x\n");
    }

    #[test]
    fn binary_flag_and_directories() {
        let text = b"hello\nbye\n";
        assert_eq!(grep(&["-U", "hello"], text), "hello\n");
        assert_eq!(grep(&["--binary", "hello"], text), "hello\n");
        assert!(options(&["-d", "skip", "x"]).dir_skip);
        assert!(options(&["--directories=skip", "x"]).dir_skip);
        assert!(options(&["-dskip", "x"]).dir_skip);
        assert!(options(&["-d", "s", "x"]).dir_skip);
        assert_eq!(options(&["-d", "recurse", "x"]).recursive, Some(false));
        assert_eq!(options(&["-d", "read", "x"]).recursive, None);
        assert_eq!(options(&["-r", "-d", "read", "x"]).recursive, None);
        assert_eq!(options(&["-d", "recurse", "-d", "read", "x"]).recursive, None);
        assert!(!options(&["-d", "skip", "-r", "x"]).dir_skip);
        assert_eq!(options(&["-d", "skip", "-r", "x"]).recursive, Some(false));
        assert!(matches!(parse(&["-d", "foo", "x"]), Err(ParseError::Usage1(_))));
        assert!(matches!(parse(&["-d", "r", "x"]), Err(ParseError::Usage1(_))));
    }

    #[test]
    fn context_lines() {
        let text = b"one\ntwo\nmatch a\nthree\nmatch b\nfour\nfive\nsix\nmatch c";
        assert_eq!(grep(&["-A1", "match"], text), "match a\nthree\nmatch b\nfour\n--\nmatch c\n");
        assert_eq!(grep(&["-nB1", "match"], text), "2-two\n3:match a\n4-three\n5:match b\n--\n8-six\n9:match c\n");
        assert_eq!(grep(&["-A0", "match"], text), "match a\n--\nmatch b\n--\nmatch c\n");
        assert_eq!(grep(&["-m1", "-A2", "match"], text), "match a\nthree\nmatch b\n");
        assert_eq!(grep(&["-v", "-A1", "-e", "o", "-e", "i"], text), "match a\nthree\nmatch b\nfour\n--\nmatch c\n");
        assert_eq!(grep(&["-o", "-C1", "match ."], text), "match a\nmatch b\n--\nmatch c\n");
        assert_eq!(grep(&["-c", "-C1", "match"], text), "3\n");
    }
}
