//! `cmp`: compares two files byte by byte, with every option and message of GNU diffutils 3.12. The files are read a block at a time, so their size does not matter.
//! Exit status: 0 same, 1 different, 2 trouble.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

use brush_core::rawbytes;
use memchr::memchr_iter;

use crate::builtin_io::{BROKEN_PIPE_STATUS, fill, os_error_text};
use crate::getopt::{Item, Spec, scan};
use crate::ls::quotef;
use crate::stop::Watched;
use crate::tool::{Io, broken_pipe, tool};

tool!(Cmp, "cmp", "compare two files byte by byte", run);

const SPEC: Spec = Spec {
    flags: "blsv",
    valued: "in",
    long: &[
        ("print-bytes", false),
        ("print-chars", false),
        ("ignore-initial", true),
        ("verbose", false),
        ("bytes", true),
        ("silent", false),
        ("quiet", false),
        ("version", false),
        ("help", false),
    ],
    optional: &[],
};

const HELP: &str = "\
Usage: cmp [OPTION]... FILE1 [FILE2 [SKIP1 [SKIP2]]]
Compare two files byte by byte. No FILE2, or '-', is standard input.

  -b, --print-bytes            show the bytes that differ
  -i, --ignore-initial=SKIP    leave out the first SKIP bytes of both files
  -i, --ignore-initial=SKIP1:SKIP2  the first SKIP1 of FILE1 and SKIP2 of FILE2
  -l, --verbose                the place and the value of every byte that differs
  -n, --bytes=LIMIT            compare at most LIMIT bytes
  -s, --quiet, --silent        no output, the status alone
      --help, -v, --version

SKIP and LIMIT may end with kB (1000), K (1024), MB, M, GB, G and so on for T, P, E, Z, Y.
Status: 0 same, 1 different, 2 trouble.
";

/// The most bytes there can be.
const MOST: u64 = i64::MAX as u64;

/// How much of each file is compared at once.
const BLOCK: usize = 128 << 10;

/// How many bytes are looked at together for the first that differ.
const STEP: usize = 64;

/// What is told of the bytes that differ.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    First,
    All,
    Silent,
}

/// What the command line asks for.
struct Options {
    mode: Mode,
    show_bytes: bool,
    limit: u64,
    skip: [u64; 2],
    names: [String; 2],
}

/// Why there is nothing to compare.
enum Stop {
    Usage(String),
    /// An option the system's program may know.
    Unknown(String),
    Text(&'static str),
}

/// Reads a number of bytes: decimal, octal after `0`, hexadecimal after `0x`, and a unit; none when it is no such number. @param text: the number.
fn bytes(text: &str) -> Option<u64> {
    let digits = text.trim_ascii_start();
    let (is_negative, digits) = match digits.as_bytes().first() {
        Some(b'-') => (true, &digits[1..]),
        Some(b'+') => (false, &digits[1..]),
        _ => (false, digits),
    };
    let hexadecimal =
        digits.strip_prefix("0x").or(digits.strip_prefix("0X")).filter(|rest| rest.starts_with(|c: char| c.is_ascii_hexdigit()));
    let (radix, digits) = match hexadecimal {
        Some(rest) => (16, rest),
        None => (if digits.starts_with('0') { 8 } else { 10 }, digits),
    };
    let (number, unit) = digits.split_at(digits.find(|c: char| !c.is_digit(radix)).unwrap_or(digits.len()));
    if !unit.is_empty() && !unit.starts_with(['k', 'K', 'M', 'G', 'T', 'P', 'E', 'Z', 'Y']) {
        return None;
    }
    let factor = crate::count::suffix_factor(unit)?;
    let number = match number {
        "" if unit.is_empty() || unit != text => return None,
        "" => 1,
        _ => u128::from_str_radix(number, radix).unwrap_or(u128::MAX),
    };
    let all = number.saturating_mul(factor);
    (!is_negative || all == 0).then(|| u64::try_from(all).unwrap_or(MOST).min(MOST))
}

impl Options {
    /// Leaves out the start of a file, the longest that is asked for. @param at: which file. @param text: how many bytes.
    fn skip(&mut self, at: usize, text: &str) -> Result<(), Stop> {
        let skip = bytes(text).ok_or_else(|| Stop::Usage(format!("invalid --ignore-initial value '{text}'")))?;
        self.skip[at] = self.skip[at].max(skip);
        Ok(())
    }

    /// @param mode: what is to be told.
    fn mode(&mut self, mode: Mode) -> Result<(), Stop> {
        if self.mode != Mode::First && self.mode != mode {
            return Err(Stop::Usage("options -l and -s are incompatible".into()));
        }
        self.mode = mode;
        Ok(())
    }

    /// Reads the command line. @param args: its words.
    fn parse(args: &[&str]) -> Result<Self, Stop> {
        let names = [String::new(), "-".into()];
        let mut o = Self { mode: Mode::First, show_bytes: false, limit: MOST, skip: [0; 2], names };
        let mut operands = Vec::new();
        for item in scan(args, &SPEC) {
            match item.map_err(Stop::Unknown)? {
                Item::Operand(name) => operands.push(name),
                Item::Short('b', _) | Item::Long("print-bytes" | "print-chars", _) => o.show_bytes = true,
                Item::Short('l', _) | Item::Long("verbose", _) => o.mode(Mode::All)?,
                Item::Short('s', _) | Item::Long("silent" | "quiet", _) => o.mode(Mode::Silent)?,
                Item::Short('i', Some(skip)) | Item::Long("ignore-initial", Some(skip)) => {
                    let both = skip.split_once(':');
                    let first = both.map_or(&*skip, |(first, _)| first);
                    if bytes(first).is_none() {
                        return Err(Stop::Usage(format!("invalid --ignore-initial value '{skip}'")));
                    }
                    o.skip(0, first)?;
                    o.skip(1, both.map_or(first, |(_, second)| second))?;
                }
                Item::Short('n', Some(limit)) | Item::Long("bytes", Some(limit)) => {
                    let limit = bytes(&limit).ok_or_else(|| Stop::Usage(format!("invalid --bytes value '{limit}'")))?;
                    o.limit = o.limit.min(limit);
                }
                Item::Short('v', _) | Item::Long("version", _) => {
                    return Err(Stop::Text(concat!("cmp (lajush) ", env!("CARGO_PKG_VERSION"), "\n")));
                }
                _ => return Err(Stop::Text(HELP)),
            }
        }
        let mut operands = operands.into_iter();
        let last = args.last().unwrap_or(&"cmp");
        o.names[0] = operands.next().ok_or_else(|| Stop::Usage(format!("missing operand after '{last}'")))?;
        if let Some(name) = operands.next() {
            o.names[1] = name;
        }
        for at in 0..2 {
            if let Some(skip) = operands.next() {
                o.skip(at, &skip)?;
            }
        }
        match operands.next() {
            Some(extra) => Err(Stop::Usage(format!("extra operand '{extra}'"))),
            None => Ok(o),
        }
    }
}

/// One of the two files.
struct Input {
    reader: Box<dyn Read>,
    /// The file itself, where the system has one, which shares its place with the reader.
    file: Option<File>,
    /// Whether it is a folder, of which nothing can be read.
    is_folder: bool,
}

impl Input {
    /// @param io: the command's streams. @param name: the file's name.
    fn open(io: &mut Io, name: &str) -> io::Result<Self> {
        if name == "-" {
            return Ok(Self { file: io.stdin_file(), reader: io.take_stdin(), is_folder: false });
        }
        if let Some(reader) = io.device(name) {
            return Ok(Self { reader, file: None, is_folder: false });
        }
        let path = io.path(name);
        if path.is_dir() {
            return Ok(Self { reader: Box::new(io::empty()), file: None, is_folder: true });
        }
        let file = File::open(path)?;
        Ok(Self { file: Some(file.try_clone()?), reader: Box::new(Watched(file)), is_folder: false })
    }

    /// Leaves out the next bytes, without reading those that a regular file is known to have. @param count: how many.
    fn skip(&mut self, count: u64) -> io::Result<()> {
        let known = self.left().unwrap_or(0).min(count);
        let forward = SeekFrom::Current(i64::try_from(known).unwrap_or(0));
        let passed = if self.file.as_ref().is_some_and(|mut file| file.seek(forward).is_ok()) { known } else { 0 };
        io::copy(&mut (&mut self.reader).take(count - passed), &mut io::sink()).map(|_| ())
    }

    /// Where the file stands, if it has a place.
    fn position(&self) -> Option<u64> {
        self.file.as_ref()?.stream_position().ok()
    }

    /// How many bytes are left, by what the system says a regular file's size is.
    fn left(&self) -> Option<u64> {
        let meta = self.file.as_ref()?.metadata().ok().filter(std::fs::Metadata::is_file)?;
        Some(meta.len().saturating_sub(self.position()?))
    }

    /// Fills a block; returns how much there was. @param block: where the bytes go.
    fn fill(&mut self, block: &mut [u8]) -> io::Result<usize> {
        if self.is_folder {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, "Is a directory"));
        }
        fill(&mut *self.reader, block)
    }

    /// Whether both are the same file at the same place. @param other: the other file.
    fn is_same(&self, other: &Self) -> bool {
        // @param input: an input.
        let handle = |input: &Self| same_file::Handle::from_file(input.file.as_ref()?.try_clone().ok()?).ok();
        self.position().is_some() && self.position() == other.position() && handle(self).is_some_and(|this| Some(this) == handle(other))
    }
}

/// What stopped the comparison: a file that cannot be read, or an output that cannot be written.
enum Fault {
    Read(usize, io::Error),
    Write(io::Error),
}

impl From<io::Error> for Fault {
    /// @param e: the failure.
    fn from(e: io::Error) -> Self {
        Self::Write(e)
    }
}

/// Where the first byte is that differs. @param a: some bytes. @param b: as many others.
fn first_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    let step = a.chunks(STEP).zip(b.chunks(STEP)).position(|(a, b)| a != b)? * STEP;
    a[step..].iter().zip(&b[step..]).position(|(a, b)| a != b).map(|at| step + at)
}

/// Compares two open files; returns whether they are the same. @param io: the command's streams. @param o: what is asked. @param inputs: the files.
fn compare(io: &mut Io, o: &Options, inputs: &mut [Input; 2]) -> Result<bool, Fault> {
    let left = [inputs[0].left(), inputs[1].left()];
    if let (Mode::Silent, [Some(a @ 1..), Some(b @ 1..)]) = (o.mode, left)
        && a.min(o.limit) != b.min(o.limit)
    {
        return Ok(false);
    }
    let width = left.into_iter().flatten().fold(o.limit, u64::min).to_string().len();
    let mut blocks = [vec![0; BLOCK], vec![0; BLOCK]];
    let (mut before, mut newlines, mut is_same, mut last) = (0, 0, true, b'\n');
    loop {
        let want = usize::try_from(o.limit - before).unwrap_or(BLOCK).min(BLOCK);
        let mut had = [0; 2];
        for (at, input) in inputs.iter_mut().enumerate() {
            had[at] = input.fill(&mut blocks[at][..want]).map_err(|e| Fault::Read(at, e))?;
        }
        let common = had[0].min(had[1]);
        let (a, b) = (&blocks[0][..common], &blocks[1][..common]);
        let mut from = 0;
        while let Some(at) = first_difference(&a[from..], &b[from..]).map(|at| from + at) {
            let (byte, one, other) = (before + at as u64 + 1, a[at], b[at]);
            match (o.mode, o.show_bytes) {
                (Mode::Silent, _) => {}
                (Mode::First, with_bytes) => {
                    let line = newlines + memchr_iter(b'\n', &a[..at]).count() + 1;
                    for name in [&o.names[0], " ", &o.names[1]] {
                        io.out.write_all(&rawbytes::encode(name))?;
                    }
                    write!(io.out, " differ: byte {byte}, line {line}")?;
                    if with_bytes {
                        write!(io.out, " is {one:3o} {} {other:3o} {}", shown(one), shown(other))?;
                    }
                    writeln!(io.out)?;
                }
                (Mode::All, true) => writeln!(io.out, "{byte:width$} {one:3o} {:<4} {other:3o} {}", shown(one), shown(other))?,
                (Mode::All, false) => writeln!(io.out, "{byte:width$} {one:3o} {other:3o}")?,
            }
            if o.mode != Mode::All {
                return Ok(false);
            }
            is_same = false;
            from = at + 1;
        }
        before += common as u64;
        last = a.last().copied().unwrap_or(last);
        if o.mode == Mode::First {
            newlines += memchr_iter(b'\n', a).count();
        }
        if had[0] == had[1] {
            if had[0] == want && before < o.limit {
                continue;
            }
            return Ok(is_same);
        }
        if o.mode != Mode::Silent {
            io.out.flush()?;
            let place = match (o.mode, last) {
                _ if before == 0 => "which is empty".to_owned(),
                (Mode::All, _) => format!("after byte {before}"),
                (_, b'\n') => format!("after byte {before}, line {newlines}"),
                _ => format!("after byte {before}, in line {}", newlines + 1),
            };
            let short = &o.names[usize::from(had[1] < had[0])];
            io.complain("cmp", &format!("EOF on '{short}' {place}"));
        }
        return Ok(false);
    }
}

/// Opens the files and compares them; returns whether they are the same. @param io: the command's streams. @param o: what is asked.
fn files(io: &mut Io, o: &Options) -> Result<bool, Fault> {
    // @param name: an operand.
    let is_input = |name: &String| matches!(&**name, "-" | "/dev/stdin" | "/dev/fd/0");
    let one_name = o.names[0] == o.names[1] || o.names.iter().all(is_input);
    // @param at: which operand.
    let mut open = |at: usize| Input::open(io, &o.names[at]).map_err(|e| Fault::Read(at, e));
    let mut inputs = [open(0)?, open(1)?];
    if one_name && o.skip[0] == o.skip[1] {
        return Ok(true);
    }
    for (at, input) in inputs.iter_mut().enumerate() {
        input.skip(o.skip[at]).map_err(|e| Fault::Read(at, e))?;
    }
    Ok(inputs[0].is_same(&inputs[1]) || compare(io, o, &mut inputs)?)
}

/// Runs `cmp`; returns the status. @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let o = match Options::parse(args) {
        Ok(o) => o,
        Err(Stop::Unknown(message)) => return io.refuse(2, &format!("cmp: {message}\ncmp: Try 'cmp --help' for more information.")),
        Err(Stop::Usage(message)) => {
            io.complain("cmp", &message);
            io.complain("cmp", "Try 'cmp --help' for more information.");
            return 2;
        }
        Err(Stop::Text(text)) => return if io.out.write_all(text.as_bytes()).is_ok() { 0 } else { 2 },
    };
    match files(io, &o).and_then(|is_same| Ok(io.out.flush().map(|()| is_same)?)) {
        Ok(is_same) => return u8::from(!is_same),
        Err(Fault::Write(e)) if broken_pipe(&e) => return BROKEN_PIPE_STATUS,
        Err(Fault::Write(e)) => io.complain_io("cmp", "standard output", &e),
        Err(Fault::Read(_, e)) if o.mode == Mode::Silent && e.kind() == io::ErrorKind::NotFound => {}
        Err(Fault::Read(at, e)) => {
            let message = format!("{}: {}", quotef(&rawbytes::encode(&o.names[at])), os_error_text(&e));
            let _ = io.out.flush();
            io.complain("cmp", &message);
        }
    }
    2
}

/// A byte as `cat -t` shows it. @param b: the byte.
fn shown(b: u8) -> String {
    match b {
        0..=31 => format!("^{}", (b + 64) as char),
        127 => "^?".to_owned(),
        128..=255 => format!("M-{}", shown(b - 128)),
        _ => (b as char).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{MOST, bytes, first_difference, shown};

    #[test]
    fn bytes_show_as_cat_t_does() {
        assert_eq!(shown(b'n'), "n");
        assert_eq!(shown(b'\n'), "^J");
        assert_eq!(shown(0xff), "M-^?");
    }

    #[test]
    fn numbers_of_bytes_read_as_gnu_does() {
        let good = [
            ("0", 0),
            ("010", 8),
            ("0x1f", 31),
            ("+7", 7),
            (" 7", 7),
            ("-0", 0),
            ("K", 1024),
            ("2kB", 2000),
            ("1KiB", 1024),
            ("0K", 0),
            ("1KD", 1000),
        ];
        for (text, want) in good {
            assert_eq!(bytes(text), Some(want), "{text}");
        }
        for text in ["9E", "99999999999999999999", "1Y"] {
            assert_eq!(bytes(text), Some(MOST), "{text}");
        }
        for text in ["", "-1", "x", "08", "0x", "1Q", "1b", "1c", "1m", "1M5", "1Ki", "1KBB", "+K", "1 "] {
            assert_eq!(bytes(text), None, "{text}");
        }
    }

    #[test]
    fn the_first_difference_is_found_across_steps() {
        let a = vec![b'x'; 200];
        for at in [0, 63, 64, 127, 199] {
            let mut b = a.clone();
            b[at] = b'y';
            assert_eq!(first_difference(&a, &b), Some(at));
        }
        assert_eq!(first_difference(&a, &a), None);
    }
}
