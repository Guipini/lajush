//! `file`: names what each operand holds, in the words `file` (libmagic 5)
//! uses for the kinds agents meet: folders, empty files, text (ASCII, UTF-8,
//! UTF-16, with its line ends), scripts, and common binary formats (PNG,
//! JPEG, GIF, PDF, ZIP, gzip, PE and ELF programs). Anything else is
//! `data`. `-b` leaves the name out, `-i` gives a MIME type, `-L` follows
//! links.

use std::io::Write;
use std::path::Path;

use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::tool::{Io, broken_pipe, tool, unknown_option};

tool!(File, "file", "determine file type", run);

/// The most a type check reads.
const SAMPLE: usize = 1024 * 1024;

/// A line longer than this makes text "with very long lines".
const LONG_LINE: usize = 300;

/// Runs `file`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let (mut brief, mut mime, mut type_only, mut follow) = (false, false, false, false);
    let mut names = Vec::new();
    let mut options_end = false;
    for &a in args {
        if options_end || !a.starts_with('-') || a == "-" {
            names.push(a);
            continue;
        }
        match a {
            "--" => options_end = true,
            "--brief" => brief = true,
            "--mime" => mime = true,
            "--mime-type" => (mime, type_only) = (true, true),
            "--dereference" => follow = true,
            _ if !a.starts_with("--") && a[1..].chars().all(|c| "biLh".contains(c)) => {
                brief |= a.contains('b');
                mime |= a.contains('i');
                follow |= a.contains('L');
            }
            _ => {
                return io.refuse(1, &format!("file: {}", unknown_option(a, "biLh")));
            }
        }
    }
    if names.is_empty() {
        let _ = writeln!(
            io.err,
            "Usage: file [-bchikLlNnprsSvzZ0] [--apple] [--extension] [--mime-encoding]\n            [--mime-type] [-e <testname>] [-F <separator>]  [-f <namefile>]\n            [-m <magicfiles>] [-P <parameter=value>] [--exclude-quiet]\n            <file> ..."
        );
        return 1;
    }
    let widest = names.iter().map(|n| width(n)).max().unwrap_or(0);
    for name in names {
        let mut kind = if name == "-" {
            let mut bytes = Vec::new();
            let _ = std::io::Read::read_to_end(&mut std::io::Read::take(io.stdin(), SAMPLE as u64), &mut bytes);
            describe(&bytes, mime)
        } else {
            classify(&io.path(name), name, follow, mime)
        };
        if type_only && let Some(at) = kind.find("; charset=") {
            kind.truncate(at);
        }
        let line = if brief {
            kind
        } else {
            let gap = " ".repeat(widest - width(name));
            format!("{}:{gap} {kind}", if name == "-" { "/dev/stdin" } else { name })
        };
        if let Err(e) = writeln!(io.out, "{line}") {
            return if broken_pipe(&e) { BROKEN_PIPE_STATUS } else { 1 };
        }
    }
    0
}

/// The columns `name` takes on a line.
/// @param name: the name shown.
fn width(name: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(name)
}

/// What `file` says of a file.
/// @param path: where it is. @param name: as it was given. @param follow: whether to look through a link. @param mime: whether to give the MIME type.
fn classify(path: &Path, name: &str, follow: bool, mime: bool) -> String {
    let meta = if follow { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) };
    let meta = match meta {
        Ok(m) => m,
        Err(e) => return format!("cannot open `{name}' ({})", os_error_text(&e)),
    };
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path).map(|t| t.to_string_lossy().replace('\\', "/")).unwrap_or_default();
        return match (path.exists(), mime) {
            (true, true) => "inode/symlink; charset=binary".into(),
            (true, false) => format!("symbolic link to {target}"),
            (false, true) => "inode/symlink".into(),
            (false, false) => format!("broken symbolic link to {target}"),
        };
    }
    let bits = if mime { String::new() } else { mode_words(&meta) };
    if meta.is_dir() {
        return if mime { "inode/directory; charset=binary".into() } else { format!("{bits}directory") };
    }
    if let Some((words, mime_type)) = special(&meta) {
        return if mime { format!("inode/{mime_type}; charset=binary") } else { format!("{bits}{words}") };
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|f| std::io::Read::read_to_end(&mut std::io::Read::take(f, SAMPLE as u64), &mut bytes));
    if let Err(e) = read {
        return format!("cannot open `{name}' ({})", os_error_text(&e));
    }
    let kind = describe(&bytes, mime);
    match bits.strip_suffix(", ") {
        Some(words) if !bytes.is_empty() => format!("{words} , {kind}"),
        _ => bits + &kind,
    }
}

/// The set-ID and sticky bits in words, each followed by a comma.
/// @param meta: its metadata.
#[cfg(unix)]
fn mode_words(meta: &std::fs::Metadata) -> String {
    let mode = std::os::unix::fs::MetadataExt::mode(meta);
    [(0o4000, "setuid, "), (0o2000, "setgid, "), (0o1000, "sticky, ")]
        .iter()
        .filter(|(bit, _)| mode & bit != 0)
        .map(|(_, word)| *word)
        .collect()
}

/// Windows has no such bits.
/// @param _meta: its metadata.
#[cfg(windows)]
fn mode_words(_meta: &std::fs::Metadata) -> String {
    String::new()
}

/// A device, pipe or socket, which is named and not read: words and MIME type.
/// @param meta: its metadata.
#[cfg(unix)]
fn special(meta: &std::fs::Metadata) -> Option<(String, &'static str)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let kind = meta.file_type();
    let (major, minor) = crate::ls::device_numbers(meta.rdev());
    if kind.is_char_device() {
        Some((format!("character special ({major}/{minor})"), "chardevice"))
    } else if kind.is_block_device() {
        Some((format!("block special ({major}/{minor})"), "blockdevice"))
    } else if kind.is_fifo() {
        Some(("fifo (named pipe)".into(), "fifo"))
    } else if kind.is_socket() {
        Some(("socket".into(), "socket"))
    } else {
        None
    }
}

/// Windows has no such files in its folders.
/// @param _meta: its metadata.
#[cfg(windows)]
fn special(_meta: &std::fs::Metadata) -> Option<(String, &'static str)> {
    None
}

/// What `bytes` (the start of a file) hold.
fn describe(bytes: &[u8], mime: bool) -> String {
    if bytes.is_empty() {
        return if mime { "inode/x-empty; charset=binary".into() } else { "empty".into() };
    }
    if let Some((words, mime_type)) = binary(bytes) {
        return if mime { format!("{mime_type}; charset=binary") } else { words };
    }
    if let Some(text) = text(bytes, mime) {
        return text;
    }
    if mime { "application/octet-stream; charset=binary".into() } else { "data".into() }
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Binary formats known by their first bytes: words and MIME type.
fn binary(b: &[u8]) -> Option<(String, &'static str)> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        let mut words = "PNG image data".to_owned();
        if b.get(12..16) == Some(b"IHDR")
            && let (Some(w), Some(h), Some(&depth), Some(&color), Some(&interlace)) =
                (be32(b, 16), be32(b, 20), b.get(24), b.get(25), b.get(28))
        {
            let color = match color {
                0 => "grayscale",
                2 => "color RGB",
                3 => "colormap",
                4 => "gray+alpha",
                6 => "color RGBA",
                _ => "unknown",
            };
            let interlace = if interlace == 0 { "non-interlaced" } else { "interlaced" };
            words = format!("PNG image data, {w} x {h}, {depth}-bit/{color}, {interlace}");
        }
        return Some((words, "image/png"));
    }
    if b.starts_with(b"\xff\xd8\xff") {
        return Some(("JPEG image data".into(), "image/jpeg"));
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        let version = String::from_utf8_lossy(&b[3..6]).into_owned();
        let size = le16(b, 6).zip(le16(b, 8)).map(|(w, h)| format!(", {w} x {h}")).unwrap_or_default();
        return Some((format!("GIF image data, version {version}{size}"), "image/gif"));
    }
    if b.starts_with(b"%PDF-") {
        let version: String = b[5..].iter().take_while(|c| c.is_ascii_digit() || **c == b'.').map(|&c| c as char).collect();
        return Some((format!("PDF document, version {version}"), "application/pdf"));
    }
    if b.starts_with(b"PK\x03\x04") || b.starts_with(b"PK\x05\x06") {
        return Some(("Zip archive data".into(), "application/zip"));
    }
    if b.starts_with(b"\x1f\x8b") {
        return Some(("gzip compressed data".into(), "application/gzip"));
    }
    if b.starts_with(b"\x7fELF") {
        let bits = if b.get(4) == Some(&2) { "64-bit" } else { "32-bit" };
        let order = if b.get(5) == Some(&2) { "MSB" } else { "LSB" };
        return Some((format!("ELF {bits} {order} executable"), "application/x-executable"));
    }
    if b.starts_with(b"MZ") {
        return Some((pe(b).unwrap_or_else(|| "MS-DOS executable".into()), "application/vnd.microsoft.portable-executable"));
    }
    None
}

/// `PE32+ executable (console) x86-64, for MS Windows, 6 sections`.
fn pe(b: &[u8]) -> Option<String> {
    let at = le32(b, 0x3c)? as usize;
    if b.get(at..at + 4)? != b"PE\0\0" {
        return None;
    }
    let machine = match le16(b, at + 4)? {
        0x8664 => "x86-64",
        0x14c => "Intel i386",
        0xaa64 => "Aarch64",
        _ => "unknown",
    };
    let sections = le16(b, at + 6)?;
    let characteristics = le16(b, at + 22)?;
    let opt = at + 24;
    let plus = le16(b, opt)? == 0x20b;
    let subsystem = match le16(b, opt + 68)? {
        2 => "(GUI)",
        3 => "(console)",
        _ => "(native)",
    };
    let kind = if characteristics & 0x2000 != 0 { "executable (DLL)" } else { "executable" };
    let pe = if plus { "PE32+" } else { "PE32" };
    Some(format!("{pe} {kind} {subsystem} {machine}, for MS Windows, {sections} sections"))
}

/// Text in the words `file` uses, or `None` for bytes that are not text.
fn text(b: &[u8], mime: bool) -> Option<String> {
    if let Some(rest) = b.strip_prefix(b"\xff\xfe").or_else(|| b.strip_prefix(b"\xfe\xff")) {
        let little = b[0] == 0xff;
        let _ = rest;
        let order = if little { "little-endian" } else { "big-endian" };
        return Some(if mime {
            format!("text/plain; charset=utf-16{}", if little { "le" } else { "be" })
        } else {
            format!("Unicode text, UTF-16, {order} text")
        });
    }
    let (body, bom) = match b.strip_prefix(b"\xef\xbb\xbf") {
        Some(rest) => (rest, true),
        None => (b, false),
    };
    // A sample cut mid-character is still text.
    let valid = match std::str::from_utf8(body) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none() && b.len() >= SAMPLE,
    };
    let controls = body.iter().any(|&c| c < 0x20 && !matches!(c, b'\n' | b'\r' | b'\t' | 0x0c | 0x1b | 0x08));
    if !valid || controls {
        return None;
    }
    let ascii = !bom && body.is_ascii();
    if mime {
        return Some(format!("text/plain; charset={}", if ascii { "us-ascii" } else { "utf-8" }));
    }
    let encoding = if ascii {
        "ASCII text".to_owned()
    } else if bom {
        "Unicode text, UTF-8 (with BOM) text".to_owned()
    } else {
        "Unicode text, UTF-8 text".to_owned()
    };
    let script = script(body);
    let mut words = match script {
        Some(s) => format!("{s}, {}", encoding.replace(" text", " text executable")),
        None => encoding,
    };
    let crlf = body.windows(2).filter(|w| w == b"\r\n").count();
    let lf = body.iter().filter(|&&c| c == b'\n').count();
    let cr = body.iter().filter(|&&c| c == b'\r').count();
    let longest = body.split(|&c| c == b'\n').map(<[u8]>::len).max().unwrap_or(0);
    let mut extras = Vec::new();
    if longest > LONG_LINE {
        extras.push(format!("with very long lines ({longest})"));
    }
    if lf == 0 && cr == 0 {
        extras.push("with no line terminators".to_owned());
    } else if crlf > 0 && crlf == lf {
        extras.push("with CRLF line terminators".to_owned());
    } else if crlf > 0 {
        extras.push("with CRLF, LF line terminators".to_owned());
    } else if lf == 0 {
        extras.push("with CR line terminators".to_owned());
    }
    if !extras.is_empty() {
        words.push_str(", ");
        words.push_str(&extras.join(", "));
    }
    Some(words)
}

/// The kind of script a `#!` line names.
fn script(body: &[u8]) -> Option<String> {
    let first = body.strip_prefix(b"#!")?.split(|&c| c == b'\n').next()?;
    let line = String::from_utf8_lossy(first);
    let mut words = line.split_whitespace();
    let mut program = words.next()?.rsplit('/').next()?.to_owned();
    if program == "env" {
        program = words.next()?.to_owned();
    }
    Some(match program.as_str() {
        "sh" => "POSIX shell script".to_owned(),
        "bash" => "Bourne-Again shell script".to_owned(),
        "python" | "python3" => "Python script".to_owned(),
        "node" => "Node.js script".to_owned(),
        "perl" => "Perl script".to_owned(),
        other => format!("a {other} script"),
    })
}

#[cfg(test)]
mod tests {
    use super::describe;

    #[test]
    fn kinds_use_libmagic_words() {
        assert_eq!(describe(b"one\ntwo\n", false), "ASCII text");
        assert_eq!(describe(b"one\r\ntwo\r\n", false), "ASCII text, with CRLF line terminators");
        assert_eq!(describe("caf\u{e9}\n".as_bytes(), false), "Unicode text, UTF-8 text");
        assert_eq!(describe(b"no end", false), "ASCII text, with no line terminators");
        assert_eq!(describe(b"#!/bin/sh\necho\n", false), "POSIX shell script, ASCII text executable");
        assert_eq!(describe(b"\x00\x01\x02", false), "data");
        assert_eq!(describe(b"one\n", true), "text/plain; charset=us-ascii");
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00";
        assert_eq!(describe(png, false), "PNG image data, 1 x 1, 8-bit/color RGB, non-interlaced");
    }
}
