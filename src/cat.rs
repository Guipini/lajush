//! In-process `cat`: every form runs here; nothing starts a process.
//!
//! Options follow GNU `cat`: `-A`, `-b`, `-e`, `-E`, `-n`, `-s`, `-t`,
//! `-T`, `-u` (ignored), `-v` and their long forms by any unambiguous prefix,
//! anywhere before `--`. Line numbers, a pending carriage return and blank
//! squeezing carry from one file to the next, as in GNU `cat`. A missing
//! file, a directory or an input that is the (non-empty) output file is
//! reported and skipped; the status is then 1.

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::OpenFiles;
use std::fs::File;
use std::io::{self, Read, Write};

use crate::builtin_io::{BROKEN_PIPE_STATUS, CHUNK, Failure, describe, device, maybe_quote, os_error_text, read_some, regular_file};
use crate::getopt::{Item, Spec, scan};

/// Which lines get numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Numbering {
    None,
    NonBlank,
    All,
}

/// How to show the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Show {
    pub number: Numbering,
    pub squeeze_blank: bool,
    pub tabs: bool,
    pub ends: bool,
    pub nonprinting: bool,
}

impl Show {
    const PLAIN: Show = Show { number: Numbering::None, squeeze_blank: false, tabs: false, ends: false, nonprinting: false };
}

/// A parsed `cat` command line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Parsed {
    Run { show: Show, files: Vec<String> },
    Help,
    Version,
}

/// `cat`'s options.
const SPEC: Spec = Spec {
    flags: "AbeEnstTuv",
    valued: "",
    optional: &[],
    long: &[
        ("number-nonblank", false),
        ("number", false),
        ("squeeze-blank", false),
        ("show-nonprinting", false),
        ("show-ends", false),
        ("show-tabs", false),
        ("show-all", false),
        ("help", false),
        ("version", false),
    ],
};

/// Reads `cat`'s arguments; the error is the message after `cat: `.
pub(crate) fn parse(args: &[&str]) -> Result<Parsed, String> {
    let mut show = Show::PLAIN;
    let (mut number, mut nonblank) = (false, false);
    let mut files = Vec::new();
    for item in scan(args, &SPEC) {
        let c = match item? {
            Item::Operand(file) => {
                files.push(file);
                continue;
            }
            Item::Short(c, _) => c,
            Item::Long("show-all", _) => 'A',
            Item::Long("number-nonblank", _) => 'b',
            Item::Long("show-ends", _) => 'E',
            Item::Long("number", _) => 'n',
            Item::Long("squeeze-blank", _) => 's',
            Item::Long("show-tabs", _) => 'T',
            Item::Long("show-nonprinting", _) => 'v',
            Item::Long("help", _) => return Ok(Parsed::Help),
            Item::Long(_, _) => return Ok(Parsed::Version),
        };
        match c {
            'A' => (show.nonprinting, show.ends, show.tabs) = (true, true, true),
            'b' => nonblank = true,
            'e' => (show.nonprinting, show.ends) = (true, true),
            'E' => show.ends = true,
            'n' => number = true,
            's' => show.squeeze_blank = true,
            't' => (show.nonprinting, show.tabs) = (true, true),
            'T' => show.tabs = true,
            'v' => show.nonprinting = true,
            _ => {} // -u: ignored, as in GNU cat.
        }
    }
    show.number = if nonblank {
        Numbering::NonBlank
    } else if number {
        Numbering::All
    } else {
        Numbering::None
    };
    if files.is_empty() {
        files.push("-".into());
    }
    Ok(Parsed::Run { show, files })
}

/// GNU `cat`'s line state, carried from one input to the next.
pub(crate) struct Lines {
    show: Show,
    /// The next line number.
    number: u64,
    at_line_start: bool,
    /// A carriage return held back until the next byte shows how to print it.
    pending_cr: bool,
    /// A blank line was just printed (for `-s`).
    blank_kept: bool,
}

impl Lines {
    pub(crate) fn new(show: Show) -> Self {
        Lines { show, number: 1, at_line_start: true, pending_cr: false, blank_kept: false }
    }

    fn write_number(&mut self, out: &mut impl Write) -> io::Result<()> {
        write!(out, "{:>6}\t", self.number)?;
        self.number += 1;
        Ok(())
    }

    fn end_of_line(&self) -> &'static [u8] {
        if self.show.ends { b"$\n" } else { b"\n" }
    }

    /// Prints one buffer of input.
    pub(crate) fn feed(&mut self, input: &[u8], out: &mut impl Write) -> io::Result<()> {
        let mut pos = 0;
        while pos < input.len() {
            if input[pos] == b'\n' {
                self.new_line(out)?;
                self.at_line_start = true;
                pos += 1;
                continue;
            }
            if self.pending_cr {
                out.write_all(b"\r")?;
                self.pending_cr = false;
                self.at_line_start = false;
            }
            self.blank_kept = false;
            if self.at_line_start && self.show.number != Numbering::None {
                self.write_number(out)?;
            }
            let used = self.write_to_end(&input[pos..], out)?;
            match input.get(pos + used) {
                None => {
                    self.at_line_start = false;
                    break;
                }
                Some(b'\r') => self.pending_cr = true,
                Some(_) => {
                    out.write_all(self.end_of_line())?;
                    self.at_line_start = true;
                }
            }
            pos += used + 1;
        }
        Ok(())
    }

    /// Ends the last input: a carriage return still held back is printed.
    pub(crate) fn finish(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.pending_cr {
            self.pending_cr = false;
            out.write_all(b"\r")?;
        }
        Ok(())
    }

    fn new_line(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.pending_cr {
            out.write_all(if self.show.ends { b"^M" } else { b"\r" })?;
            self.pending_cr = false;
            return out.write_all(self.end_of_line());
        }
        if !self.at_line_start || !self.show.squeeze_blank || !self.blank_kept {
            self.blank_kept = true;
            if self.at_line_start && self.show.number == Numbering::All {
                self.write_number(out)?;
            }
            out.write_all(self.end_of_line())?;
        }
        Ok(())
    }

    /// Writes `input` up to the line end (or, unless showing nonprinting
    /// characters, a carriage return); returns how many bytes it covered.
    fn write_to_end(&self, input: &[u8], out: &mut impl Write) -> io::Result<usize> {
        if self.show.nonprinting {
            let end = memchr::memchr(b'\n', input).unwrap_or(input.len());
            let tab: &[u8] = if self.show.tabs { b"^I" } else { b"\t" };
            for &byte in &input[..end] {
                match byte {
                    9 => out.write_all(tab),
                    0..=8 | 10..=31 => out.write_all(&[b'^', byte + 64]),
                    32..=126 => out.write_all(&[byte]),
                    127 => out.write_all(b"^?"),
                    128..=159 => out.write_all(&[b'M', b'-', b'^', byte - 64]),
                    160..=254 => out.write_all(&[b'M', b'-', byte - 128]),
                    255 => out.write_all(b"M-^?"),
                }?;
            }
            return Ok(end);
        }
        let end = memchr::memchr2(b'\n', b'\r', input).unwrap_or(input.len());
        if self.show.tabs {
            let mut rest = &input[..end];
            while let Some(t) = memchr::memchr(b'\t', rest) {
                out.write_all(&rest[..t])?;
                out.write_all(b"^I")?;
                rest = &rest[t + 1..];
            }
            out.write_all(rest)?;
        } else {
            out.write_all(&input[..end])?;
        }
        Ok(end)
    }
}

/// The `cat` builtin.
pub struct Cat {
    args: Vec<CommandArg>,
}

impl ParseArgs for Cat {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - concatenate files to standard output\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

const USAGE: &str = "Usage: cat [OPTION]... [FILE]...
Concatenate FILE(s) to standard output.

With no FILE, or when FILE is -, read standard input.

  -A, --show-all           equivalent to -vET
  -b, --number-nonblank    number nonempty output lines, overrides -n
  -e                       equivalent to -vE
  -E, --show-ends          display $ at end of each line
  -n, --number             number all output lines
  -s, --squeeze-blank      suppress repeated empty output lines
  -t                       equivalent to -vT
  -T, --show-tabs          display TAB characters as ^I
  -u                       (ignored)
  -v, --show-nonprinting   use ^ and M- notation, except for LFD and TAB
      --help               display this help and exit
      --version            output version information and exit
";

impl<SE: ShellExtensions> Builtin<SE> for Cat {
    type Error = brush_core::Error;

    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let args = crate::builtin_io::arg_texts(&self.args);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let text = match parse(&args) {
            Ok(Parsed::Run { show, files }) => return Ok(ExecutionResult::new(run(&context, show, &files))),
            Ok(Parsed::Help) => USAGE.to_string(),
            Ok(Parsed::Version) => format!("cat (lajush) {}\n", env!("CARGO_PKG_VERSION")),
            Err(message) => {
                let _ = writeln!(context.stderr(), "cat: {message}\nTry 'cat --help' for more information.");
                return Ok(ExecutionResult::new(1));
            }
        };
        let mut out = context.stdout();
        Ok(ExecutionResult::new(match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
            Ok(()) => 0,
            Err(e) => write_failed(&context, &e),
        }))
    }
}

/// The output when it is a regular file: its identity, and a handle for
/// its size.
type Output = Option<(same_file::Handle, File)>;

/// Whether reading `input` would feed `cat` its own output: the same file,
/// and the output not empty (an empty one has nothing to repeat).
fn is_own_output(input: &File, output: &Output) -> bool {
    let Some((out_id, out_file)) = output else { return false };
    let same = input.try_clone().ok().and_then(|f| same_file::Handle::from_file(f).ok()).is_some_and(|id| id == *out_id);
    same && out_file.metadata().is_ok_and(|m| m.len() > 0)
}

/// Prints every operand; returns the status.
fn run<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, show: Show, files: &[String]) -> u8 {
    let output: Output =
        regular_file(context.try_fd(OpenFiles::STDOUT_FD)).and_then(|f| Some((same_file::Handle::from_file(f.try_clone().ok()?).ok()?, f)));
    let mut out = context.stdout();
    let mut lines = (show != Show::PLAIN).then(|| Lines::new(show));
    let mut status = 0;
    let complain = |name: &str, what: &str| {
        let _ = writeln!(context.stderr(), "cat: {}: {what}", maybe_quote(name));
    };
    for name in files {
        let result = if name == "-" {
            if let Some(file) = regular_file(context.try_fd(OpenFiles::STDIN_FD))
                && is_own_output(&file, &output)
            {
                complain(name, "input file is output file");
                status = 1;
                continue;
            }
            print(&mut context.stdin(), &mut out, lines.as_mut())
        } else if let Some(mut file) = device(context, name) {
            print(&mut file, &mut out, lines.as_mut())
        } else {
            let path = context.shell.absolute_path(name);
            let opened = match std::fs::metadata(&path) {
                Ok(m) if m.is_dir() => Err("Is a directory".to_string()),
                Ok(_) => File::open(&path).map_err(|e| os_error_text(&e)),
                Err(e) => Err(os_error_text(&e)),
            };
            match opened {
                Ok(f) if is_own_output(&f, &output) => {
                    complain(name, "input file is output file");
                    status = 1;
                    continue;
                }
                Ok(mut file) => print(&mut file, &mut out, lines.as_mut()),
                Err(what) => {
                    complain(name, &what);
                    status = 1;
                    continue;
                }
            }
        };
        match result {
            Ok(()) => {}
            Err(Failure::Write(e)) => return write_failed(context, &e),
            Err(Failure::Read(e)) => {
                complain(name, &os_error_text(&e));
                status = 1;
            }
        }
    }
    let ended = match lines.as_mut() {
        Some(lines) => lines.finish(&mut out),
        None => Ok(()),
    };
    match ended.and_then(|()| out.flush()) {
        Ok(()) => status,
        Err(e) => write_failed(context, &e),
    }
}

/// Copies the input. @param from: read. @param to: written. @param lines: what it goes through when anything is shown.
fn print(from: &mut impl Read, to: &mut impl Write, lines: Option<&mut Lines>) -> Result<(), Failure> {
    let mut buf = vec![0u8; CHUNK];
    let Some(lines) = lines else {
        return copy(from, to, &mut buf);
    };
    let mut buffered = io::BufWriter::with_capacity(CHUNK, to);
    loop {
        let n = read_some(from, &mut buf)?;
        if n == 0 {
            break;
        }
        lines.feed(&buf[..n], &mut buffered).map_err(Failure::Write)?;
        buffered.flush().map_err(Failure::Write)?;
    }
    buffered.flush().map_err(Failure::Write)
}

/// The status for a failed write: quiet when the reader went away, as the
/// bundled `cat` was, otherwise reported.
fn write_failed<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, e: &io::Error) -> u8 {
    if e.kind() == io::ErrorKind::BrokenPipe {
        return BROKEN_PIPE_STATUS;
    }
    let _ = writeln!(context.stderr(), "cat: write error: {}", describe(e));
    1
}

/// Copies the input as it is. @param from: read. @param to: written. @param buf: what each piece goes through.
fn copy(from: &mut impl Read, to: &mut impl Write, buf: &mut [u8]) -> Result<(), Failure> {
    loop {
        let n = read_some(from, buf)?;
        if n == 0 {
            return Ok(());
        }
        to.write_all(&buf[..n]).map_err(Failure::Write)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(args: &[&str]) -> Show {
        match parse(args) {
            Ok(Parsed::Run { show, .. }) => show,
            other => panic!("{args:?}: {other:?}"),
        }
    }

    #[test]
    fn options_and_their_forms() {
        let all = Show { number: Numbering::None, squeeze_blank: false, tabs: true, ends: true, nonprinting: true };
        assert_eq!(show(&[]), Show::PLAIN);
        assert_eq!(show(&["-A"]), all);
        assert_eq!(show(&["-vET"]), all);
        assert_eq!(show(&["--show-all"]), all);
        assert_eq!(show(&["--show-a"]), all);
        assert_eq!(show(&["-e"]), Show { tabs: false, ..all });
        assert_eq!(show(&["-t"]), Show { ends: false, ..all });
        assert_eq!(show(&["-n"]).number, Numbering::All);
        assert_eq!(show(&["--number"]).number, Numbering::All);
        assert_eq!(show(&["-nb"]).number, Numbering::NonBlank);
        assert_eq!(show(&["-b", "-n"]).number, Numbering::NonBlank);
        assert!(show(&["f", "-s"]).squeeze_blank);
        assert_eq!(show(&["-u"]), Show::PLAIN);
        match parse(&["a", "--", "-n", "-"]) {
            Ok(Parsed::Run { show, files }) => {
                assert_eq!(show, Show::PLAIN);
                assert_eq!(files, ["a", "-n", "-"]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(parse(&["--help"]), Ok(Parsed::Help));
        assert_eq!(parse(&["--vers"]), Ok(Parsed::Version));
    }

    #[test]
    fn usage_errors_name_the_problem() {
        for (args, want) in [
            (&["-x"][..], "invalid option -- 'x'"),
            (&["-nx"], "invalid option -- 'x'"),
            (&["--foo"], "unrecognized option '--foo'"),
            (&["--num"], "option '--num' is ambiguous; possibilities: '--number-nonblank' '--number'"),
            (&["--number=1"], "option '--number' doesn't allow an argument"),
        ] {
            assert_eq!(parse(args), Err(want.to_string()), "{args:?}");
        }
    }

    fn shown(args: &[&str], inputs: &[&[u8]]) -> Vec<u8> {
        let mut lines = Lines::new(show(args));
        let mut out = Vec::new();
        for input in inputs {
            lines.feed(input, &mut out).unwrap();
        }
        lines.finish(&mut out).unwrap();
        out
    }

    #[test]
    fn shows_lines_as_gnu_cat_does() {
        for (args, input, want) in [
            (&["-n"][..], &b"a\nb\n"[..], &b"     1\ta\n     2\tb\n"[..]),
            (&["-n"], b"a\n\nb", b"     1\ta\n     2\t\n     3\tb"),
            (&["-b"], b"a\n\nb\n", b"     1\ta\n\n     2\tb\n"),
            (&["-s"], b"a\n\n\n\nb\n", b"a\n\nb\n"),
            (&["-sn"], b"\n\n\na\n", b"     1\t\n     2\ta\n"),
            (&["-E"], b"a\r\nb\rc\r", b"a^M$\nb\rc\r"),
            (&["-n"], b"a\r\nb\rc\r", b"     1\ta\r\n     2\tb\rc\r"),
            (&["-T"], b"a\tb\n", b"a^Ib\n"),
            (&["-v"], b"\x00\x1b\x7f\x80\xa0\xff\t\r\n", b"^@^[^?M-^@M- M-^?\t^M\n"),
            (&["-A"], b"a\tb\r\n", b"a^Ib^M$\n"),
        ] {
            assert_eq!(shown(args, &[input]), want, "{args:?} {:?}", String::from_utf8_lossy(input));
        }
    }

    /// Numbers, held carriage returns and squeezing carry across inputs and
    /// across reads.
    #[test]
    fn state_carries_across_inputs() {
        assert_eq!(shown(&["-n"], &[b"a\nb", b"c\nd\n"]), b"     1\ta\n     2\tbc\n     3\td\n");
        assert_eq!(shown(&["-E"], &[b"a\r", b"\nb\n"]), b"a^M$\nb$\n");
        assert_eq!(shown(&["-s"], &[b"a\n\n", b"\n\nb\n"]), b"a\n\nb\n");
        assert_eq!(shown(&["-n"], &[b"x\r"]), b"     1\tx\r");
        let mut many = Vec::new();
        for i in 1..=1_000_001u32 {
            many.extend_from_slice(if i % 2 == 0 { b"y\n" } else { b"x\n" });
        }
        let out = shown(&["-n"], &[&many]);
        assert!(out.ends_with(b"1000001\tx\n"), "{:?}", String::from_utf8_lossy(&out[out.len() - 20..]));
    }
}
