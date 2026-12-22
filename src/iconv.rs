//! `iconv -f FROM -t TO [FILE...]`: text converted between encodings
//! in-process. The WHATWG encodings come from encoding_rs (so `latin1` reads
//! as windows-1252, as browsers read it); UTF-16 and UTF-32 (with `LE`/`BE`)
//! and ASCII are done here. A character the target cannot hold stops the
//! conversion with GNU libiconv's message (`FILE:LINE:COLUMN: cannot
//! convert`) unless `-c` or `//IGNORE` drops it; `//TRANSLIT` puts `?` in
//! its place. `-l` lists the names taken. Status: 0, or 1 on an error.

use std::io::Write;

use crate::tool::{Io, tool, unknown_option};

tool!(Iconv, "iconv", "convert text between encodings", run);

/// An encoding by name.
#[derive(Clone, Copy)]
enum Charset {
    Utf8,
    Ascii,
    Utf16 { big: bool, bom: bool },
    Utf32 { big: bool, bom: bool },
    Web(&'static encoding_rs::Encoding),
}

fn charset(name: &str) -> Option<Charset> {
    let n = name.to_ascii_lowercase().replace('_', "-");
    Some(match n.as_str() {
        "utf-8" | "utf8" => Charset::Utf8,
        "ascii" | "us-ascii" | "ansi-x3.4-1968" | "646" => Charset::Ascii,
        "utf-16" | "utf16" => Charset::Utf16 { big: false, bom: true },
        "utf-16le" | "utf16le" => Charset::Utf16 { big: false, bom: false },
        "utf-16be" | "utf16be" => Charset::Utf16 { big: true, bom: false },
        "utf-32" | "utf32" => Charset::Utf32 { big: false, bom: true },
        "utf-32le" | "utf32le" => Charset::Utf32 { big: false, bom: false },
        "utf-32be" | "utf32be" => Charset::Utf32 { big: true, bom: false },
        _ => Charset::Web(encoding_rs::Encoding::for_label(n.as_bytes())?),
    })
}

/// `data` as characters; `Err(offset)` at the first byte that is not one.
fn decode(from: Charset, data: &[u8]) -> Result<String, usize> {
    match from {
        Charset::Utf8 => std::str::from_utf8(data).map(str::to_owned).map_err(|e| e.valid_up_to()),
        Charset::Ascii => data.iter().position(|b| !b.is_ascii()).map_or_else(|| Ok(String::from_utf8_lossy(data).into_owned()), Err),
        Charset::Utf16 { big, bom } => {
            let (big, body) = match data {
                [0xff, 0xfe, rest @ ..] if bom => (false, rest),
                [0xfe, 0xff, rest @ ..] if bom => (true, rest),
                _ => (big, data),
            };
            if body.len() % 2 != 0 {
                return Err(data.len() - 1);
            }
            let unit = |c: &[u8; 2]| if big { u16::from_be_bytes(*c) } else { u16::from_le_bytes(*c) };
            let units: Vec<u16> = body.as_chunks::<2>().0.iter().map(unit).collect();
            String::from_utf16(&units).map_err(|_| 0)
        }
        Charset::Utf32 { big, bom } => {
            let (big, body) = match data {
                [0xff, 0xfe, 0, 0, rest @ ..] if bom => (false, rest),
                [0, 0, 0xfe, 0xff, rest @ ..] if bom => (true, rest),
                _ => (big, data),
            };
            let mut text = String::new();
            for (i, c) in body.chunks(4).enumerate() {
                let bytes: [u8; 4] = c.try_into().map_err(|_| i * 4)?;
                let n = if big { u32::from_be_bytes(bytes) } else { u32::from_le_bytes(bytes) };
                text.push(char::from_u32(n).ok_or(i * 4)?);
            }
            Ok(text)
        }
        Charset::Web(e) => {
            let (text, had_errors) = e.decode_without_bom_handling(data);
            if had_errors {
                // Where: the longest prefix that decodes cleanly.
                let bad = (0..=data.len()).rev().find(|&n| !e.decode_without_bom_handling(&data[..n]).1).unwrap_or(0);
                return Err(bad);
            }
            Ok(text.into_owned())
        }
    }
}

/// `c` in `to`; `None` when `to` cannot hold it.
fn encode_char(to: Charset, c: char, out: &mut Vec<u8>) -> bool {
    match to {
        Charset::Utf8 => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        Charset::Ascii if c.is_ascii() => out.push(c as u8),
        Charset::Ascii => return false,
        Charset::Utf16 { big, .. } => {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.extend_from_slice(&if big { unit.to_be_bytes() } else { unit.to_le_bytes() });
            }
        }
        Charset::Utf32 { big, .. } => out.extend_from_slice(&if big { u32::from(c).to_be_bytes() } else { u32::from(c).to_le_bytes() }),
        Charset::Web(e) => {
            let mut buffer = [0; 4];
            let (bytes, _, unmappable) = e.encode(c.encode_utf8(&mut buffer));
            if unmappable {
                return false;
            }
            out.extend_from_slice(&bytes);
        }
    }
    true
}

/// How an unconvertible character is handled.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Miss {
    Stop,
    Drop,
    Question,
}

/// A target name and its `//TRANSLIT`, `//IGNORE` suffixes.
fn target(name: &str, omit: bool) -> (String, Miss) {
    let mut parts = name.split("//");
    let base = parts.next().unwrap_or_default().to_owned();
    let mut miss = if omit { Miss::Drop } else { Miss::Stop };
    for p in parts {
        match p.to_ascii_uppercase().as_str() {
            "IGNORE" => miss = Miss::Drop,
            "TRANSLIT" if miss == Miss::Stop => miss = Miss::Question,
            _ => {}
        }
    }
    (base, miss)
}

/// The line (from 1) and column (from 0) of byte `at` in `data`.
fn place(data: &[u8], at: usize) -> (usize, usize) {
    let before = &data[..at.min(data.len())];
    let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
    let column = before.iter().rposition(|&b| b == b'\n').map_or(before.len(), |n| before.len() - n - 1);
    (line, column)
}

/// Runs `iconv`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let (mut from, mut to, mut omit, mut files) = (None, None, false, Vec::new());
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        i += 1;
        let problem = match a {
            "-f" | "-t" => match args.get(i) {
                Some(v) => {
                    i += 1;
                    let slot = if a == "-f" { &mut from } else { &mut to };
                    *slot = Some((*v).to_owned());
                    None
                }
                None => Some(format!("option requires an argument -- '{}'", &a[1..])),
            },
            "-c" => {
                omit = true;
                None
            }
            "-s" | "--silent" => None,
            "-l" | "--list" => {
                let _ = writeln!(io.out, "ASCII UTF-8 UTF-16 UTF-16LE UTF-16BE UTF-32 UTF-32LE UTF-32BE");
                let _ = writeln!(io.out, "and WHATWG labels: LATIN1 WINDOWS-1252 SHIFT_JIS EUC-JP GBK GB18030 BIG5 EUC-KR ...");
                return 0;
            }
            _ => {
                if let Some(v) = a.strip_prefix("--from-code=").or_else(|| a.strip_prefix("-f")) {
                    from = Some(v.to_owned());
                    None
                } else if let Some(v) = a.strip_prefix("--to-code=").or_else(|| a.strip_prefix("-t")) {
                    to = Some(v.to_owned());
                    None
                } else if a.starts_with('-') && a != "-" {
                    Some(unknown_option(a, ""))
                } else {
                    files.push(a.to_owned());
                    None
                }
            }
        };
        if let Some(message) = problem {
            return io.refuse(1, &format!("iconv: {message}\nTry 'iconv --help' for more information."));
        }
    }
    let from_name = from.unwrap_or_else(|| "UTF-8".to_owned());
    let (to_name, miss) = target(&to.unwrap_or_else(|| "UTF-8".to_owned()), omit);
    let from_name = from_name.split("//").next().unwrap_or_default().to_owned();
    let (source, sink) = (charset(&from_name), charset(&to_name));
    let (Some(source), Some(sink)) = (source, sink) else {
        let message = match (source.is_none(), sink.is_none()) {
            (true, true) => format!("conversion from {from_name} to {to_name} unsupported"),
            (true, false) => format!("conversion from {from_name} unsupported"),
            _ => format!("conversion to {to_name} unsupported"),
        };
        io.complain("iconv", &message);
        let _ = writeln!(io.err, "iconv: try 'iconv -l' to get the list of supported encodings");
        return 1;
    };
    if files.is_empty() {
        files.push("-".to_owned());
    }
    let mut status = 0;
    for file in &files {
        let shown = if file == "-" { "(stdin)" } else { file.as_str() };
        let data = match io.read_all(file) {
            Ok(d) => d,
            Err(e) => {
                io.complain("iconv", &format!("{file}: {}", crate::builtin_io::os_error_text(&e)));
                status = 1;
                continue;
            }
        };
        let text = match decode(source, &data) {
            Ok(t) => t,
            Err(at) => {
                let (line, column) = place(&data, at);
                io.complain("iconv", &format!("{shown}:{line}:{column}: cannot convert"));
                status = 1;
                continue;
            }
        };
        let mut out = Vec::with_capacity(text.len());
        if let Charset::Utf16 { bom: true, .. } = sink {
            out.extend_from_slice(&[0xff, 0xfe]);
        }
        if let Charset::Utf32 { bom: true, .. } = sink {
            out.extend_from_slice(&[0xff, 0xfe, 0, 0]);
        }
        let mut stopped = None;
        for (at, c) in text.char_indices() {
            if !encode_char(sink, c, &mut out) {
                match miss {
                    Miss::Drop => status = 1,
                    Miss::Question => out.push(b'?'),
                    Miss::Stop => {
                        stopped = Some(at);
                        break;
                    }
                }
            }
        }
        let _ = io.out.write_all(&out);
        if let Some(at) = stopped {
            let _ = io.out.flush();
            // GNU's message starts on a line of its own.
            let (line, column) = place(text.as_bytes(), at);
            let _ = writeln!(io.err);
            io.complain("iconv", &format!("{shown}:{line}:{column}: cannot convert"));
            return 1;
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::{Charset, charset, decode, encode_char, place};

    #[test]
    fn names_and_round_trips() {
        assert!(charset("nothing").is_none());
        let latin = charset("latin1").unwrap();
        assert_eq!(decode(latin, b"caf\xe9").unwrap(), "café");
        let mut out = Vec::new();
        for c in "é".chars() {
            assert!(encode_char(Charset::Utf16 { big: false, bom: false }, c, &mut out));
        }
        assert_eq!(out, [0xe9, 0]);
        assert!(!encode_char(Charset::Ascii, 'é', &mut Vec::new()));
        assert_eq!(place(b"ab\ncaf", 6), (2, 3));
        assert_eq!(decode(Charset::Utf8, b"ab\xff"), Err(2));
    }
}
