//! In-process `tail`: GNU coreutils 9.12's `tail` with nothing started and
//! no fallback.
//!
//! Options: `-c`/`--bytes` and `-n`/`--lines` (`N` or `-N` for the last N,
//! `+N` from the Nth on; size suffixes; counts too large to hold mean
//! everything), `-q`/`--quiet`/`--silent`, `-v`/`--verbose`,
//! `-z`/`--zero-terminated`, and the obsolete `-N[bcl][f]`/`+N[bcl][f]` as
//! the only option with at most one file.
//!
//! Following (`-f`, `--follow[=descriptor]`; `-F` is `--follow=name
//! --retry`) works as GNU's polling loop (`tail_forever`, what GNU uses
//! without inotify): every `-s` seconds (1 by default) each regular file is
//! checked and what was added is printed, under a header when another file
//! was printed last; a file that shrank is reported and read again from its
//! start. By name, a file unchanged for `--max-unchanged-stats` checks (5)
//! is opened again by name, to see whether it was replaced, removed or has
//! appeared. It ends once the processes `--pid` names have all ended, or
//! when no file is left to follow. A pipe or other file that is not regular is not
//! followed (POSIX asks this for a piped standard input). `--debug` is
//! accepted and does nothing.
//!
//! A regular file (also as standard input, from where it stands) is read
//! backwards from its end, so the cost follows the output, not the file. A
//! pipe keeps only the reads that could still hold the last part; `+N`
//! streams. Several files get `==> name <==` headers, the name quoted when
//! needed. A closed reader ends `tail` quietly, as the in-process `cat`.

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::OpenFiles;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use crate::builtin_io::{
    BROKEN_PIPE_STATUS, CHUNK, Failure, describe, device, gnu_quote, maybe_quote, os_error_text, quote, read_some, regular_file,
};
use crate::count;
use crate::getopt::{Item, Spec, argmatch, scan};

/// `tail`'s options.
const SPEC: Spec = Spec {
    flags: "fFqvz",
    valued: "cns",
    optional: &["follow"],
    long: &[
        ("bytes", true),
        ("debug", false),
        ("follow", false),
        ("lines", true),
        ("max-unchanged-stats", true),
        ("pid", true),
        ("quiet", false),
        ("retry", false),
        ("silent", false),
        ("sleep-interval", true),
        ("verbose", false),
        ("zero-terminated", false),
        ("help", false),
        ("version", false),
    ],
};

/// Which part of each input to print, in lines or bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    /// The last N.
    Last(u64),
    /// From the Nth on (1 is the first; 0 means 1 as well).
    From(u64),
}

/// A parsed `tail` command line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Options {
    pub part: Part,
    /// Lines (true) or bytes.
    pub lines: bool,
    /// `-v` (true) or `-q` (false), the last given; otherwise headers show
    /// for several files.
    pub headers: Option<bool>,
    /// Lines end with NUL instead of a line feed.
    pub zero: bool,
    /// Following, and how.
    pub follow: Option<Follow>,
    /// `--retry`: keep trying a file that cannot be opened.
    pub retry: bool,
    /// `-s`: the time between checks.
    pub sleep: Duration,
    /// `--pid` (repeatable): following ends once all these processes have.
    pub pids: Vec<u32>,
    /// `--max-unchanged-stats`: by name, checks of an unchanged file before
    /// its name is opened again.
    pub max_unchanged: u64,
    /// Warnings about options that matter only when following.
    pub warnings: Vec<String>,
    /// The operands; `-` is standard input. Never empty.
    pub files: Vec<String>,
}

/// What follow mode keeps reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Follow {
    /// The file opened at the start, whatever its name becomes.
    Descriptor,
    /// Whatever file has the name.
    Name,
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Parsed {
    Run(Options),
    Help,
    Version,
}

/// A command line `tail` cannot run; the text follows `tail: `.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ParseError {
    /// Followed by a pointer to `--help`.
    Usage(String),
    /// Reported alone.
    Plain(String),
}

/// Reads `tail`'s arguments.
pub(crate) fn parse(args: &[&str]) -> Result<Parsed, ParseError> {
    let mut o = Options {
        part: Part::Last(10),
        lines: true,
        headers: None,
        zero: false,
        follow: None,
        retry: false,
        sleep: Duration::from_secs(1),
        pids: Vec::new(),
        max_unchanged: 5,
        warnings: Vec::new(),
        files: Vec::new(),
    };
    if let Some(obsolete) = obsolete(args) {
        let (part, lines, follow) = obsolete;
        (o.part, o.lines) = (part, lines);
        if follow {
            o.follow = Some(Follow::Descriptor);
        }
        o.files = args[1..].iter().map(|s| (*s).to_string()).collect();
    } else {
        let mut count: Option<(bool, String)> = None;
        for item in scan(args, &SPEC) {
            let item = item.map_err(|message| match invalid_context(&message) {
                Some(c) => ParseError::Plain(format!("option used in invalid context -- {c}")),
                None => ParseError::Usage(message),
            })?;
            match item {
                Item::Operand(file) => o.files.push(file),
                Item::Short('n', Some(v)) | Item::Long("lines", Some(v)) => count = Some((true, v)),
                Item::Short('c', Some(v)) | Item::Long("bytes", Some(v)) => count = Some((false, v)),
                Item::Short('q', _) | Item::Long("quiet" | "silent", _) => o.headers = Some(false),
                Item::Short('v', _) | Item::Long("verbose", _) => o.headers = Some(true),
                Item::Short('z', _) | Item::Long("zero-terminated", _) => o.zero = true,
                Item::Short('f', _) => o.follow = Some(Follow::Descriptor),
                Item::Short('F', _) => (o.follow, o.retry) = (Some(Follow::Name), true),
                Item::Long("follow", how) => o.follow = Some(how.as_deref().map_or(Ok(Follow::Descriptor), follow_how)?),
                Item::Short('s', Some(v)) | Item::Long("sleep-interval", Some(v)) => {
                    let Some(seconds) = v.trim().parse::<f64>().ok().filter(|s| *s >= 0.0) else {
                        return Err(ParseError::Plain(format!("invalid number of seconds: {}", gnu_quote(v.as_bytes()))));
                    };
                    o.sleep = Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX);
                }
                Item::Long("pid", Some(v)) => {
                    let Ok(pid) = v.trim().parse::<u64>() else {
                        return Err(ParseError::Plain(format!("invalid PID: {}", gnu_quote(v.as_bytes()))));
                    };
                    // 0 names no process; one too large for a Windows id
                    // names none that runs.
                    if pid != 0 {
                        o.pids.push(u32::try_from(pid).unwrap_or(u32::MAX));
                    }
                }
                Item::Long("retry", _) => o.retry = true,
                Item::Long("max-unchanged-stats", Some(v)) => {
                    let Ok(n) = v.trim_start().parse::<u64>() else {
                        return Err(ParseError::Plain(format!(
                            "invalid maximum number of unchanged stats between opens: {}",
                            gnu_quote(v.as_bytes())
                        )));
                    };
                    o.max_unchanged = n;
                }
                Item::Long("debug", _) => {}
                Item::Long("help", _) => return Ok(Parsed::Help),
                Item::Long("version", _) => return Ok(Parsed::Version),
                other => unreachable!("{other:?} is in SPEC but not handled"),
            }
        }
        match (o.retry, o.follow) {
            (true, None) => o.warnings.push("--retry ignored; --retry is useful only when following".into()),
            (true, Some(Follow::Descriptor)) => o.warnings.push("--retry only effective for the initial open".into()),
            _ => {}
        }
        if !o.pids.is_empty() && o.follow.is_none() {
            o.warnings.push("PID ignored; --pid=PID is useful only when following".into());
        }
        if let Some((lines, text)) = count {
            o.lines = lines;
            o.part = signed_count(&text).ok_or_else(|| {
                ParseError::Plain(format!("invalid number of {}: {}", if lines { "lines" } else { "bytes" }, gnu_quote(text.as_bytes())))
            })?;
        }
    }
    if o.files.is_empty() {
        o.files.push("-".into());
    }
    if o.follow == Some(Follow::Name) && o.files.iter().any(|f| f == "-") {
        return Err(ParseError::Plain("cannot follow '-' by name".into()));
    }
    Ok(Parsed::Run(o))
}

/// `--follow=HOW`.
fn follow_how(how: &str) -> Result<Follow, ParseError> {
    argmatch("--follow", how, &[("name", Follow::Name), ("descriptor", Follow::Descriptor)]).map_err(ParseError::Usage)
}

/// The digit in the scanner's "invalid option -- 'D'": GNU `tail` reads a
/// digit option outside the obsolete form as used in an invalid context.
fn invalid_context(message: &str) -> Option<char> {
    let rest = message.strip_prefix("invalid option -- '")?;
    let c = rest.chars().next()?;
    (c.is_ascii_digit() && rest[c.len_utf8()..] == *"'").then_some(c)
}

/// `N`, `-N` (the last N) or `+N` (from the Nth on); leading blanks are
/// allowed, trailing ones are not, as in GNU.
fn signed_count(text: &str) -> Option<Part> {
    let text = text.trim_start();
    match text.as_bytes().first() {
        Some(b'+') => Some(Part::From(count::size(&text[1..])?)),
        Some(b'-') => Some(Part::Last(count::size(&text[1..])?)),
        _ => Some(Part::Last(count::size(text)?)),
    }
}

/// The obsolete form, GNU's rule: `-N[bcl][f]` or `+N[bcl][f]` as the only
/// option, followed by at most one operand that is not an option. Returns
/// the part, whether it counts lines, and whether it asks to follow.
fn obsolete(args: &[&str]) -> Option<(Part, bool, bool)> {
    let ok_operand = |a: &str| !(a.starts_with('-') && a.len() > 1);
    if !(args.len() == 1 || (args.len() == 2 && ok_operand(args[1]))) {
        return None;
    }
    let first = args[0];
    let (from_start, rest) = match first.as_bytes().first() {
        Some(b'+') => (true, &first[1..]),
        // `-c` alone is the option, not the obsolete form; nor is `-`.
        Some(b'-') if !rest_is_option(&first[1..]) => (false, &first[1..]),
        _ => return None,
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let mut tail = &rest[digits..];
    let number = if digits == 0 { 10 } else { rest[..digits].parse::<u64>().unwrap_or(u64::MAX) };
    let (mut value, mut lines) = (number, true);
    match tail.as_bytes().first() {
        Some(b'b') => (value, lines, tail) = (number.saturating_mul(512), false, &tail[1..]),
        Some(b'c') => (lines, tail) = (false, &tail[1..]),
        Some(b'l') => tail = &tail[1..],
        _ => {}
    }
    let follow = tail.starts_with('f');
    if follow {
        tail = &tail[1..];
    }
    if !tail.is_empty() {
        return None;
    }
    Some((if from_start { Part::From(value) } else { Part::Last(value) }, lines, follow))
}

/// Whether the text after a `-` is no obsolete count: empty, or `c` alone.
fn rest_is_option(rest: &str) -> bool {
    rest.is_empty() || rest == "c"
}

/// Where the last `n` lines of `data` start (lines end with `sep`; a final
/// line without one counts); `None` if `data` holds fewer.
fn last_lines_start(data: &[u8], n: u64, sep: u8) -> Option<usize> {
    let body = match data.last() {
        Some(&b) if b == sep => &data[..data.len() - 1],
        _ => data,
    };
    let mut need = n;
    for at in memchr::memrchr_iter(sep, body) {
        need -= 1;
        if need == 0 {
            return Some(at + 1);
        }
    }
    None
}

/// Copies `from` to `to` in large reads, at most `limit` bytes.
fn copy(from: &mut impl Read, to: &mut impl Write, mut limit: u64) -> Result<(), Failure> {
    let mut buf = vec![0u8; CHUNK];
    while limit > 0 {
        let want = buf.len().min(usize::try_from(limit).unwrap_or(usize::MAX));
        let got = read_some(from, &mut buf[..want])?;
        if got == 0 {
            return Ok(());
        }
        to.write_all(&buf[..got]).map_err(Failure::Write)?;
        limit -= got as u64;
    }
    Ok(())
}

/// Prints the selected part of a regular file, from `start` (where it
/// stands) to its present end: the last part found by reading backwards.
fn file_part(file: &mut File, start: u64, o: &Options, sep: u8, to: &mut impl Write) -> Result<(), Failure> {
    let end = file.seek(SeekFrom::End(0)).map_err(Failure::Read)?;
    if end <= start {
        return Ok(());
    }
    let from = match (o.part, o.lines) {
        (Part::Last(0), _) => return Ok(()),
        (Part::Last(n), false) => end.saturating_sub(n).max(start),
        (Part::Last(n), true) => last_lines_in_file(file, start, end, n, sep)?,
        (Part::From(n), false) => start.saturating_add(n.saturating_sub(1)).min(end),
        (Part::From(n), true) => {
            file.seek(SeekFrom::Start(start)).map_err(Failure::Read)?;
            // Only what the file held when tail began (GNU 9.12).
            return skip_lines_then_copy(&mut file.take(end - start), to, n, sep);
        }
    };
    file.seek(SeekFrom::Start(from)).map_err(Failure::Read)?;
    copy(file, to, end - from)
}

/// Where the last `n` lines of `file[start..end]` start, reading backwards
/// one chunk at a time.
fn last_lines_in_file(file: &mut File, start: u64, end: u64, n: u64, sep: u8) -> Result<u64, Failure> {
    let mut buf = vec![0u8; CHUNK];
    let mut need = n;
    let mut pos = end;
    let mut first = true;
    while pos > start {
        let len = usize::try_from((pos - start).min(CHUNK as u64)).unwrap_or(CHUNK);
        let at = pos - len as u64;
        file.seek(SeekFrom::Start(at)).map_err(Failure::Read)?;
        file.read_exact(&mut buf[..len]).map_err(Failure::Read)?;
        let mut body = &buf[..len];
        if first {
            first = false;
            // A separator ending the file ends the last line; it starts none.
            if body.last() == Some(&sep) {
                body = &body[..len - 1];
            }
        }
        for i in memchr::memrchr_iter(sep, body) {
            need -= 1;
            if need == 0 {
                return Ok(at + i as u64 + 1);
            }
        }
        pos = at;
    }
    Ok(start)
}

/// `+N` lines: skips the first `n - 1` lines, then copies the rest as it
/// comes.
fn skip_lines_then_copy(from: &mut impl Read, to: &mut impl Write, n: u64, sep: u8) -> Result<(), Failure> {
    let mut skip = n.saturating_sub(1);
    let mut buf = vec![0u8; CHUNK];
    loop {
        let got = read_some(from, &mut buf)?;
        if got == 0 {
            return Ok(());
        }
        let mut begin = 0;
        if skip > 0 {
            begin = got;
            for at in memchr::memchr_iter(sep, &buf[..got]) {
                skip -= 1;
                if skip == 0 {
                    begin = at + 1;
                    break;
                }
            }
        }
        if begin < got {
            to.write_all(&buf[begin..got]).map_err(Failure::Write)?;
        }
    }
}

/// Prints the selected part of a stream (a pipe or terminal).
fn stream_part(from: &mut impl Read, o: &Options, sep: u8, to: &mut impl Write) -> Result<(), Failure> {
    match (o.part, o.lines) {
        (Part::Last(0), _) => Ok(()),
        (Part::From(n), true) => skip_lines_then_copy(from, to, n, sep),
        (Part::From(n), false) => {
            let mut skip = n.saturating_sub(1);
            let mut buf = vec![0u8; CHUNK];
            loop {
                let got = read_some(from, &mut buf)?;
                if got == 0 {
                    return Ok(());
                }
                let dropped = usize::try_from(skip).unwrap_or(usize::MAX).min(got);
                skip -= dropped as u64;
                if dropped < got {
                    to.write_all(&buf[dropped..got]).map_err(Failure::Write)?;
                }
            }
        }
        (Part::Last(n), lines) => {
            // Reads kept, each with its separator count; the front one goes
            // once the rest certainly holds the last part.
            let mut kept: VecDeque<(Vec<u8>, u64)> = VecDeque::new();
            let (mut seps, mut bytes) = (0u64, 0u64);
            let mut buf = vec![0u8; CHUNK];
            loop {
                let got = read_some(from, &mut buf)?;
                if got == 0 {
                    break;
                }
                let count = if lines { memchr::memchr_iter(sep, &buf[..got]).count() as u64 } else { 0 };
                kept.push_back((buf[..got].to_vec(), count));
                (seps, bytes) = (seps + count, bytes + got as u64);
                while let Some((front, front_seps)) = kept.front() {
                    let enough = if lines { seps - front_seps > n } else { bytes - front.len() as u64 >= n };
                    if !enough {
                        break;
                    }
                    (seps, bytes) = (seps - front_seps, bytes - front.len() as u64);
                    kept.pop_front();
                }
            }
            let data: Vec<u8> = kept.into_iter().flat_map(|(chunk, _)| chunk).collect();
            let from = if lines {
                last_lines_start(&data, n, sep).unwrap_or(0)
            } else {
                data.len().saturating_sub(usize::try_from(n).unwrap_or(usize::MAX))
            };
            to.write_all(&data[from..]).map_err(Failure::Write)
        }
    }
}

/// The `tail` builtin.
pub struct Tail {
    args: Vec<CommandArg>,
}

impl ParseArgs for Tail {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - output the last part of files\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

const USAGE: &str = "Usage: tail [OPTION]... [FILE]...
Print the last 10 lines of each FILE to standard output.
With more than one FILE, precede each with a header giving the file name.
With no FILE, or when FILE is -, read standard input.

  -c, --bytes=[+]NUM       output the last NUM bytes; or use -c +NUM to
                             output starting with byte NUM of each file
  -f, --follow[={name|descriptor}]
                           output appended data as the file grows;
                             an absent option argument means 'descriptor'
  -F                       same as --follow=name --retry
  -n, --lines=[+]NUM       output the last NUM lines, instead of the last 10;
                             or use -n +NUM to skip NUM-1 lines at the start
      --max-unchanged-stats=N
                           with --follow=name, reopen a FILE which has not
                             changed size after N (default 5) iterations
                             to see if it has been unlinked or renamed
                             (this is the usual case of rotated log files)
      --pid=PID            with -f, terminate after process ID, PID dies;
                             can be repeated to watch multiple processes
  -q, --quiet, --silent    never output headers giving file names
      --retry              keep trying to open a file if it is inaccessible
  -s, --sleep-interval=N   with -f, sleep for approximately N seconds
                             (default 1.0) between iterations
  -v, --verbose            always output headers giving file names
  -z, --zero-terminated    line delimiter is NUL, not newline
      --help               display this help and exit
      --version            output version information and exit

NUM may have a multiplier suffix: b 512, kB 1000, K 1024, MB 1000*1000,
M 1024*1024, GB, G, T, P, E, Z, Y, R, Q; binary prefixes like KiB=K also work.
";

impl<SE: ShellExtensions> Builtin<SE> for Tail {
    type Error = brush_core::Error;

    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let args = crate::builtin_io::arg_texts(&self.args);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let status = match parse(&args) {
            Ok(Parsed::Run(o)) => {
                let mut followed = Vec::new();
                let mut first = true;
                match run(&context, &o, &mut followed, &mut first) {
                    Ok(status) if o.follow.is_some() => follow(&context, &o, followed, first, status).await,
                    Ok(status) | Err(status) => status,
                }
            }
            Ok(Parsed::Help) => print(&context, USAGE),
            Ok(Parsed::Version) => print(&context, &format!("tail (lajush) {}\n", env!("CARGO_PKG_VERSION"))),
            Err(ParseError::Usage(message)) => {
                let _ = writeln!(context.stderr(), "tail: {message}\nTry 'tail --help' for more information.");
                1
            }
            Err(ParseError::Plain(message)) => {
                let _ = writeln!(context.stderr(), "tail: {message}");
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

/// Prints every operand; returns the status, or as an error the status of
/// a failed write that ends `tail`. When following, each operand to follow
/// is added to `followed`; `first` says whether no header was printed yet.
fn run<SE: ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    o: &Options,
    followed: &mut Vec<Followed>,
    first: &mut bool,
) -> Result<u8, u8> {
    for warning in &o.warnings {
        let _ = writeln!(context.stderr(), "tail: warning: {warning}");
    }
    let headers = o.headers.unwrap_or(o.files.len() > 1);
    let sep = if o.zero { 0 } else { b'\n' };
    let mut out = context.stdout();
    let mut status = 0;
    let complain = |message: &str| {
        let _ = writeln!(context.stderr(), "tail: {message}");
    };
    for (index, name) in o.files.iter().enumerate() {
        let shown = if name == "-" { "standard input" } else { name.as_str() };
        let mut header = |out: &mut dyn Write| -> io::Result<()> {
            if headers {
                if !*first {
                    out.write_all(b"\n")?;
                }
                writeln!(out, "==> {} <==", maybe_quote(shown))?;
                *first = false;
            }
            Ok(())
        };
        // What to follow: an open regular file, or a name to try again.
        let mut follow = Followed::new(index, shown, context.shell.absolute_path(name));
        let result = if name == "-" {
            header(&mut out).map_err(|e| write_failed(context, &e))?;
            match regular_file(context.try_fd(OpenFiles::STDIN_FD)) {
                Some(mut file) => match file.stream_position() {
                    Ok(start) => {
                        let printed = file_part(&mut file, start, o, sep, &mut out);
                        if o.follow.is_some() {
                            follow.opened(file, None);
                        }
                        printed
                    }
                    Err(_) => stream_part(&mut file, o, sep, &mut out),
                },
                None => stream_part(&mut context.stdin(), o, sep, &mut out),
            }
        } else if let Some(mut file) = device(context, name) {
            header(&mut out).map_err(|e| write_failed(context, &e))?;
            stream_part(&mut file, o, sep, &mut out)
        } else {
            match std::fs::metadata(&follow.path) {
                Ok(m) if m.is_dir() => {
                    header(&mut out).map_err(|e| write_failed(context, &e))?;
                    complain(&format!("error reading {}: Is a directory", quote(name)));
                    status = 1;
                    if o.follow.is_some() {
                        // GNU tail_file: the message, then only --retry
                        // keeps the name.
                        let giving_up = follow.give_up_type(o);
                        complain(&format!("{}: cannot follow end of this type of file{giving_up}", maybe_quote(shown)));
                        follow.ignore = !o.retry;
                        followed.push(follow);
                    }
                    continue;
                }
                Ok(m) => match File::open(&follow.path) {
                    Ok(mut file) => {
                        header(&mut out).map_err(|e| write_failed(context, &e))?;
                        if m.is_file() {
                            let printed = file_part(&mut file, 0, o, sep, &mut out);
                            if o.follow.is_some() {
                                follow.opened(file, identity(o, &follow.path));
                            }
                            printed
                        } else {
                            stream_part(&mut file, o, sep, &mut out)
                        }
                    }
                    Err(e) => {
                        complain(&format!("cannot open {} for reading: {}", quote(name), os_error_text(&e)));
                        status = 1;
                        follow.missing(o, &e);
                        followed.push(follow);
                        continue;
                    }
                },
                Err(e) => {
                    complain(&format!("cannot open {} for reading: {}", quote(name), os_error_text(&e)));
                    status = 1;
                    follow.missing(o, &e);
                    followed.push(follow);
                    continue;
                }
            }
        };
        match result {
            Ok(()) => {
                // A pipe is not followed; a regular file from where it was read to.
                if o.follow.is_some() && follow.file.is_some() {
                    follow.read_to_here();
                    followed.push(follow);
                }
            }
            Err(Failure::Write(e)) => return Err(write_failed(context, &e)),
            Err(Failure::Read(e)) => {
                complain(&format!("error reading {}: {}", quote(shown), os_error_text(&e)));
                status = 1;
                if o.follow.is_some() && name != "-" {
                    follow.file = None;
                    follow.ignore = !o.retry;
                    followed.push(follow);
                }
            }
        }
    }
    match out.flush() {
        Ok(()) => Ok(status),
        Err(e) => Err(write_failed(context, &e)),
    }
}

/// A file being followed: GNU's `File_spec`.
struct Followed {
    /// Its place among the operands, its name as shown, and its path.
    index: usize,
    shown: String,
    path: PathBuf,
    /// Open, or `None` while its name gives no file that can be read.
    file: Option<File>,
    /// What has been read of it; when it was last seen changed.
    size: u64,
    mtime: Option<SystemTime>,
    /// The volume and file id it had when opened (by name).
    identity: Option<(u64, u64)>,
    /// Never to be looked at again.
    ignore: bool,
    /// Whether opening it again by name is worth trying (GNU `tailable`).
    tailable: bool,
    /// Why it last could not be followed: an OS error, or `UNTAILABLE`.
    error: Option<i32>,
    /// Checks in a row that found it unchanged.
    unchanged: u64,
}

/// [`Followed::error`] for a file of a type that cannot be followed.
const UNTAILABLE: i32 = -1;

impl Followed {
    fn new(index: usize, shown: &str, path: PathBuf) -> Self {
        Followed {
            index,
            shown: shown.to_owned(),
            path,
            file: None,
            size: 0,
            mtime: None,
            identity: None,
            ignore: false,
            tailable: true,
            error: None,
            unchanged: 0,
        }
    }

    /// Now following `file` (read from its start on), with that `identity`.
    fn opened(&mut self, file: File, identity: Option<(u64, u64)>) {
        self.mtime = file.metadata().and_then(|m| m.modified()).ok();
        self.file = Some(file);
        self.identity = identity;
        self.size = 0;
        self.error = None;
        self.unchanged = 0;
    }

    /// The file has been printed up to where it now stands.
    fn read_to_here(&mut self) {
        if let Some(file) = &mut self.file {
            self.size = file.stream_position().unwrap_or(0);
        }
    }

    /// It could not be opened at the start (GNU `tail_file`).
    fn missing(&mut self, o: &Options, e: &io::Error) {
        self.tailable = !o.retry;
        self.ignore = !o.retry;
        self.error = Some(e.raw_os_error().unwrap_or(UNTAILABLE));
    }

    /// Its name gives a file of a type that cannot be followed (a
    /// directory); returns what the message about it ends with.
    fn give_up_type(&mut self, o: &Options) -> &'static str {
        self.file = None;
        self.error = Some(UNTAILABLE);
        self.tailable = false;
        self.ignore = !(o.retry && o.follow == Some(Follow::Name));
        if self.ignore { "; giving up on this name" } else { "" }
    }

    /// Opens the name again and sees what it gives now (GNU `recheck`).
    fn recheck(&mut self, o: &Options, complain: &dyn Fn(&str)) {
        let (was_tailable, before) = (self.tailable, self.error);
        let opened = File::open(&self.path).and_then(|f| Ok((f.metadata()?, f)));
        self.tailable = !(o.retry && opened.is_err());
        let (meta, file) = match opened {
            Ok(found) => found,
            Err(e) => {
                let code = e.raw_os_error().unwrap_or(UNTAILABLE);
                self.error = Some(code);
                if !self.tailable {
                    if was_tailable {
                        complain(&format!("{} has become inaccessible: {}", quote(&self.shown), os_error_text(&e)));
                    }
                } else if before != Some(code) {
                    complain(&format!("{}: {}", maybe_quote(&self.shown), os_error_text(&e)));
                }
                self.file = None;
                return;
            }
        };
        if !meta.is_file() {
            let giving_up = self.give_up_type(o);
            if was_tailable || before != Some(UNTAILABLE) {
                complain(&format!("{} has been replaced with an untailable file{giving_up}", quote(&self.shown)));
            }
            return;
        }
        let identity = identity(o, &self.path);
        let new_file = if before.is_some_and(|e| !is_not_found(e)) {
            complain(&format!("{} has become accessible", quote(&self.shown)));
            true
        } else if self.file.is_none() {
            complain(&format!("{} has appeared;  following new file", quote(&self.shown)));
            true
        } else if identity != self.identity {
            complain(&format!("{} has been replaced;  following new file", quote(&self.shown)));
            true
        } else {
            false
        };
        if new_file {
            // Read from its start once it shows a change: at once if it is
            // not empty.
            self.opened(file, identity);
        }
    }
}

/// The volume and file id of the file at `path`, when following by name
/// needs them to see it replaced.
fn identity(o: &Options, path: &std::path::Path) -> Option<(u64, u64)> {
    if o.follow != Some(Follow::Name) {
        return None;
    }
    crate::ls::win::stat(path, true, false).ok().map(|s| (s.dev, s.ino))
}

/// Whether an OS error says the file is not there (GNU's ENOENT).
fn is_not_found(code: i32) -> bool {
    io::Error::from_raw_os_error(code).kind() == io::ErrorKind::NotFound
}

/// Whether a process with this id still runs (GNU: `kill (pid, 0)` does
/// not fail with ESRCH).
fn process_alive(pid: u32) -> bool {
    crate::job::process_alive(pid)
}

/// Whether standard output is a pipe whose reader has gone (GNU's
/// `check_output_alive`), asked without writing to it.
fn reader_gone<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>) -> bool {
    use brush_core::openfiles::OpenFile;
    #[cfg(unix)]
    use std::os::fd::AsRawFd;
    #[cfg(windows)]
    use std::os::windows::io::AsRawHandle;
    #[cfg(unix)]
    macro_rules! raw {
        ($f:expr) => {
            $f.as_raw_fd()
        };
    }
    #[cfg(windows)]
    macro_rules! raw {
        ($f:expr) => {
            $f.as_raw_handle()
        };
    }
    match context.try_fd(OpenFiles::STDOUT_FD) {
        Some(OpenFile::PipeWriter(pipe)) => crate::job::pipe_reader_gone(raw!(pipe)),
        Some(OpenFile::Stdout(stdout)) => crate::job::pipe_reader_gone(raw!(stdout)),
        _ => false,
    }
}

/// Follows files (GNU `tail_forever`, as when polling) until the processes `--pid` names have ended or none is left. @param context: the running command. @param o: its options. @param files: the files.
/// @param first: whether no header was printed yet. @param status: the status so far. @returns that, or a failed write's.
async fn follow<SE: ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    o: &Options,
    mut files: Vec<Followed>,
    mut first: bool,
    status: u8,
) -> u8 {
    if files.is_empty() {
        return status;
    }
    let complain = |message: &str| {
        let _ = writeln!(context.stderr(), "tail: {message}");
    };
    let headers = o.headers.unwrap_or(o.files.len() > 1);
    let mut out = context.stdout();
    // The operand printed last: no header is needed while it grows.
    let mut last = o.files.len() - 1;
    let mut writer_ended = false;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let mut any_input = false;
        for f in &mut files {
            if f.ignore {
                continue;
            }
            let Some(file) = &mut f.file else {
                f.recheck(o, &complain);
                continue;
            };
            let meta = match file.metadata() {
                Ok(m) => m,
                Err(e) => {
                    complain(&format!("{}: {}", maybe_quote(&f.shown), os_error_text(&e)));
                    f.file = None;
                    f.error = Some(e.raw_os_error().unwrap_or(UNTAILABLE));
                    continue;
                }
            };
            let mtime = meta.modified().ok();
            if meta.len() == f.size && mtime == f.mtime {
                let checks = f.unchanged;
                f.unchanged += 1;
                if o.follow == Some(Follow::Name) && checks >= o.max_unchanged {
                    f.recheck(o, &complain);
                    f.unchanged = 0;
                }
                continue;
            }
            (f.mtime, f.unchanged) = (mtime, 0);
            if meta.len() < f.size {
                complain(&format!("{}: file truncated", maybe_quote(&f.shown)));
                if let Err(e) = file.seek(SeekFrom::Start(0)) {
                    complain(&format!("{}: cannot seek to offset 0: {}", maybe_quote(&f.shown), os_error_text(&e)));
                }
                f.size = 0;
            }
            if f.index != last {
                if headers {
                    let shown = format!("{}==> {} <==\n", if first { "" } else { "\n" }, maybe_quote(&f.shown));
                    if let Err(e) = out.write_all(shown.as_bytes()) {
                        return write_failed(context, &e);
                    }
                    first = false;
                }
                last = f.index;
            }
            // What was added, up to the end as it is now.
            loop {
                crate::stop::check();
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(got) => {
                        if let Err(e) = out.write_all(&buf[..got]) {
                            return write_failed(context, &e);
                        }
                        f.size += got as u64;
                        any_input = true;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        complain(&format!("error reading {}: {}", quote(&f.shown), os_error_text(&e)));
                        break;
                    }
                }
            }
        }
        // GNU `any_live_files`: by name with --retry, a name may come back.
        let live = (o.retry && o.follow == Some(Follow::Name)) || files.iter().any(|f| f.file.is_some() || (!f.ignore && o.retry));
        if !live {
            complain("no files remaining");
            break;
        }
        if !any_input {
            if let Err(e) = out.flush() {
                return write_failed(context, &e);
            }
            if writer_ended {
                break;
            }
            // GNU checks that its reader is still there each time it would
            // sleep, so an idle `tail -f | head -1` ends; quietly, as a failed
            // write ends it.
            if reader_gone(context) {
                return BROKEN_PIPE_STATUS;
            }
            writer_ended = !o.pids.is_empty() && !o.pids.iter().any(|&pid| process_alive(pid));
            if !writer_ended {
                tokio::time::sleep(o.sleep).await;
            }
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
    let _ = writeln!(context.stderr(), "tail: error writing 'standard output': {}", describe(e));
    1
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
    fn counts_and_forms() {
        assert_eq!(options(&[]).part, Part::Last(10));
        assert_eq!(options(&["-5", "f"]).part, Part::Last(5));
        assert_eq!(options(&["+5", "f"]).part, Part::From(5));
        let o = options(&["-5c", "f"]);
        assert_eq!((o.part, o.lines), (Part::Last(5), false));
        let o = options(&["-2b"]);
        assert_eq!((o.part, o.lines), (Part::Last(1024), false));
        assert_eq!(options(&["-l"]).part, Part::Last(10));
        assert_eq!(options(&["-n", "+0"]).part, Part::From(0));
        assert_eq!(options(&["-n", "-3"]).part, Part::Last(3));
        assert_eq!(options(&["-n", " 3"]).part, Part::Last(3));
        assert_eq!(options(&["-n", "1K"]).part, Part::Last(1024));
        assert_eq!(options(&["-n", "99999999999999999999999"]).part, Part::Last(u64::MAX));
        assert!(!options(&["-c", "+2", "f"]).lines);
        assert_eq!(options(&["-vq", "f", "g"]).headers, Some(false));
        // `+5` with a second operand starting with `-` is a file, not a count.
        assert_eq!(options(&["+5", "-"]).files, ["-"]);
        assert_eq!(options(&["-n", "1", "--", "-x"]).files, ["-x"]);
    }

    #[test]
    fn errors() {
        let plain = |args: &[&str]| match parse(args) {
            Err(ParseError::Plain(m)) => m,
            other => panic!("{args:?}: {other:?}"),
        };
        assert_eq!(plain(&["-2", "f", "g"]), "option used in invalid context -- 2");
        assert_eq!(plain(&["-n", "5 "]), "invalid number of lines: '5 '");
        assert_eq!(plain(&["-c", "x"]), "invalid number of bytes: 'x'");
        assert_eq!(plain(&["-s", "-1", "f"]), "invalid number of seconds: '-1'");
        assert_eq!(plain(&["--pid=x", "f"]), "invalid PID: 'x'");
        assert_eq!(plain(&["-F"]), "cannot follow '-' by name");
        assert_eq!(plain(&["--follow=name", "f", "-"]), "cannot follow '-' by name");
        assert_eq!(parse(&["--foo"]), Err(ParseError::Usage("unrecognized option '--foo'".into())));
        let valid = "\nValid arguments are:\n  - 'name'\n  - 'descriptor'";
        assert_eq!(parse(&["--follow=x", "f"]), Err(ParseError::Usage(format!("invalid argument 'x' for '--follow'{valid}"))));
        assert_eq!(parse(&["--follow=", "f"]), Err(ParseError::Usage(format!("ambiguous argument '' for '--follow'{valid}"))));
    }

    #[test]
    fn follow_options() {
        let o = options(&["f"]);
        assert_eq!((o.follow, o.retry, o.sleep, o.pids.len(), o.max_unchanged), (None, false, Duration::from_secs(1), 0, 5));
        assert_eq!(options(&["-f", "f"]).follow, Some(Follow::Descriptor));
        assert_eq!(options(&["-5f", "f"]).follow, Some(Follow::Descriptor));
        assert_eq!(options(&["--follow", "f"]).follow, Some(Follow::Descriptor));
        assert_eq!(options(&["--fol=n", "f"]).follow, Some(Follow::Name));
        assert_eq!(options(&["--follow=desc", "f"]).follow, Some(Follow::Descriptor));
        let o = options(&["-F", "f"]);
        assert_eq!((o.follow, o.retry, o.warnings.len()), (Some(Follow::Name), true, 0));
        let o = options(&["-f", "-s", ".25", "--pid=12", "--pid", "7", "--max-unchanged-stats=2", "f"]);
        assert_eq!((o.sleep, o.pids, o.max_unchanged), (Duration::from_millis(250), vec![12, 7], 2));
        assert!(options(&["-f", "--pid=0", "f"]).pids.is_empty());
        assert_eq!(options(&["-f", "-s", "inf", "f"]).sleep, Duration::MAX);
        assert_eq!(options(&["-f", "--retry", "f"]).warnings, ["--retry only effective for the initial open"]);
        assert_eq!(options(&["--retry", "--pid=3", "f"]).warnings.len(), 2);
    }

    fn stream(args: &[&str], input: &[u8]) -> Vec<u8> {
        let o = options(args);
        let mut out = Vec::new();
        stream_part(&mut &input[..], &o, if o.zero { 0 } else { b'\n' }, &mut out).ok().unwrap();
        out
    }

    /// Lines across many reads; a last line without its separator.
    #[test]
    fn streams() {
        let mut text = Vec::new();
        for i in 0..100_000 {
            text.extend_from_slice(format!("line {i}\n").as_bytes());
        }
        assert_eq!(stream(&["-n", "2"], &text), b"line 99998\nline 99999\n");
        assert_eq!(stream(&["-n", "+100000"], &text), b"line 99999\n");
        assert_eq!(stream(&["-c", "6"], &text), b"99999\n");
        assert_eq!(stream(&["-c", "+3"], b"abcd"), b"cd");
        assert_eq!(stream(&["-n", "2"], b"a\nb\nc"), b"b\nc");
        assert_eq!(stream(&["-n", "5"], b"a\nb\n"), b"a\nb\n");
        assert_eq!(stream(&["-n", "1"], b""), b"");
        assert_eq!(stream(&["-n", "1"], b"\n\n"), b"\n");
    }
}
