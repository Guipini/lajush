//! `strings`: prints the runs of printable characters at least `-n` long
//! (4 by default) in each file or stdin, one per line, as GNU binutils'
//! `strings -a` does. `-t d|o|x` puts each run's offset first; `-f` its file.

use std::io::{self, Write};

use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::tool::{Io, broken_pipe, tool, unknown_option};

tool!(Strings, "strings", "print the printable character runs in files", run);

struct Options {
    min: usize,
    radix: Option<char>,
    names: bool,
}

/// Runs `strings`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let mut o = Options { min: 4, radix: None, names: false };
    let mut files = Vec::new();
    let mut i = 0;
    let mut options_end = false;
    while i < args.len() {
        let a = args[i];
        i += 1;
        if options_end || a == "-" || !a.starts_with('-') {
            files.push(a);
            continue;
        }
        let value = |i: &mut usize, inline: &str| -> Option<String> {
            if inline.is_empty() {
                let v = args.get(*i).map(|s| (*s).to_owned());
                *i += 1;
                v
            } else {
                Some(inline.to_owned())
            }
        };
        let parsed = match a {
            "--" => {
                options_end = true;
                Ok(())
            }
            "-a" | "--all" | "--data" => Ok(()),
            "-f" | "--print-file-name" => {
                o.names = true;
                Ok(())
            }
            _ if a.starts_with("--bytes=") => set_min(&mut o, &a[8..]),
            _ if a.starts_with("-n") => match value(&mut i, &a[2..]) {
                Some(v) => set_min(&mut o, &v),
                None => Err("option requires an argument -- 'n'".to_owned()),
            },
            _ if a.starts_with("-t") => match value(&mut i, &a[2..]).as_deref() {
                Some(r @ ("d" | "o" | "x")) => {
                    o.radix = r.chars().next();
                    Ok(())
                }
                Some(r) => Err(format!("invalid radix: {r}")),
                None => Err("option requires an argument -- 't'".to_owned()),
            },
            _ if a.len() > 1 && a[1..].bytes().all(|b| b.is_ascii_digit()) => set_min(&mut o, &a[1..]),
            _ => Err(unknown_option(a, "")),
        };
        if let Err(message) = parsed {
            return io.refuse(1, &format!("strings: {message}"));
        }
    }
    if files.is_empty() {
        files.push("-");
    }
    let mut status = 0;
    for name in files {
        let bytes = match io.read_all(name) {
            Ok(b) => b,
            Err(e) => {
                io.complain("strings", &format!("'{name}': {}", os_error_text(&e)));
                status = 1;
                continue;
            }
        };
        let shown = if name == "-" { "{standard input}" } else { name };
        if let Err(e) = print_runs(&mut io.out, &bytes, &o, shown) {
            if broken_pipe(&e) {
                return BROKEN_PIPE_STATUS;
            }
            return 1;
        }
    }
    status
}

fn set_min(o: &mut Options, v: &str) -> Result<(), String> {
    match v.parse::<usize>() {
        Ok(n) if n > 0 => {
            o.min = n;
            Ok(())
        }
        _ => Err(format!("invalid minimum string length {v}")),
    }
}

/// Printable as binutils counts it: graphic ASCII, space and tab.
fn printable(b: u8) -> bool {
    b == b'\t' || (0x20..0x7f).contains(&b)
}

fn print_runs(out: &mut impl Write, bytes: &[u8], o: &Options, name: &str) -> io::Result<()> {
    let mut start = 0;
    while start < bytes.len() {
        if !printable(bytes[start]) {
            start += 1;
            continue;
        }
        let end = bytes[start..].iter().position(|&b| !printable(b)).map_or(bytes.len(), |n| start + n);
        if end - start >= o.min {
            if o.names {
                write!(out, "{name}: ")?;
            }
            match o.radix {
                Some('d') => write!(out, "{start:7} ")?,
                Some('o') => write!(out, "{start:7o} ")?,
                Some('x') => write!(out, "{start:7x} ")?,
                _ => {}
            }
            out.write_all(&bytes[start..end])?;
            out.write_all(b"\n")?;
        }
        start = end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Options, print_runs};

    fn runs(bytes: &[u8], min: usize, radix: Option<char>) -> String {
        let mut out = Vec::new();
        print_runs(&mut out, bytes, &Options { min, radix, names: false }, "f").unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn runs_at_least_the_minimum_are_printed() {
        let bin = b"\x00\x01hello world\x00\xffabc\x00longer string here\n";
        assert_eq!(runs(bin, 4, None), "hello world\nlonger string here\n");
        assert_eq!(runs(bin, 3, None), "hello world\nabc\nlonger string here\n");
        assert_eq!(runs(b"ab\0hello world\0x", 4, Some('d')), "      3 hello world\n");
    }
}
