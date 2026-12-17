//! `stat`: prints file information, as GNU coreutils' `stat` does in Git
//! Bash: the default report, `-t` (terse), `-c`/`--format` and `--printf`
//! formats with their `%` directives, `-L` to follow links. Windows has no
//! owner numbers or mode bits; they are given as Git Bash gives them (`0644`
//! for files, `0755` for folders and programs, owner and group from the
//! file's security descriptor).

use std::io::Write;
use std::time::SystemTime;

use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::ls::{Stat, exec_extension, stat_mode_string};
use crate::tool::{Io, broken_pipe, tool};

tool!(StatCmd, "stat", "display file status", run);

const DEFAULT: &str = "  File: %N\n  Size: %-10s\tBlocks: %-10b IO Block: %-6o %F\nDevice: %Hd,%Ld\tInode: %-11i  Links: %h\nAccess: (%04a/%10.10A)  Uid: (%5u/%8U)   Gid: (%5g/%8G)\nAccess: %x\nModify: %y\nChange: %z\n Birth: %w\n";
const TERSE: &str = "%n %s %b %f %u %g %D %i %h %t %T %X %Y %Z %W %o\n";

fn run(io: &mut Io, args: &[&str]) -> u8 {
    let mut follow = false;
    let mut format: Option<(String, bool)> = None;
    let mut terse = false;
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
        if a == "--" {
            options_end = true;
        } else if let Some(v) = a.strip_prefix("--format=") {
            format = Some((format!("{v}\n"), false));
        } else if let Some(v) = a.strip_prefix("--printf=") {
            format = Some((v.to_owned(), true));
        } else if a == "--format" || a == "-c" || a == "--printf" {
            let Some(v) = args.get(i) else {
                io.complain("stat", &format!("option requires an argument -- '{}'", a.trim_start_matches('-')));
                return 1;
            };
            i += 1;
            format = Some(if a == "--printf" { ((*v).to_owned(), true) } else { (format!("{v}\n"), false) });
        } else if let Some(v) = a.strip_prefix("-c") {
            format = Some((format!("{v}\n"), false));
        } else if a == "--dereference" {
            follow = true;
        } else if a == "--terse" {
            terse = true;
        } else if !a.starts_with("--") && a[1..].chars().all(|c| "Lt".contains(c)) {
            follow |= a.contains('L');
            terse |= a.contains('t');
        } else {
            io.complain("stat", &format!("invalid option -- '{}'", a.trim_start_matches('-')));
            let _ = writeln!(io.err, "Try 'stat --help' for more information.");
            return 1;
        }
    }
    if names.is_empty() {
        io.complain("stat", "missing operand");
        let _ = writeln!(io.err, "Try 'stat --help' for more information.");
        return 1;
    }
    let (template, escapes) = format.unwrap_or_else(|| ((if terse { TERSE } else { DEFAULT }).to_owned(), false));
    let tz = jiff::tz::TimeZone::system();
    let mut status = 0;
    for name in names {
        let path = io.path(name);
        let info = match crate::ls::win::stat(&path, follow, true) {
            Ok(s) => s,
            Err(e) => {
                io.complain("stat", &format!("cannot stat '{name}': {}", os_error_text(&e)));
                status = 1;
                continue;
            }
        };
        let text = render(&template, escapes, name, &info, &tz);
        if let Err(e) = io.out.write_all(text.as_bytes()) {
            return if broken_pipe(&e) { BROKEN_PIPE_STATUS } else { 1 };
        }
    }
    status
}

/// The file's mode bits (see [`Stat::mode_bits`]).
fn mode(s: &Stat, name: &str) -> u32 {
    s.mode_bits(exec_extension(name.as_bytes()))
}

fn kind(s: &Stat, size: u64) -> &'static str {
    match s.mode.map(|m| m & 0o170_000) {
        Some(0o010_000) => return "fifo",
        Some(0o140_000) => return "socket",
        Some(0o020_000) => return "character special file",
        Some(0o060_000) => return "block special file",
        _ => {}
    }
    if s.is_symlink {
        "symbolic link"
    } else if s.is_dir {
        "directory"
    } else if size == 0 {
        "regular empty file"
    } else {
        "regular file"
    }
}

/// @param t: instant to format.
/// @param tz: time zone.
fn human_time(t: Option<SystemTime>, tz: &jiff::tz::TimeZone) -> String {
    let Some(ts) = t.and_then(|t| jiff::Timestamp::try_from(t).ok()) else { return "-".into() };
    let z = ts.to_zoned_datetime(tz.clone());
    z.strftime("%Y-%m-%d %H:%M:%S.%N %z").to_string()
}

fn epoch(t: Option<SystemTime>) -> String {
    t.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or_else(|| "0".into(), |d| d.as_secs().to_string())
}

/// Expands `%` directives (with GNU's `-`, `0`, width and precision) and,
/// for `--printf`, backslash escapes.
fn render(template: &str, escapes: bool, name: &str, s: &Stat, tz: &jiff::tz::TimeZone) -> String {
    let m = mode(s, name);
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if escapes && c == '\\' && i < chars.len() {
            let e = chars[i];
            i += 1;
            match e {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                'a' => out.push('\x07'),
                'r' => out.push('\r'),
                '0'..='7' => {
                    let mut v = e.to_digit(8).unwrap_or(0);
                    for _ in 0..2 {
                        match chars.get(i).and_then(|d| d.to_digit(8)) {
                            Some(d) => {
                                v = v * 8 + d;
                                i += 1;
                            }
                            None => break,
                        }
                    }
                    out.push(char::from_u32(v).unwrap_or('?'));
                }
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            continue;
        }
        if c != '%' || i >= chars.len() {
            out.push(c);
            continue;
        }
        let start = i;
        while i < chars.len() && "-0+ #'".contains(chars[i]) {
            i += 1;
        }
        let flags: String = chars[start..i].iter().collect();
        let wstart = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        let width: usize = chars[wstart..i].iter().collect::<String>().parse().unwrap_or(0);
        let mut precision = None;
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            let pstart = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            precision = chars[pstart..i].iter().collect::<String>().parse::<usize>().ok();
        }
        let Some(&d) = chars.get(i) else {
            out.push('%');
            break;
        };
        i += 1;
        // `%Hd`, `%Ld`: device major and minor.
        let d = if (d == 'H' || d == 'L') && chars.get(i) == Some(&'d') {
            i += 1;
            if d == 'H' { 'M' } else { 'm' }
        } else {
            d
        };
        let (value, numeric) = match d {
            '%' => ("%".to_owned(), false),
            'n' => (name.to_owned(), false),
            'N' => (format!("'{name}'"), false),
            's' => (s.size.to_string(), true),
            'b' => (s.size.div_ceil(512).to_string(), true),
            'B' => ("512".to_owned(), true),
            'o' => ("4096".to_owned(), true),
            'F' => (kind(s, s.size).to_owned(), false),
            'a' => (format!("{:o}", m & 0o7777), true),
            'A' => (stat_mode_string(s, m & 0o111 != 0), false),
            'f' => (format!("{m:x}"), false),
            'd' => (s.dev.to_string(), true),
            'D' => (format!("{:x}", s.dev), false),
            'M' => ((s.dev >> 32).to_string(), true),
            'm' => ((s.dev & 0xffff_ffff).to_string(), true),
            'i' => (s.ino.to_string(), true),
            'h' => (s.nlink.to_string(), true),
            'u' => (s.owner_id.to_string(), true),
            'g' => (s.group_id.to_string(), true),
            'U' => (s.owner.clone().unwrap_or_else(|| "UNKNOWN".into()), false),
            'G' => (s.group.clone().unwrap_or_else(|| "UNKNOWN".into()), false),
            't' | 'T' => ("0".to_owned(), false),
            'x' => (human_time(s.atime, tz), false),
            'y' => (human_time(s.mtime, tz), false),
            'z' => (human_time(s.ctime.or(s.mtime), tz), false),
            'w' => (human_time(s.btime, tz), false),
            'X' => (epoch(s.atime), true),
            'Y' => (epoch(s.mtime), true),
            'Z' => (epoch(s.ctime.or(s.mtime)), true),
            'W' => (epoch(s.btime), true),
            other => (format!("?{other}"), false),
        };
        let mut value = value;
        if let Some(p) = precision
            && !numeric
        {
            value = value.chars().take(p).collect();
        }
        let len = value.chars().count();
        if len < width {
            let pad = width - len;
            if flags.contains('-') {
                value.push_str(&" ".repeat(pad));
            } else if flags.contains('0') && numeric {
                value = format!("{}{value}", "0".repeat(pad));
            } else {
                value = format!("{}{value}", " ".repeat(pad));
            }
        }
        out.push_str(&value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::render;
    use crate::ls::Stat;

    #[test]
    fn directives_expand_with_widths() {
        let s = Stat { size: 14, ..Stat::default() };
        let tz = jiff::tz::TimeZone::UTC;
        assert_eq!(render("%s %n\n", false, "a.txt", &s, &tz), "14 a.txt\n");
        assert_eq!(render("%F|%a|%A\n", false, "a.txt", &s, &tz), "regular file|644|-rw-r--r--\n");
        assert_eq!(render("%-5s|%05s|%04a\n", false, "a.txt", &s, &tz), "14   |00014|0644\n");
        assert_eq!(render("%s|%n\\n", true, "a.txt", &s, &tz), "14|a.txt\n");
        let dir = Stat { is_dir: true, ..Stat::default() };
        assert_eq!(render("%F %a\n", false, "d1", &dir, &tz), "directory 755\n");
    }
}
