//! Pieces shared by the in-process builtins.

use brush_core::ShellFd;
use brush_core::commands::ExecutionContext;
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::OpenFile;
use std::fs::File;
#[cfg(windows)]
use std::io::Write;
use std::io::{self, Read};
use std::path::Path;

/// Bytes read and written at a time.
pub(crate) const CHUNK: usize = 64 * 1024;

/// Status of a builtin that ends quietly because its reader closed the pipe
/// early: 128 plus `SIGPIPE`, as bash reports a GNU program that signal ended.
pub(crate) const BROKEN_PIPE_STATUS: u8 = 141;

/// An I/O error's text without the trailing ` (os error N)`, as the bundled
/// commands print it.
pub(crate) fn describe(e: &io::Error) -> String {
    let text = e.to_string();
    match text.rfind(" (os error ") {
        Some(i) => text[..i].to_string(),
        None => text,
    }
}

/// Moves a file over another; a read-only one is replaced too, which only Windows refuses. @param from: the file. @param to: its new place.
pub(crate) fn move_over(from: &Path, to: &Path) -> io::Result<()> {
    writable_for(to, || std::fs::rename(from, to))
}

/// Removes a file; a read-only one too, which only Windows refuses. @param path: the file.
pub(crate) fn remove(path: &Path) -> io::Result<()> {
    writable_for(path, || std::fs::remove_file(path))
}

/// Does what Windows refuses for a read-only file, which stays read-only if that fails. @param path: the file. @param act: does it.
#[cfg(windows)]
fn writable_for(path: &Path, act: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let old = std::fs::symlink_metadata(path).ok().filter(|m| m.is_file() && m.permissions().readonly());
    let Some(old) = old.map(|m| m.permissions()) else { return act() };
    let mut rights = old.clone();
    #[expect(clippy::permissions_set_readonly_false, reason = "only until it is gone")]
    rights.set_readonly(false);
    std::fs::set_permissions(path, rights)?;
    let done = act();
    if done.is_err() {
        let _ = std::fs::set_permissions(path, old);
    }
    done
}

/// The folder alone decides on Unix. @param _path: unused. @param act: is done.
#[cfg(not(windows))]
fn writable_for(_path: &Path, act: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    act()
}

/// A failed copy, by side.
pub(crate) enum Failure {
    Read(io::Error),
    Write(io::Error),
}

/// One read, retried when interrupted. A command told to stop does it here, also where its input ends for that. @param from: the input. @param buf: gets the bytes.
pub(crate) fn read_some(from: &mut impl io::Read, buf: &mut [u8]) -> Result<usize, Failure> {
    crate::stop::check();
    loop {
        match from.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Ok(0) => {
                crate::stop::check();
                return Ok(0);
            }
            r => return r.map_err(Failure::Read),
        }
    }
}

/// Lines read in chunks, each with its separator (added to a last line
/// that lacks one).
pub(crate) struct Lines<'r, R> {
    from: &'r mut R,
    buf: Vec<u8>,
    start: usize,
    end: usize,
    eof: bool,
    sep: u8,
}

impl<'r, R: io::Read> Lines<'r, R> {
    pub(crate) fn new(from: &'r mut R, sep: u8) -> Self {
        Self { from, buf: vec![0; CHUNK], start: 0, end: 0, eof: false, sep }
    }

    pub(crate) fn next_line(&mut self) -> Result<Option<&[u8]>, Failure> {
        Ok(self.next_ended()?.map(|(line, _)| line))
    }

    /// The next line, and whether its separator was added because the input
    /// ended without one.
    pub(crate) fn next_ended(&mut self) -> Result<Option<(&[u8], bool)>, Failure> {
        let mut searched = self.start;
        loop {
            if let Some(i) = memchr::memchr(self.sep, &self.buf[searched..self.end]) {
                let line = self.start..searched + i + 1;
                self.start = line.end;
                return Ok(Some((&self.buf[line], false)));
            }
            if self.eof {
                if self.start == self.end {
                    return Ok(None);
                }
                if self.end == self.buf.len() {
                    self.buf.push(self.sep);
                } else {
                    self.buf[self.end] = self.sep;
                }
                self.end += 1;
                let line = self.start..self.end;
                self.start = self.end;
                return Ok(Some((&self.buf[line], true)));
            }
            if self.start > 0 {
                self.buf.copy_within(self.start..self.end, 0);
                self.end -= self.start;
                self.start = 0;
            }
            searched = self.end;
            if self.end == self.buf.len() {
                self.buf.resize(self.buf.len() * 2, 0);
            }
            match read_some(self.from, &mut self.buf[self.end..])? {
                0 => self.eof = true,
                n => self.end += n,
            }
        }
    }
}

/// An OS error's text as GNU tools print it: the common kinds by their
/// POSIX wording, others as the system words them without ` (os error N)`.
pub(crate) fn os_error_text(e: &io::Error) -> String {
    use io::ErrorKind::*;
    if e.raw_os_error().is_none() {
        return e.to_string();
    }
    match e.kind() {
        NotFound => "No such file or directory",
        PermissionDenied => "Permission denied",
        BrokenPipe => "Broken pipe",
        AlreadyExists => "Already exists",
        InvalidInput => "Invalid input",
        InvalidData => "Invalid data",
        IsADirectory => "Is a directory",
        _ => return describe(e),
    }
    .to_string()
}

/// What a link holds, as the shell shows a path: with `/` on Windows, and a byte that is not UTF-8 as its stand-in. @param path: the link.
pub(crate) fn link_text(path: &Path) -> io::Result<String> {
    let target = std::fs::read_link(path)?;
    Ok(match target.to_str() {
        Some(text) if cfg!(windows) => text.replace('\\', "/"),
        _ => brush_core::rawbytes::decode(target.as_os_str().as_encoded_bytes()),
    })
}

/// An error as Unix has it: Windows finds nothing below a file, where Unix says that it is no folder. @param path: what was looked for; @param e: the error.
pub(crate) fn unix_error(path: &Path, e: io::Error) -> io::Error {
    let is_below_file = cfg!(windows)
        && e.kind() == io::ErrorKind::NotFound
        && path.parent().is_some_and(|parent| parent.metadata().is_ok_and(|meta| !meta.is_dir()));
    if is_below_file { io::Error::other("Not a directory") } else { e }
}

/// A word quoted for bash. @param word: the word.
pub(crate) fn bash_quote(word: &str) -> String {
    if !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+%@".contains(c)) {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// Text quoted as GNU's `quote` does in a UTF-8 locale, with `'` for its
/// curly quotes: a backslash doubled, control characters escaped, and a
/// byte that is not UTF-8 in octal.
pub(crate) fn gnu_quote(bytes: &[u8]) -> String {
    let mut out = String::from("'");
    let mut at = 0;
    while at < bytes.len() {
        let (n, c) = crate::utf8::step(&bytes[at..]);
        match c {
            Some('\\') => out.push_str("\\\\"),
            Some('\u{7}') => out.push_str("\\a"),
            Some('\u{8}') => out.push_str("\\b"),
            Some('\u{c}') => out.push_str("\\f"),
            Some('\n') => out.push_str("\\n"),
            Some('\r') => out.push_str("\\r"),
            Some('\t') => out.push_str("\\t"),
            Some('\u{b}') => out.push_str("\\v"),
            Some(c) if !c.is_control() => out.push(c),
            _ => bytes[at..at + n].iter().for_each(|b| out.push_str(&format!("\\{b:03o}"))),
        }
        at += n;
    }
    out.push('\'');
    out
}

/// `name` quoted for a message, as GNU tools quote file names.
pub(crate) fn quote(name: &str) -> String {
    if !name.contains('\'') {
        format!("'{name}'")
    } else if !name.contains(['"', '$', '`', '\\']) {
        format!("\"{name}\"")
    } else {
        format!("'{}'", name.replace('\'', "'\\''"))
    }
}

/// `name` as GNU tools show it where quotes are optional: bare unless the
/// shell would read it differently, else as [`quote`] gives it. A backslash
/// alone does not call for quotes: it is the path separator here.
pub(crate) fn maybe_quote(name: &str) -> String {
    let special = |c: char| c.is_whitespace() || "|&;<>()$`\"'*?[]=^{}".contains(c) || c.is_ascii_control();
    if name.is_empty() || name.starts_with(['~', '#', '!']) || name.contains(special) { quote(name) } else { name.to_string() }
}

/// Fills a block; returns how much there was. @param from: what to read. @param block: where the bytes go.
pub(crate) fn fill(from: &mut dyn Read, block: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < block.len() {
        match from.read(&mut block[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// A handle on an open file if it is a regular file; none for pipes, consoles and devices. It shares the file's position. @param file: the open file.
pub(crate) fn regular_file(file: Option<OpenFile>) -> Option<File> {
    system_file(file?).filter(|file| file.metadata().is_ok_and(|meta| meta.is_file()))
}

/// A handle on what an open file is to the system; none for the shell's own streams. It shares the file's position. @param file: the open file.
pub(crate) fn system_file(file: OpenFile) -> Option<File> {
    match file {
        OpenFile::File(f) => f.try_clone().ok(),
        OpenFile::Stdin(s) => clone_std(s),
        OpenFile::Stdout(s) => clone_std(s),
        _ => None,
    }
}

/// The open file a device name stands for on Linux, for Windows has no such files: `None` for any other name, and for a descriptor
/// the shell does not have open, which then fails as a missing file. @param context: the running command. @param name: a file operand.
pub(crate) fn device<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, name: &str) -> Option<OpenFile> {
    let fd: ShellFd = match name {
        "/dev/null" => return brush_core::sys::fs::open_null_file().ok().map(OpenFile::from),
        #[cfg(windows)]
        "/dev/zero" => return Some(OpenFile::Stream(Box::new(Endless::Zeros))),
        #[cfg(windows)]
        "/dev/random" | "/dev/urandom" => return Some(OpenFile::Stream(Box::new(Endless::Random))),
        "/dev/stdin" => 0,
        "/dev/stdout" => 1,
        "/dev/stderr" => 2,
        _ => {
            let n = name.strip_prefix("/dev/fd/")?;
            if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            n.parse().ok()?
        }
    };
    context.try_fd(fd)
}

/// The devices of Linux that give bytes without end, and take any.
#[cfg(windows)]
#[derive(Clone, Copy)]
enum Endless {
    Zeros,
    Random,
}

#[cfg(windows)]
impl Read for Endless {
    /// @param buf: filled whole.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Zeros => buf.fill(0),
            Self::Random => getrandom::fill(buf).map_err(io::Error::from)?,
        }
        Ok(buf.len())
    }
}

#[cfg(windows)]
impl Write for Endless {
    /// @param buf: thrown away.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
impl brush_core::openfiles::Stream for Endless {
    fn clone_box(&self) -> Box<dyn brush_core::openfiles::Stream> {
        Box::new(*self)
    }
}

#[cfg(windows)]
fn clone_std(handle: impl std::os::windows::io::AsHandle) -> Option<File> {
    handle.as_handle().try_clone_to_owned().ok().map(File::from)
}

#[cfg(unix)]
fn clone_std(fd: impl std::os::fd::AsFd) -> Option<File> {
    fd.as_fd().try_clone_to_owned().ok().map(File::from)
}

/// A builtin's arguments as text. The shell carries bytes that are not UTF-8
/// as stand-in characters; the builtins see U+FFFD in their place, as before
/// the shell carried them.
pub(crate) fn arg_texts(args: &[brush_core::commands::CommandArg]) -> Vec<String> {
    args.iter().map(|a| brush_core::rawbytes::into_lossy(a.to_string())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use brush_core::rawbytes::{decode, encode, into_lossy, lossy, redecode, restore};

    /// Bytes read into the shell come back out as the same bytes, and leave
    /// as text as `from_utf8_lossy` makes them: every one- and two-byte input,
    /// and every stand-in's own encoding, alone and between other bytes.
    #[test]
    fn bytes_round_trip_through_stand_ins() {
        let mut inputs: Vec<Vec<u8>> = (0..=255u8).map(|b| vec![b]).collect();
        inputs.extend((0..=0xFFFFu16).map(|w| w.to_be_bytes().to_vec()));
        for hi in [0xBA, 0xBB] {
            for lo in 0x80..=0xBF {
                inputs.push(vec![0xF4, 0x8F, hi, lo]);
                inputs.push(vec![b'a', 0xF4, 0x8F, hi, lo, 0x80, b'b']);
            }
        }
        inputs.push(b"\xe3\x80a".to_vec());
        for bytes in &inputs {
            let text = decode(bytes);
            assert_eq!(&*encode(&text), bytes.as_slice(), "{bytes:x?}");
            assert_eq!(decode(&encode(&text)), text, "{bytes:x?}");
            assert_eq!(lossy(&text), String::from_utf8_lossy(bytes), "{bytes:x?}");
            assert_eq!(into_lossy(text), String::from_utf8_lossy(bytes), "{bytes:x?}");
        }
        // Bytes built from shell text (as escape expansion builds them) hold
        // each stand-in's encoding, which means the byte it stands in for.
        for b in 0x80..=0xFFu8 {
            let text = decode(&[b]);
            assert_eq!(&*restore(text.as_bytes()), [b].as_slice(), "{b:x}");
            let built = [b"<".as_slice(), text.as_bytes(), b"\xff>".as_slice()].concat();
            assert_eq!(&*restore(&built), [b'<', b, 0xFF, b'>'].as_slice(), "{b:x}");
            assert_eq!(redecode(&built), decode(&[b'<', b, 0xFF, b'>']), "{b:x}");
        }
        // One stand-in per byte, not one U+FFFD per bad sequence.
        assert_eq!(decode(b"\xe3\x80a").chars().count(), 3);
        assert_eq!(decode(b"\xf4\x8f\xba\x80").chars().count(), 4);
        // Text that is UTF-8 and holds no stand-in is left as it is.
        assert_eq!(decode("é€x".as_bytes()), "é€x");
    }

    #[test]
    fn names_are_quoted_as_gnu_quotes_them() {
        for (name, want) in [
            ("f", "'f'"),
            ("a b", "'a b'"),
            ("a$b", "'a$b'"),
            ("say\"hi", "'say\"hi'"),
            ("it's", "\"it's\""),
            ("it's \"x\"", "'it'\\''s \"x\"'"),
            ("it's $x", "'it'\\''s $x'"),
        ] {
            assert_eq!(quote(name), want, "{name}");
        }
    }

    #[test]
    fn names_are_quoted_only_when_needed() {
        for (name, want) in [
            ("f", "f"),
            ("sub/f.txt", "sub/f.txt"),
            (r"sub\f.txt", r"sub\f.txt"),
            (r"C:\x\y.rs", r"C:\x\y.rs"),
            (r"a b\c", r"'a b\c'"),
            ("a b", "'a b'"),
            ("a$b", "'a$b'"),
            ("it's", "\"it's\""),
            ("~x", "'~x'"),
            ("x~", "x~"),
            ("", "''"),
            ("-n", "-n"),
        ] {
            assert_eq!(maybe_quote(name), want, "{name}");
        }
    }

    #[test]
    fn os_errors_use_posix_wording() {
        let e = io::Error::from_raw_os_error(2);
        assert_eq!(os_error_text(&e), "No such file or directory");
        // ERROR_ACCESS_DENIED on Windows, EACCES on Unix.
        let e = io::Error::from_raw_os_error(if cfg!(windows) { 5 } else { 13 });
        assert_eq!(os_error_text(&e), "Permission denied");
        let e = io::Error::from_raw_os_error(123);
        assert_eq!(os_error_text(&e), describe(&e));
        assert_eq!(os_error_text(&io::Error::other("custom")), "custom");
    }

    #[test]
    fn quotes_as_gnu_quote_does() {
        assert_eq!(gnu_quote(b"a'b"), "'a'b'");
        assert_eq!(gnu_quote(b"a\\b"), "'a\\\\b'");
        assert_eq!(gnu_quote(b"a\tb"), "'a\\tb'");
        assert_eq!(gnu_quote(b"a\x80"), "'a\\200'");
        assert_eq!(gnu_quote("é".as_bytes()), "'é'");
    }
}
