//! `xxd`: a hex dump of a file or stdin, as vim's `xxd` prints it, and back
//! (`-r`). Options: `-p` (plain hex), `-i` (C array), `-u` (upper case),
//! `-c N` (bytes a line), `-g N` (bytes a group), `-l N` (stop after N),
//! `-s N` (start at offset N), `-r` (hex back to bytes; with `-p` plain hex).

use std::io::{self, Read, Write};

use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::tool::{Io, broken_pipe, tool};

tool!(Xxd, "xxd", "make a hex dump or turn one back into bytes", run);

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Dump,
    Plain,
    Include,
}

struct Options {
    mode: Mode,
    reverse: bool,
    upper: bool,
    cols: Option<usize>,
    group: Option<usize>,
    len: Option<u64>,
    seek: u64,
}

fn number(text: &str) -> Option<u64> {
    let t = text.trim_start_matches('+');
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else if t.len() > 1 && t.starts_with('0') {
        u64::from_str_radix(&t[1..], 8).ok()
    } else {
        t.parse().ok()
    }
}

/// Runs `xxd`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let mut o = Options { mode: Mode::Dump, reverse: false, upper: false, cols: None, group: None, len: None, seek: 0 };
    let mut files = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        i += 1;
        if !a.starts_with('-') || a == "-" {
            files.push(a);
            continue;
        }
        let name = a.trim_start_matches('-');
        let mut value = |inline: &str| -> Option<u64> {
            if inline.is_empty() {
                i += 1;
                args.get(i - 1).and_then(|v| number(v))
            } else {
                number(inline)
            }
        };
        let ok = match name {
            "p" | "ps" | "postscript" | "plain" => {
                o.mode = Mode::Plain;
                true
            }
            "i" | "include" => {
                o.mode = Mode::Include;
                true
            }
            "r" | "revert" => {
                o.reverse = true;
                true
            }
            "u" => {
                o.upper = true;
                true
            }
            "rp" | "pr" => {
                o.reverse = true;
                o.mode = Mode::Plain;
                true
            }
            _ => {
                let (key, inline) = name.split_at(1);
                let inline = inline.trim_start_matches('=');
                match key {
                    "c" => value(inline).map(|v| o.cols = Some(v as usize)).is_some(),
                    "g" => value(inline).map(|v| o.group = Some(v as usize)).is_some(),
                    "l" => value(inline).map(|v| o.len = Some(v)).is_some(),
                    "s" => value(inline).map(|v| o.seek = v).is_some(),
                    _ => false,
                }
            }
        };
        if !ok {
            return io.refuse(1, &format!("xxd: invalid option or value: {a}"));
        }
    }
    let input = files.first().copied().unwrap_or("-");
    let mut bytes = Vec::new();
    let read = io.open(input).and_then(|mut r| r.read_to_end(&mut bytes));
    if let Err(e) = read {
        io.complain("xxd", &format!("{input}: {}", os_error_text(&e)));
        return 2;
    }
    let name = if input == "-" { None } else { Some(input) };
    let result = if o.reverse { unhex(&mut io.out, &bytes, o.mode) } else { dump(&mut io.out, &bytes, &o, name) };
    match result {
        Ok(()) => 0,
        Err(e) if broken_pipe(&e) => BROKEN_PIPE_STATUS,
        Err(e) => {
            io.complain("xxd", &os_error_text(&e));
            1
        }
    }
}

fn dump(out: &mut impl Write, bytes: &[u8], o: &Options, name: Option<&str>) -> io::Result<()> {
    let start = usize::try_from(o.seek).unwrap_or(usize::MAX).min(bytes.len());
    let end = o.len.map_or(bytes.len(), |n| start.saturating_add(usize::try_from(n).unwrap_or(usize::MAX)).min(bytes.len()));
    let data = &bytes[start..end];
    let hex = |b: u8| if o.upper { format!("{b:02X}") } else { format!("{b:02x}") };
    match o.mode {
        Mode::Plain => {
            let cols = o.cols.unwrap_or(30).max(1);
            for chunk in data.chunks(cols) {
                let line: String = chunk.iter().map(|&b| hex(b)).collect();
                writeln!(out, "{line}")?;
            }
        }
        Mode::Include => {
            let cols = o.cols.unwrap_or(12).max(1);
            let var: Option<String> = name.map(|n| n.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect());
            if let Some(var) = &var {
                writeln!(out, "unsigned char {var}[] = {{")?;
            }
            let lines: Vec<String> = data
                .chunks(cols)
                .map(|c| format!("  {}", c.iter().map(|&b| format!("0x{}", hex(b))).collect::<Vec<_>>().join(", ")))
                .collect();
            if !lines.is_empty() {
                writeln!(out, "{}", lines.join(",\n"))?;
            }
            if let Some(var) = &var {
                writeln!(out, "}};\nunsigned int {var}_len = {};", data.len())?;
            }
        }
        Mode::Dump => {
            let cols = o.cols.unwrap_or(16).max(1);
            let group = o.group.unwrap_or(2);
            // The hex column is as wide as a full line's.
            let groups_full = if group == 0 { 1 } else { cols.div_ceil(group) };
            let width = cols * 2 + if group == 0 { 0 } else { groups_full - 1 };
            for (n, chunk) in data.chunks(cols).enumerate() {
                let offset = start + n * cols;
                let mut hexes = String::new();
                for (j, &b) in chunk.iter().enumerate() {
                    if group != 0 && j > 0 && j % group == 0 {
                        hexes.push(' ');
                    }
                    hexes.push_str(&hex(b));
                }
                let text: String = chunk.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' }).collect();
                writeln!(out, "{offset:08x}: {hexes:<width$}  {text}")?;
            }
        }
    }
    Ok(())
}

/// Turns hex back into bytes: plain hex (every pair of hex digits), or a
/// dump (the hex column after each `offset:`).
fn unhex(out: &mut impl Write, text: &[u8], mode: Mode) -> io::Result<()> {
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut bytes = Vec::new();
    let take = |part: &[u8], bytes: &mut Vec<u8>| {
        let mut high: Option<u8> = None;
        for &c in part {
            if let Some(d) = digit(c) {
                match high.take() {
                    Some(h) => bytes.push(h << 4 | d),
                    None => high = Some(d),
                }
            }
        }
    };
    if mode == Mode::Plain {
        take(text, &mut bytes);
    } else {
        for line in text.split(|&b| b == b'\n') {
            let Some(colon) = line.iter().position(|&b| b == b':') else { continue };
            let rest = &line[colon + 1..];
            // The hex column ends at the first double space.
            let end = rest.windows(2).skip(1).position(|w| w == b"  ").map_or(rest.len(), |p| p + 1);
            take(&rest[..end], &mut bytes);
        }
    }
    out.write_all(&bytes)
}

#[cfg(test)]
mod tests {
    use super::{Mode, Options, dump, unhex};

    fn opts(mode: Mode) -> Options {
        Options { mode, reverse: false, upper: false, cols: None, group: None, len: None, seek: 0 }
    }

    fn show(bytes: &[u8], o: &Options) -> String {
        let mut out = Vec::new();
        dump(&mut out, bytes, o, Some("hex.txt")).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn dumps_as_xxd_does() {
        assert_eq!(show(b"hello\n", &opts(Mode::Dump)), "00000000: 6865 6c6c 6f0a                           hello.\n");
        assert_eq!(
            show(b"hello\n", &Options { cols: Some(4), ..opts(Mode::Dump) }),
            "00000000: 6865 6c6c  hell\n00000004: 6f0a       o.\n"
        );
        assert_eq!(
            show(b"hello\n", &Options { group: Some(1), ..opts(Mode::Dump) }),
            "00000000: 68 65 6c 6c 6f 0a                                hello.\n"
        );
        assert_eq!(show(b"hello\n", &Options { seek: 2, ..opts(Mode::Dump) }), "00000002: 6c6c 6f0a                                llo.\n");
        assert_eq!(show(b"hello", &opts(Mode::Plain)), "68656c6c6f\n");
        assert_eq!(
            show(b"hello\n", &opts(Mode::Include)),
            "unsigned char hex_txt[] = {\n  0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x0a\n};\nunsigned int hex_txt_len = 6;\n"
        );
    }

    #[test]
    fn hex_turns_back_into_bytes() {
        let mut out = Vec::new();
        unhex(&mut out, b"68656c6c6f0a", Mode::Plain).unwrap();
        assert_eq!(out, b"hello\n");
        out.clear();
        unhex(&mut out, b"00000000: 6865 6c6c 6f0a                           hello.\n", Mode::Dump).unwrap();
        assert_eq!(out, b"hello\n");
    }
}
