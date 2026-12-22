//! In-process `wc`: GNU coreutils 9.12's `wc` in a UTF-8 locale, with
//! nothing started and no fallback.
//!
//! Options: `-c`/`--bytes`, `-m`/`--chars`, `-l`/`--lines`, `-w`/`--words`,
//! `-L`/`--max-line-length`, `--files0-from=F` (`-` for standard input),
//! `--total=auto|always|only|never` (or a unique prefix), and `--debug`,
//! which is accepted but prints nothing (GNU names its CPU acceleration).
//!
//! Counting follows GNU: a word is a run of anything but white space, where
//! bytes that are not UTF-8 and unprintable characters are part of words,
//! and the no-break spaces U+00A0, U+2007, U+202F and U+2060 separate them;
//! `-m` does not count bytes that are not UTF-8; `-L` is the widest line in
//! display columns, with tabs to the next multiple of 8 and CR and FF ending
//! a line. Only `-l` counts line feeds alone (vectorized, by memchr), and
//! `-c` alone on a regular file reads nothing.
//!
//! Known gap: a name holding a line feed is printed as is (GNU quotes it).

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::OpenFiles;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use unicode_width::UnicodeWidthChar;

use crate::builtin_io::{BROKEN_PIPE_STATUS, CHUNK, Failure, describe, device, os_error_text, quote, read_some, regular_file};
use crate::getopt::{Item, Spec, argmatch, scan};
use crate::stop::Watched;
use crate::utf8::{Decoded, decode};

const SPEC: Spec = Spec {
    flags: "clmwL",
    valued: "",
    optional: &[],
    long: &[
        ("bytes", false),
        ("chars", false),
        ("lines", false),
        ("words", false),
        ("debug", false),
        ("files0-from", true),
        ("max-line-length", false),
        ("total", true),
        ("help", false),
        ("version", false),
    ],
};

/// Which counts to print, in GNU's column order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Want {
    pub lines: bool,
    pub words: bool,
    pub chars: bool,
    pub bytes: bool,
    pub max_line: bool,
}

impl Want {
    fn how_many(self) -> usize {
        [self.lines, self.words, self.chars, self.bytes, self.max_line].iter().filter(|w| **w).count()
    }

    /// Whether the input must be decoded, not only scanned for line feeds.
    fn decodes(self) -> bool {
        self.words || self.chars || self.max_line
    }
}

/// When to print the `total` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Total {
    /// With more than one input.
    Auto,
    Always,
    /// The total alone, without a name.
    Only,
    Never,
}

const TOTALS: [(&str, Total); 4] = [("auto", Total::Auto), ("always", Total::Always), ("only", Total::Only), ("never", Total::Never)];

/// A parsed `wc` command line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Options {
    pub want: Want,
    pub total: Total,
    pub files0_from: Option<String>,
    /// The operands; none means standard input, unnamed.
    pub files: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Parsed {
    Run(Options),
    Help,
    Version,
}

/// A command line `wc` cannot run: the text after `wc: `, followed by a
/// pointer to `--help`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UsageText(pub String);

/// Reads `wc`'s arguments.
pub(crate) fn parse(args: &[&str]) -> Result<Parsed, UsageText> {
    let mut want = Want::default();
    let mut total = Total::Auto;
    let mut files0_from = None;
    let mut files = Vec::new();
    for item in scan(args, &SPEC) {
        match item.map_err(UsageText)? {
            Item::Operand(file) => files.push(file),
            Item::Short('c', _) | Item::Long("bytes", _) => want.bytes = true,
            Item::Short('m', _) | Item::Long("chars", _) => want.chars = true,
            Item::Short('l', _) | Item::Long("lines", _) => want.lines = true,
            Item::Short('w', _) | Item::Long("words", _) => want.words = true,
            Item::Short('L', _) | Item::Long("max-line-length", _) => want.max_line = true,
            Item::Long("files0-from", Some(v)) => files0_from = Some(v),
            Item::Long("total", Some(v)) => total = total_mode(&v)?,
            Item::Long("debug", _) => {}
            Item::Long("help", _) => return Ok(Parsed::Help),
            Item::Long("version", _) => return Ok(Parsed::Version),
            other => unreachable!("{other:?} is in SPEC but not handled"),
        }
    }
    if want.how_many() == 0 {
        (want.lines, want.words, want.bytes) = (true, true, true);
    }
    if let (Some(_), Some(extra)) = (&files0_from, files.first()) {
        return Err(UsageText(format!("extra operand {}\nfile operands cannot be combined with --files0-from", quote(extra))));
    }
    Ok(Parsed::Run(Options { want, total, files0_from, files }))
}

/// `--total`'s value: a name or a unique prefix of one.
fn total_mode(value: &str) -> Result<Total, UsageText> {
    argmatch("--total", value, &TOTALS).map_err(UsageText)
}

/// The counts of one input, or of all; `max_line` is 0 unless `-L` was
/// asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub lines: u64,
    pub words: u64,
    pub chars: u64,
    pub bytes: u64,
    pub max_line: u64,
}

impl Counts {
    fn add(&mut self, other: &Counts) {
        self.lines += other.lines;
        self.words += other.words;
        self.chars += other.chars;
        self.bytes += other.bytes;
        self.max_line = self.max_line.max(other.max_line);
    }
}

/// White space for words other than ASCII's: glibc's `iswspace` in a UTF-8
/// locale, plus the no-break spaces GNU `wc` adds (U+0085 is neither).
fn wide_space(c: char) -> bool {
    matches!(
        c,
        '\u{1680}' | '\u{2000}'..='\u{200A}' | '\u{2028}' | '\u{2029}' | '\u{205F}' | '\u{3000}' | '\u{00A0}' | '\u{202F}' | '\u{2060}'
    )
}

/// Columns a character takes, as glibc's `wcwidth` in a UTF-8 locale; GNU
/// adds nothing for characters glibc does not count as printable, which
/// include the line and paragraph separators.
pub(crate) fn display_width(c: char) -> u64 {
    if matches!(c, '\u{2028}' | '\u{2029}') {
        return 0;
    }
    c.width().map_or(0, |w| w as u64)
}

/// Whether an ASCII byte separates words: tab, LF, VT, FF, CR or space.
fn ascii_space(b: u8) -> bool {
    b == b' ' || (9..=13).contains(&b)
}

/// How many words start in `data` (a byte that is not ASCII white space
/// after one that is, or first after `prev_space`), and whether every byte
/// is ASCII. The reference for [`word_starts`].
fn word_starts_scalar(data: &[u8], prev_space: bool) -> (u64, bool) {
    let mut prev = prev_space;
    let mut starts = 0;
    for &b in data {
        let space = ascii_space(b);
        starts += u64::from(prev && !space);
        prev = space;
    }
    (starts, data.is_ascii())
}

/// [`word_starts_scalar`], 16 bytes at a time with SSE2, which every
/// x86-64 processor has.
#[cfg(target_arch = "x86_64")]
fn word_starts(data: &[u8], prev_space: bool) -> (u64, bool) {
    use std::arch::x86_64::{
        __m128i, _mm_andnot_si128, _mm_cmpeq_epi8, _mm_cvtsi128_si64, _mm_loadu_si128, _mm_min_epu8, _mm_movemask_epi8, _mm_or_si128,
        _mm_sad_epu8, _mm_set1_epi8, _mm_setzero_si128, _mm_sub_epi8, _mm_unpackhi_epi64,
    };
    if data.len() < 17 {
        return word_starts_scalar(data, prev_space);
    }
    // Block k covers data[1 + 16k..] and compares it with the byte before.
    let body = &data[1..];
    let before = &data[..data.len() - 1];
    let blocks = body.len() / 16;
    let mut starts = u64::from(prev_space && !ascii_space(data[0]));
    // SAFETY: SSE2 is part of the x86-64 baseline, so these intrinsics are
    // always available; every load reads one 16-byte chunk of a slice.
    let simd_ascii = unsafe {
        let space = |x: __m128i| {
            let shifted = _mm_sub_epi8(x, _mm_set1_epi8(9));
            // 9..=13 become 0..=4, everything else 5 or more (wrapping).
            let control = _mm_cmpeq_epi8(_mm_min_epu8(shifted, _mm_set1_epi8(4)), shifted);
            _mm_or_si128(control, _mm_cmpeq_epi8(x, _mm_set1_epi8(b' ' as i8)))
        };
        let lane_sum = |acc: __m128i| {
            let sums = _mm_sad_epu8(acc, _mm_setzero_si128());
            (_mm_cvtsi128_si64(sums) as u64) + (_mm_cvtsi128_si64(_mm_unpackhi_epi64(sums, sums)) as u64)
        };
        let mut acc = _mm_setzero_si128();
        let mut seen = _mm_setzero_si128();
        let mut in_acc = 0u32;
        for (cur, prev) in body.as_chunks::<16>().0.iter().zip(before.as_chunks::<16>().0) {
            let c = _mm_loadu_si128(cur.as_ptr().cast());
            let p = _mm_loadu_si128(prev.as_ptr().cast());
            // A lane is all ones where a word starts; subtracting adds one.
            acc = _mm_sub_epi8(acc, _mm_andnot_si128(space(c), space(p)));
            seen = _mm_or_si128(seen, c);
            in_acc += 1;
            // A byte lane holds at most 255.
            if in_acc == 255 {
                starts += lane_sum(acc);
                acc = _mm_setzero_si128();
                in_acc = 0;
            }
        }
        starts += lane_sum(acc);
        _mm_movemask_epi8(seen) == 0
    };
    let done = blocks * 16;
    let (rest, rest_ascii) = word_starts_scalar(&body[done..], ascii_space(data[done]));
    (starts + rest, simd_ascii && rest_ascii && data[0].is_ascii())
}

#[cfg(not(target_arch = "x86_64"))]
fn word_starts(data: &[u8], prev_space: bool) -> (u64, bool) {
    word_starts_scalar(data, prev_space)
}

/// Counts one input as it is fed, in reads of any size.
pub(crate) struct Counter {
    want: Want,
    counts: Counts,
    in_word: bool,
    line_pos: u64,
    /// The start of a character the last read ended in.
    pending: Vec<u8>,
}

impl Counter {
    pub(crate) fn new(want: Want) -> Self {
        Self { want, counts: Counts::default(), in_word: false, line_pos: 0, pending: Vec::with_capacity(4) }
    }

    pub(crate) fn feed(&mut self, data: &[u8]) {
        self.counts.bytes += data.len() as u64;
        if !self.want.decodes() {
            self.counts.lines += memchr::memchr_iter(b'\n', data).count() as u64;
            return;
        }
        let mut data = data;
        // Complete the character the last read ended in, a byte at a time.
        while !self.pending.is_empty() {
            let Some((&b, rest)) = data.split_first() else { return };
            self.pending.push(b);
            data = rest;
            match decode(&self.pending) {
                Decoded::Short => {}
                Decoded::Char(c, _) => {
                    self.pending.clear();
                    self.char(c);
                }
                // May leave the start of another character pending.
                Decoded::Invalid => self.flush_pending_invalid(),
            }
        }
        if !self.want.max_line && self.ascii_block(data) {
            return;
        }
        let mut at = 0;
        while at < data.len() {
            let b = data[at];
            if b.is_ascii() {
                self.char(char::from(b));
                at += 1;
                continue;
            }
            match decode(&data[at..]) {
                Decoded::Char(c, len) => {
                    self.char(c);
                    at += len;
                }
                Decoded::Invalid => {
                    self.invalid();
                    at += 1;
                }
                Decoded::Short => {
                    self.pending.extend_from_slice(&data[at..]);
                    return;
                }
            }
        }
    }

    /// The pending bytes do not form a character: the first is invalid, the
    /// rest are read again.
    fn flush_pending_invalid(&mut self) {
        let rest: Vec<u8> = self.pending.drain(..).skip(1).collect();
        self.invalid();
        self.feed_again(&rest);
    }

    /// Feeds bytes already counted in `bytes`.
    fn feed_again(&mut self, data: &[u8]) {
        let bytes = self.counts.bytes;
        self.feed(data);
        self.counts.bytes = bytes;
    }

    /// Counts text that is all ASCII, without `-L`: lines and characters by
    /// count, words by where white space ends. Returns false, counting
    /// nothing, when the text is not all ASCII.
    fn ascii_block(&mut self, data: &[u8]) -> bool {
        let Some(&last) = data.last() else { return true };
        let (starts, ascii) = word_starts(data, !self.in_word);
        if !ascii {
            return false;
        }
        self.counts.chars += data.len() as u64;
        self.counts.lines += memchr::memchr_iter(b'\n', data).count() as u64;
        self.counts.words += starts;
        self.in_word = !ascii_space(last);
        true
    }

    /// A byte that is not UTF-8: part of a word, no column, no character.
    fn invalid(&mut self) {
        self.start_word();
    }

    fn start_word(&mut self) {
        if !self.in_word {
            self.counts.words += 1;
            self.in_word = true;
        }
    }

    fn end_line(&mut self) {
        self.counts.max_line = self.counts.max_line.max(self.line_pos);
        self.line_pos = 0;
    }

    fn char(&mut self, c: char) {
        self.counts.chars += 1;
        match c {
            '\n' => {
                self.counts.lines += 1;
                self.end_line();
            }
            '\r' | '\x0c' => self.end_line(),
            '\t' => self.line_pos += 8 - self.line_pos % 8,
            ' ' => self.line_pos += 1,
            '\x0b' => {}
            _ => {
                self.line_pos += display_width(c);
                if !wide_space(c) {
                    self.start_word();
                    return;
                }
            }
        }
        self.in_word = false;
    }

    pub(crate) fn finish(mut self) -> Counts {
        let pending = std::mem::take(&mut self.pending);
        for _ in pending {
            self.invalid();
        }
        self.end_line();
        if !self.want.max_line {
            // Not tracked on every path without -L.
            self.counts.max_line = 0;
        }
        self.counts
    }
}

/// Counts what `from` holds from where it stands.
fn count_stream(from: &mut impl Read, want: Want) -> (Counts, Option<io::Error>) {
    let mut counter = Counter::new(want);
    let mut buf = vec![0u8; CHUNK * 4];
    loop {
        match read_some(from, &mut buf) {
            Ok(0) => return (counter.finish(), None),
            Ok(got) => counter.feed(&buf[..got]),
            Err(Failure::Read(e) | Failure::Write(e)) => return (counter.finish(), Some(e)),
        }
    }
}

/// Counts a regular file from where it stands; `-c` alone takes the size
/// and moves to the end, as GNU leaves it.
fn count_file(file: &mut File, want: Want) -> (Counts, Option<io::Error>) {
    if want == (Want { bytes: true, ..Want::default() })
        && let Ok(at) = file.stream_position()
        && let Ok(end) = file.seek(SeekFrom::End(0))
    {
        return (Counts { bytes: end.saturating_sub(at), ..Counts::default() }, None);
    }
    count_stream(file, want)
}

/// The column width, as GNU computes it before counting: one input with one
/// count, the total alone, and names read from a stream print at width 1.
/// Otherwise the digits of the size of every regular input that could be
/// examined, and at least 7 when one of them is something else (a pipe, a
/// device or a directory).
pub(crate) fn column_width(want: Want, total: Total, inputs: &[Option<Kind>]) -> usize {
    if total == Total::Only || (inputs.len() == 1 && want.how_many() == 1) {
        return 1;
    }
    let mut minimum = 1;
    let mut size: u64 = 0;
    for kind in inputs.iter().flatten() {
        match kind {
            Kind::Regular(len) => size = size.saturating_add(*len),
            Kind::Other => minimum = 7,
        }
    }
    size.to_string().len().max(minimum)
}

/// What an input was found to be before counting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A regular file of this many bytes.
    Regular(u64),
    Other,
}

/// One counts line: the selected counts right-aligned, then the name.
fn line(want: Want, counts: &Counts, width: usize, name: Option<&str>) -> String {
    let values = [
        (want.lines, counts.lines),
        (want.words, counts.words),
        (want.chars, counts.chars),
        (want.bytes, counts.bytes),
        (want.max_line, counts.max_line),
    ];
    let mut text = String::new();
    for (_, value) in values.iter().filter(|(on, _)| *on) {
        if !text.is_empty() {
            text.push(' ');
        }
        text += &format!("{value:>width$}");
    }
    if let Some(name) = name {
        text.push(' ');
        text += name;
    }
    text.push('\n');
    text
}

/// The `wc` builtin.
pub struct Wc {
    args: Vec<CommandArg>,
}

impl ParseArgs for Wc {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - print newline, word, and byte counts for each file\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

const USAGE: &str = "Usage: wc [OPTION]... [FILE]...
  or:  wc [OPTION]... --files0-from=F
Print newline, word, and byte counts for each FILE, and a total line if
more than one FILE is specified.  A word is a nonempty sequence of non white
space delimited by white space characters or by start or end of input.

With no FILE, or when FILE is -, read standard input.

The options below may be used to select which counts are printed, always in
the following order: newline, word, character, byte, maximum line length.
  -c, --bytes            print the byte counts
  -m, --chars            print the character counts
  -l, --lines            print the newline counts
      --files0-from=F    read input from the files specified by
                           NUL-terminated names in file F;
                           If F is - then read names from standard input
  -L, --max-line-length  print the maximum display width
  -w, --words            print the word counts
      --total=WHEN       when to print a line with total counts;
                           WHEN can be: auto, always, only, never
      --debug            accepted; prints nothing
      --help             display this help and exit
      --version          output version information and exit
";

impl<SE: ShellExtensions> Builtin<SE> for Wc {
    type Error = brush_core::Error;

    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let args = crate::builtin_io::arg_texts(&self.args);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let status = match parse(&args) {
            Ok(Parsed::Run(o)) => run(&context, &o),
            Ok(Parsed::Help) => print(&context, USAGE),
            Ok(Parsed::Version) => print(&context, &format!("wc (lajush) {}\n", env!("CARGO_PKG_VERSION"))),
            Err(UsageText(message)) => {
                let _ = writeln!(context.stderr(), "wc: {message}\nTry 'wc --help' for more information.");
                1
            }
        };
        Ok(ExecutionResult::new(status))
    }
}

fn print<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, text: &str) -> u8 {
    let mut out = context.stdout();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => 0,
        Err(e) => write_failed(context, &e),
    }
}

/// The inputs: names, and whether a list read from a stream gave them.
struct Inputs {
    names: Vec<String>,
    /// Shown for no operand: standard input, unnamed.
    unnamed_stdin: bool,
    streamed: bool,
}

/// Reads `--files0-from`'s list. @param context: the running command. @param from: the file. @param status: set when it cannot be read. @returns the names and whether they came from a stream, or nothing after a report.
fn list<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, from: &str, status: &mut u8) -> Option<(Vec<String>, bool)> {
    let mut bytes = Vec::new();
    let streamed = if from == "-" {
        match regular_file(context.try_fd(OpenFiles::STDIN_FD)) {
            Some(mut file) => {
                if let Err(e) = file.read_to_end(&mut bytes) {
                    let _ = writeln!(context.stderr(), "wc: -: {}", os_error_text(&e));
                    *status = 1;
                    return None;
                }
                false
            }
            None => {
                if let Err(e) = Watched(context.stdin()).read_to_end(&mut bytes) {
                    let _ = writeln!(context.stderr(), "wc: -: {}", os_error_text(&e));
                    *status = 1;
                    return None;
                }
                true
            }
        }
    } else if let Some(file) = device(context, from) {
        if let Err(e) = Watched(file).read_to_end(&mut bytes) {
            let _ = writeln!(context.stderr(), "wc: {from}: {}", os_error_text(&e));
            *status = 1;
            return None;
        }
        true
    } else {
        let path = context.shell.absolute_path(from);
        match std::fs::read(&path) {
            Ok(b) => {
                bytes = b;
                !std::fs::metadata(&path).is_ok_and(|m| m.is_file())
            }
            Err(e) => {
                let _ = writeln!(context.stderr(), "wc: cannot open {} for reading: {}", quote(from), os_error_text(&e));
                *status = 1;
                return None;
            }
        }
    };
    if bytes.last() == Some(&0) {
        bytes.pop();
    }
    let names =
        if bytes.is_empty() { Vec::new() } else { bytes.split(|&b| b == 0).map(|n| String::from_utf8_lossy(n).into_owned()).collect() };
    Some((names, streamed))
}

/// What an input is, before counting; `None` if it cannot be examined.
fn kind<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, name: &str) -> Option<Kind> {
    if name == "-" {
        return Some(match regular_file(context.try_fd(OpenFiles::STDIN_FD)).and_then(|f| f.metadata().ok()) {
            Some(m) => Kind::Regular(m.len()),
            None => Kind::Other,
        });
    }
    if device(context, name).is_some() {
        return Some(Kind::Other);
    }
    let m = std::fs::metadata(context.shell.absolute_path(name)).ok()?;
    Some(if m.is_file() { Kind::Regular(m.len()) } else { Kind::Other })
}

/// Counts one named input; `None` if it could not be opened (reported).
fn count_input<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, name: &str, want: Want) -> Option<(Counts, Option<String>)> {
    if name == "-" {
        let (counts, error) = match regular_file(context.try_fd(OpenFiles::STDIN_FD)) {
            Some(mut file) => count_file(&mut file, want),
            None => count_stream(&mut context.stdin(), want),
        };
        return Some((counts, error.map(|e| os_error_text(&e))));
    }
    if let Some(mut file) = device(context, name) {
        let (counts, error) = count_stream(&mut file, want);
        return Some((counts, error.map(|e| os_error_text(&e))));
    }
    let path = context.shell.absolute_path(name);
    match std::fs::metadata(&path) {
        // Windows will not open a directory; GNU reads it and fails.
        Ok(m) if m.is_dir() => Some((Counts::default(), Some("Is a directory".into()))),
        Ok(m) => match File::open(&path) {
            Ok(mut file) => {
                let (counts, error) = if m.is_file() { count_file(&mut file, want) } else { count_stream(&mut file, want) };
                Some((counts, error.map(|e| os_error_text(&e))))
            }
            Err(e) => {
                let _ = writeln!(context.stderr(), "wc: {name}: {}", os_error_text(&e));
                None
            }
        },
        Err(e) => {
            let _ = writeln!(context.stderr(), "wc: {name}: {}", os_error_text(&e));
            None
        }
    }
}

/// Counts every input and prints the lines; returns the status.
fn run<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, o: &Options) -> u8 {
    let mut status = 0;
    let inputs = match &o.files0_from {
        Some(from) => match list(context, from, &mut status) {
            Some((names, streamed)) => Inputs { names, unnamed_stdin: false, streamed },
            None => return status,
        },
        None if o.files.is_empty() => Inputs { names: vec!["-".into()], unnamed_stdin: true, streamed: false },
        None => Inputs { names: o.files.clone(), unnamed_stdin: false, streamed: false },
    };
    let from_stdin = o.files0_from.as_deref() == Some("-");
    let width = if inputs.streamed {
        1
    } else {
        let kinds: Vec<Option<Kind>> = inputs.names.iter().map(|n| if n.is_empty() { None } else { kind(context, n) }).collect();
        column_width(o.want, o.total, &kinds)
    };
    let mut out = context.stdout();
    let mut total = Counts::default();
    for (index, name) in inputs.names.iter().enumerate() {
        if o.files0_from.is_some() && name.is_empty() {
            let from = o.files0_from.as_deref().unwrap_or_default();
            let _ = writeln!(context.stderr(), "wc: {from}:{}: invalid zero-length file name", index + 1);
            status = 1;
            continue;
        }
        if from_stdin && name == "-" {
            let _ = writeln!(context.stderr(), "wc: when reading file names from standard input, no file name of '-' allowed");
            status = 1;
            continue;
        }
        let Some((counts, error)) = count_input(context, name, o.want) else {
            status = 1;
            continue;
        };
        if let Some(error) = error {
            let _ = writeln!(context.stderr(), "wc: {name}: {error}");
            status = 1;
        }
        total.add(&counts);
        if o.total != Total::Only {
            let shown = (!inputs.unnamed_stdin).then_some(name.as_str());
            if let Err(e) = out.write_all(line(o.want, &counts, width, shown).as_bytes()) {
                return write_failed(context, &e);
            }
        }
    }
    let print_total = match o.total {
        Total::Auto => inputs.names.len() > 1,
        Total::Always | Total::Only => true,
        Total::Never => false,
    };
    if print_total {
        let name = (o.total != Total::Only).then_some("total");
        if let Err(e) = out.write_all(line(o.want, &total, width, name).as_bytes()) {
            return write_failed(context, &e);
        }
    }
    match out.flush() {
        Ok(()) => status,
        Err(e) => write_failed(context, &e),
    }
}

/// The status for a failed write: quiet when the reader went away (as the
/// in-process `cat` ends), otherwise reported.
fn write_failed<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, e: &io::Error) -> u8 {
    if e.kind() == io::ErrorKind::BrokenPipe {
        return BROKEN_PIPE_STATUS;
    }
    let _ = writeln!(context.stderr(), "wc: write error: {}", describe(e));
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT: Want = Want { lines: true, words: true, chars: false, bytes: true, max_line: false };
    const LINES: Want = Want { lines: true, words: false, chars: false, bytes: false, max_line: false };

    /// Counts `data` fed in reads of `step` bytes.
    fn counts_in_steps(data: &[u8], want: Want, step: usize) -> Counts {
        let mut c = Counter::new(want);
        for part in data.chunks(step) {
            c.feed(part);
        }
        c.finish()
    }

    fn all() -> Want {
        Want { lines: true, words: true, chars: true, bytes: true, max_line: true }
    }

    /// A word, a multibyte character and a bad sequence split across reads
    /// count the same as in one read.
    #[test]
    fn reads_of_any_size_agree() {
        let samples: [&[u8]; 7] = [
            b"one two  three\n\tfour\nfive six seven eight\n\n  nine\n",
            "h\u{e9}llo w\u{f6}rld\n\u{65e5}\u{672c}\u{8a9e} \u{30c6}\u{30ad}\u{30b9}\u{30c8}\ncaf\u{e9}\n".as_bytes(),
            b"\x00\xff\xfe a\n\x80b c\n",
            b"a\x80b\na\xe4b\na\xc0\x80b\na\xed\xa0\x80b\na\xf4\x90\x80\x80b\n",
            b"ab \xe4\xb8",
            "a\u{a0}b\u{3000}c\u{85}d\n".as_bytes(),
            "abc\rd\x0be\x0cf \u{e9}\n".as_bytes(),
        ];
        // A few hundred bytes of everything, to cross 16-byte blocks.
        let mixed: Vec<u8> = samples.concat().repeat(3);
        for data in samples.into_iter().chain([mixed.as_slice()]) {
            for want in [all(), DEFAULT, Want { words: true, ..Want::default() }] {
                let whole = counts_in_steps(data, want, data.len().max(1));
                for step in [1, 2, 3, 4, 5, 15, 16, 17, 31, 32, 33] {
                    assert_eq!(counts_in_steps(data, want, step), whole, "{want:?}: {data:?} in reads of {step}");
                }
            }
        }
    }

    /// The vectorized word scan against the scalar one: every byte value in
    /// every lane, and every length and start around the 16-byte blocks.
    #[test]
    fn word_scan_matches_the_scalar_one() {
        let base: Vec<u8> = b"ab cd\tef\n gh  ij\x0bkl\x0cmn\ropq rs ".iter().copied().cycle().take(96).collect();
        for value in 0..=255u8 {
            for at in 0..40 {
                let mut data = base[..40].to_vec();
                data[at] = value;
                for prev_space in [false, true] {
                    assert_eq!(word_starts(&data, prev_space), word_starts_scalar(&data, prev_space), "{value} at {at}");
                }
            }
        }
        for start in 0..5 {
            for len in 0..=80 {
                let data = &base[start..start + len];
                for prev_space in [false, true] {
                    assert_eq!(word_starts(data, prev_space), word_starts_scalar(data, prev_space), "{start}+{len}");
                }
            }
        }
    }

    /// Long runs fill each byte lane past 255, so the sums must be taken in
    /// time.
    #[test]
    fn word_scan_counts_long_runs() {
        let alternating = b"a\n".repeat(8192);
        assert_eq!(word_starts(&alternating, true), (8192, true));
        let spaced = b" a".repeat(8192);
        assert_eq!(word_starts(&spaced, false), (8192, true));
        assert_eq!(word_starts(&b"\n".repeat(8192), true), (0, true));
        assert_eq!(word_starts(&b"x".repeat(8192), true), (1, true));
        let mut late = b"x".repeat(8192);
        late[8000] = 0x80;
        assert_eq!(word_starts(&late, true), (1, false));
    }

    /// Values from GNU wc 9.12 (tests/oracle/wc.json).
    #[test]
    fn counts_match_gnu() {
        let c = counts_in_steps(b"one two  three\n\tfour\nfive six seven eight\n\n  nine\n", all(), 4096);
        assert_eq!(c, Counts { lines: 5, words: 9, chars: 50, bytes: 50, max_line: 20 });
        let c = counts_in_steps(b"\x00\xff\xfe a\n\x80b c\n", all(), 4096);
        assert_eq!(c, Counts { lines: 2, words: 4, chars: 8, bytes: 11, max_line: 3 });
        let c = counts_in_steps("\u{4e00}\tx\n".as_bytes(), all(), 4096);
        assert_eq!(c.max_line, 9);
        let c = counts_in_steps(b"abc\x0bd\n", all(), 4096);
        assert_eq!((c.max_line, c.words), (4, 2));
        assert_eq!(counts_in_steps(b"alpha beta\ngamma", LINES, 3).lines, 1);
    }

    /// The column-width rules, each from a GNU 9.12 golden row.
    #[test]
    fn column_widths_match_gnu() {
        let f50 = Some(Kind::Regular(50));
        let f16 = Some(Kind::Regular(16));
        // `wc words.txt`: one input, three counts.
        assert_eq!(column_width(DEFAULT, Total::Auto, &[f50]), 2);
        // `wc -l words.txt`: one input, one count.
        assert_eq!(column_width(LINES, Total::Auto, &[f50]), 1);
        // `wc -l words.txt nonl.txt`.
        assert_eq!(column_width(LINES, Total::Auto, &[f50, f16]), 2);
        // `wc words.txt words.txt`.
        assert_eq!(column_width(DEFAULT, Total::Auto, &[f50, f50]), 3);
        // `wc nope.txt words.txt`: a failed input is left out.
        assert_eq!(column_width(DEFAULT, Total::Auto, &[None, f50]), 2);
        // `cat words.txt | wc` and `wc sub`: a pipe or directory.
        assert_eq!(column_width(DEFAULT, Total::Auto, &[Some(Kind::Other)]), 7);
        // `wc -l sub words.txt`.
        assert_eq!(column_width(LINES, Total::Auto, &[Some(Kind::Other), f50]), 7);
        // `wc --total=only words.txt nonl.txt`.
        assert_eq!(column_width(DEFAULT, Total::Only, &[f50, f16]), 1);
    }

    #[test]
    fn options() {
        let run = |args: &[&str]| match parse(args) {
            Ok(Parsed::Run(o)) => o,
            other => panic!("{args:?}: {other:?}"),
        };
        assert_eq!(run(&[]).want, DEFAULT);
        assert_eq!(run(&["--line"]).want, LINES);
        assert_eq!(run(&["--total=al"]).total, Total::Always);
        let err = |args: &[&str]| match parse(args) {
            Err(UsageText(m)) => m,
            other => panic!("{args:?}: {other:?}"),
        };
        assert!(err(&["--total=a"]).starts_with("ambiguous argument 'a' for '--total'\nValid arguments are:\n  - 'auto'"));
        assert!(err(&["--total=bad"]).starts_with("invalid argument 'bad'"));
        assert_eq!(err(&["--files0-from=x", "y"]), "extra operand 'y'\nfile operands cannot be combined with --files0-from");
    }
}
