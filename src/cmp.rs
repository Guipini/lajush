//! `cmp`: compares two files byte by byte, as GNU diffutils' `cmp` does:
//! the first difference (`a b differ: byte N, line L`), every one (`-l`),
//! or only the status (`-s`). `-b` prints the differing bytes, `-n N`
//! compares at most N bytes, `-i SKIP` skips the first SKIP bytes of both.
//! Exit status: 0 same, 1 different, 2 trouble.

use std::io::Write;

use crate::builtin_io::BROKEN_PIPE_STATUS;
use crate::tool::{Io, broken_pipe, tool, unknown_option};

tool!(Cmp, "cmp", "compare two files byte by byte", run);

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    First,
    All,
    Silent,
}

/// Reports a usage error; returns its status.
/// @param io: the command's streams. @param message: what is wrong.
fn usage(io: &mut Io, message: &str) -> u8 {
    io.refuse(2, &format!("cmp: {message}\ncmp: Try 'cmp --help' for more information."))
}

/// Runs `cmp`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let mut mode = Mode::First;
    let mut print_bytes = false;
    let mut limit: Option<usize> = None;
    let mut skip = 0usize;
    let mut names = Vec::new();
    let mut i = 0;
    let mut options_end = false;
    while i < args.len() {
        let a = args[i];
        i += 1;
        if options_end || !a.starts_with('-') || a == "-" {
            names.push(a);
            continue;
        }
        let mut take = |inline: &str| -> Option<String> {
            if inline.is_empty() {
                i += 1;
                args.get(i - 1).map(|s| (*s).to_owned())
            } else {
                Some(inline.trim_start_matches('=').to_owned())
            }
        };
        match a {
            "--" => options_end = true,
            "-s" | "--quiet" | "--silent" => mode = Mode::Silent,
            "-l" | "--verbose" => mode = Mode::All,
            "-b" | "--print-bytes" => print_bytes = true,
            _ if a.starts_with("-n") || a.starts_with("--bytes") => {
                let v = take(a.strip_prefix("--bytes").or(a.strip_prefix("-n")).unwrap_or_default());
                match v.and_then(|v| v.parse().ok()) {
                    Some(n) => limit = Some(n),
                    None => return usage(io, "invalid --bytes value"),
                }
            }
            _ if a.starts_with("-i") || a.starts_with("--ignore-initial") => {
                let v = take(a.strip_prefix("--ignore-initial").or(a.strip_prefix("-i")).unwrap_or_default());
                match v.and_then(|v| v.split(':').next().and_then(|n| n.parse().ok())) {
                    Some(n) => skip = n,
                    None => return usage(io, "invalid --ignore-initial value"),
                }
            }
            _ if !a.starts_with("--") && a.len() > 2 && a[1..].chars().all(|c| "slb".contains(c)) => {
                if a.contains('s') {
                    mode = Mode::Silent;
                } else if a.contains('l') {
                    mode = Mode::All;
                }
                print_bytes |= a.contains('b');
            }
            _ => return usage(io, &unknown_option(a, "slb")),
        }
    }
    match names.len() {
        0 => return usage(io, "missing operand after 'cmp'"),
        1 => names.push("-"),
        2 => {}
        _ => return usage(io, &format!("extra operand '{}'", names[2])),
    }
    let mut data = Vec::with_capacity(2);
    for name in &names[..2] {
        match io.read_all(name) {
            Ok(bytes) => data.push(bytes),
            Err(e) => {
                if mode != Mode::Silent || e.kind() == std::io::ErrorKind::IsADirectory {
                    io.complain_io("cmp", name, &e);
                }
                return 2;
            }
        }
    }
    let cut = |b: &[u8]| -> Vec<u8> {
        let b = &b[skip.min(b.len())..];
        b[..limit.map_or(b.len(), |n| n.min(b.len()))].to_vec()
    };
    let (a, b) = (cut(&data[0]), cut(&data[1]));
    let (na, nb) = (names[0], names[1]);
    let common = a.len().min(b.len());
    let width = a.len().max(b.len()).to_string().len();
    let mut differ = false;
    let mut line = 1u64;
    for k in 0..common {
        if a[k] != b[k] {
            differ = true;
            match mode {
                Mode::Silent => return 1,
                Mode::First => {
                    let text = if print_bytes {
                        format!("{na} {nb} differ: byte {}, line {line} is {:3o} {} {:3o} {}\n", k + 1, a[k], show(a[k]), b[k], show(b[k]))
                    } else {
                        format!("{na} {nb} differ: byte {}, line {line}\n", k + 1)
                    };
                    return match io.out.write_all(text.as_bytes()) {
                        Err(e) if broken_pipe(&e) => BROKEN_PIPE_STATUS,
                        _ => 1,
                    };
                }
                Mode::All => {
                    let text = if print_bytes {
                        format!("{:>width$} {:3o} {:<4} {:3o} {}\n", k + 1, a[k], show(a[k]), b[k], show(b[k]))
                    } else {
                        format!("{:>width$} {:3o} {:3o}\n", k + 1, a[k], b[k])
                    };
                    if let Err(e) = io.out.write_all(text.as_bytes()) {
                        return if broken_pipe(&e) { BROKEN_PIPE_STATUS } else { 2 };
                    }
                }
            }
        }
        if a[k] == b'\n' {
            line += 1;
        }
    }
    if a.len() != b.len() {
        if mode != Mode::Silent {
            let (short, len) = if a.len() < b.len() { (na, a.len()) } else { (nb, b.len()) };
            let _ = io.out.flush();
            if len == 0 {
                io.complain("cmp", &format!("EOF on '{short}' which is empty"));
            } else if mode == Mode::All {
                io.complain("cmp", &format!("EOF on '{short}' after byte {len}"));
            } else {
                let short_bytes = if a.len() < b.len() { &a } else { &b };
                let lines = short_bytes.iter().filter(|&&c| c == b'\n').count();
                let line = if short_bytes.last() == Some(&b'\n') { lines } else { lines + 1 };
                io.complain("cmp", &format!("EOF on '{short}' after byte {len}, line {line}"));
            }
        }
        return 1;
    }
    u8::from(differ)
}

/// A byte as `cat -t` shows it.
fn show(b: u8) -> String {
    match b {
        0..=31 => format!("^{}", (b + 64) as char),
        127 => "^?".to_owned(),
        128..=255 => format!("M-{}", show(b - 128)),
        _ => (b as char).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::show;

    #[test]
    fn bytes_show_as_cat_t_does() {
        assert_eq!(show(b'n'), "n");
        assert_eq!(show(b'\n'), "^J");
        assert_eq!(show(0xff), "M-^?");
    }
}
