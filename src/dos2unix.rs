//! `dos2unix`, `unix2dos`: line ends changed in place (each file named) or
//! from standard input to standard output, as the dos2unix package does.
//! A file with a NUL byte is binary and skipped, as there. Options: `-q`
//! (no messages), `-k`/`-n` are not taken.

use std::io::Write;

use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::tool::{Io, broken_pipe, tool};

tool!(Dos2unix, "dos2unix", "convert line ends to Unix (LF)", run_dos2unix);
tool!(Unix2dos, "unix2dos", "convert line ends to DOS (CRLF)", run_unix2dos);

fn run_dos2unix(io: &mut Io, args: &[&str]) -> u8 {
    run(io, args, "dos2unix", false)
}

fn run_unix2dos(io: &mut Io, args: &[&str]) -> u8 {
    run(io, args, "unix2dos", true)
}

/// `data` with each CRLF as LF (`to_dos` false), or each lone LF as CRLF.
pub(crate) fn convert(data: &[u8], to_dos: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + if to_dos { data.len() / 16 } else { 0 });
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        if to_dos && b == b'\n' && (i == 0 || data[i - 1] != b'\r') {
            out.push(b'\r');
        }
        if !to_dos && b == b'\r' && data.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        out.push(b);
        i += 1;
    }
    out
}

/// Runs `dos2unix` or `unix2dos`; returns the status.
/// @param io: the command's streams. @param args: the command line. @param tool: the name it runs by. @param to_dos: whether lines get a CR.
fn run(io: &mut Io, args: &[&str], tool: &str, to_dos: bool) -> u8 {
    let mut quiet = false;
    let mut files = Vec::new();
    for &a in args {
        match a {
            "-q" | "--quiet" => quiet = true,
            _ if a.starts_with('-') && a != "-" => {
                return io.refuse(2, &format!("{tool}: option '{a}' is not supported"));
            }
            _ => files.push(a),
        }
    }
    if files.is_empty() || files == ["-"] {
        let data = match io.read_all("-") {
            Ok(d) => d,
            Err(e) => {
                io.complain(tool, &format!("cannot read standard input: {}", os_error_text(&e)));
                return 1;
            }
        };
        return match io.out.write_all(&convert(&data, to_dos)) {
            Ok(()) => 0,
            Err(e) if broken_pipe(&e) => BROKEN_PIPE_STATUS,
            Err(e) => {
                io.complain(tool, &format!("write error: {}", os_error_text(&e)));
                1
            }
        };
    }
    let format = if to_dos { "DOS" } else { "Unix" };
    let mut status = 0;
    for name in files {
        let path = io.path(name);
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(e) => {
                io.complain(tool, &format!("{}: {name}", os_error_text(&e)));
                status = 2;
                continue;
            }
        };
        if data.contains(&0) {
            if !quiet {
                let at = data.iter().position(|&b| b == 0).unwrap_or(0);
                io.complain(tool, &format!("Binary symbol 0x00 found at position {at} in file {name}"));
                io.complain(tool, &format!("Skipping binary file {name}"));
            }
            status = 2;
            continue;
        }
        if !quiet {
            io.complain(tool, &format!("converting file {name} to {format} format..."));
        }
        if let Err(e) = std::fs::write(&path, convert(&data, to_dos)) {
            io.complain(tool, &format!("Failed to write {name}: {}", os_error_text(&e)));
            status = 2;
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::convert;

    #[test]
    fn line_ends_change_both_ways() {
        assert_eq!(convert(b"a\r\nb\r\nc\r", false), b"a\nb\nc\r");
        assert_eq!(convert(b"a\nb\r\nc", true), b"a\r\nb\r\nc");
    }
}
