//! `stat`: prints file information, as GNU coreutils' `stat` does in Git
//! Bash: the default report, `-t` (terse), `-c`/`--format` and `--printf`
//! formats with their `%` directives, `-L` to follow links. Windows has no
//! owner numbers or mode bits; they are given as Git Bash gives them (`0644`
//! for files, `0755` for folders and programs, owner and group from the
//! file's security descriptor).

use std::io::Write;
use std::time::SystemTime;

use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::ls::{Stat, device_numbers, exec_extension, stat_mode_string};
use crate::tool::{Io, broken_pipe, tool, unknown_option};

tool!(StatCmd, "stat", "display file status", run);

const DEFAULT: &str = "  File: %n%l\n  Size: %-10s\tBlocks: %-10b IO Block: %-6o %F\nDevice: %Hd,%Ld\tInode: %-11i  Links: %h\nAccess: (%04a/%10.10A)  Uid: (%5u/%8U)   Gid: (%5g/%8G)\nAccess: %x\nModify: %y\nChange: %z\n Birth: %w\n";
const TERSE: &str = "%n %s %b %f %u %g %D %i %h %t %T %X %Y %Z %W %o\n";

/// Runs `stat`; returns the status.
/// @param io: the command's streams. @param args: the command line.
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
            return io.refuse(1, &format!("stat: {}\nTry 'stat --help' for more information.", unknown_option(a, "Lt")));
        }
    }
    if names.is_empty() {
        io.complain("stat", "missing operand");
        let _ = writeln!(io.err, "Try 'stat --help' for more information.");
        return 1;
    }
    let (template, escapes) = format.unwrap_or_else(|| ((if terse { TERSE } else { DEFAULT }).to_owned(), false));
    if ["%m", "%C"].iter().any(|d| template.contains(d)) && io.leave_to_system() {
        return 1;
    }
    let tz = io.time_zone();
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
        let link = if info.is_symlink { std::fs::read_link(&path).ok().map(|to| to.to_string_lossy().into_owned()) } else { None };
        #[cfg(windows)]
        let link = link.map(|to| to.replace('\\', "/"));
        let file = Shown { name, link: link.as_deref(), stat: &info };
        let text = render(&template, escapes, &file, &tz);
        if let Err(e) = io.out.write_all(text.as_bytes()) {
            return if broken_pipe(&e) { BROKEN_PIPE_STATUS } else { 1 };
        }
    }
    status
}

/// A file as a format shows it: its name, where it links to, its information.
struct Shown<'a> {
    name: &'a str,
    link: Option<&'a str>,
    stat: &'a Stat,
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
    let z = ts.to_zoned(tz.clone());
    z.strftime("%Y-%m-%d %H:%M:%S.%N %z").to_string()
}

/// Seconds since 1970, with `digits` of the fraction when given.
/// @param t: instant to format. @param digits: digits after the point.
fn epoch(t: Option<SystemTime>, digits: Option<usize>) -> String {
    let nanos = t.and_then(|t| jiff::Timestamp::try_from(t).ok()).map_or(0, jiff::Timestamp::as_nanosecond);
    let (mut seconds, fraction) = (nanos.div_euclid(1_000_000_000), nanos.rem_euclid(1_000_000_000));
    let digits = digits.unwrap_or(0);
    if digits == 0 {
        return seconds.to_string();
    }
    let shown = digits.min(9);
    let unit = 10_i128.pow(9 - u32::try_from(shown).unwrap_or(9));
    let mut part = fraction / unit;
    let back = seconds < 0 && fraction != 0;
    if back {
        part = 1_000_000_000 / unit - part - i128::from(fraction % unit != 0);
        seconds += i128::from(part != 0);
    }
    let sign = if back && seconds == 0 { "-" } else { "" };
    format!("{sign}{seconds}.{part:0shown$}{}", "0".repeat(digits - shown))
}

/// Expands `%` directives, with GNU's flags, width and precision, and for `--printf` backslash escapes.
/// @param template: format text. @param escapes: whether backslash escapes count. @param file: the file. @param tz: time zone.
fn render(template: &str, escapes: bool, file: &Shown, tz: &jiff::tz::TimeZone) -> String {
    let (name, s) = (file.name, file.stat);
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
                'b' => out.push('\x08'),
                'e' => out.push('\x1b'),
                'f' => out.push('\x0c'),
                'v' => out.push('\x0b'),
                'x' if chars.get(i).is_some_and(char::is_ascii_hexdigit) => {
                    let mut v = 0;
                    for _ in 0..2 {
                        let Some(d) = chars.get(i).and_then(|d| d.to_digit(16)) else { break };
                        v = v * 16 + d;
                        i += 1;
                    }
                    out.push(char::from_u32(v).unwrap_or('?'));
                }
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
            precision = Some(chars[pstart..i].iter().collect::<String>().parse().unwrap_or(9));
        }
        let Some(&d) = chars.get(i) else {
            out.push('%');
            break;
        };
        i += 1;
        let part = match (d, chars.get(i)) {
            ('H' | 'L', Some(&which @ ('d' | 'r'))) => {
                i += 1;
                let (major, minor) = device_numbers(if which == 'd' { s.dev } else { s.rdev });
                Some(if d == 'H' { major } else { minor })
            }
            _ => None,
        };
        let (value, numeric) = match d {
            _ if part.is_some() => (part.unwrap_or(0).to_string(), true),
            '%' => ("%".to_owned(), false),
            'n' => (name.to_owned(), false),
            'l' => (file.link.map_or_else(String::new, |to| format!(" -> {to}")), false),
            'N' => {
                let quoted = crate::ls::quoteaf(name.as_bytes());
                (file.link.map_or_else(|| quoted.clone(), |to| format!("{quoted} -> {}", crate::ls::quoteaf(to.as_bytes()))), false)
            }
            's' => (s.size.to_string(), true),
            'b' => (s.blocks.to_string(), true),
            'B' => ("512".to_owned(), true),
            'o' => (if s.io_size == 0 { 4096 } else { s.io_size }.to_string(), true),
            'F' => (kind(s, s.size).to_owned(), false),
            'a' => (format!("{:o}", m & 0o7777), true),
            'A' => (stat_mode_string(s, m & 0o111 != 0), false),
            'f' => (format!("{m:x}"), false),
            'd' => (s.dev.to_string(), true),
            'D' => (format!("{:x}", s.dev), false),
            'r' => (s.rdev.to_string(), true),
            'R' => (format!("{:x}", s.rdev), false),
            'i' => (s.ino.to_string(), true),
            'h' => (s.nlink.to_string(), true),
            'u' => (s.owner_id.to_string(), true),
            'g' => (s.group_id.to_string(), true),
            'U' => (s.owner.clone().unwrap_or_else(|| "UNKNOWN".into()), false),
            'G' => (s.group.clone().unwrap_or_else(|| "UNKNOWN".into()), false),
            't' => (format!("{:x}", device_numbers(s.rdev).0), false),
            'T' => (format!("{:x}", device_numbers(s.rdev).1), false),
            'x' => (human_time(s.atime, tz), false),
            'y' => (human_time(s.mtime, tz), false),
            'z' => (human_time(s.ctime.or(s.mtime), tz), false),
            'w' => (human_time(s.btime, tz), false),
            'X' => (epoch(s.atime, precision), true),
            'Y' => (epoch(s.mtime, precision), true),
            'Z' => (epoch(s.ctime.or(s.mtime), precision), true),
            'W' => (epoch(s.btime, precision), true),
            _ => ("?".to_owned(), false),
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
    use super::{Shown, epoch};
    use crate::ls::Stat;

    #[test]
    fn directives_expand_with_widths() {
        let s = Stat { size: 14, blocks: 8, ..Stat::default() };
        let tz = jiff::tz::TimeZone::UTC;
        // @param template: the format. @param escapes: whether it has backslash escapes. @param name: the file. @param stat: its answer. @param tz: the time zone.
        let render = |template: &str, escapes: bool, name: &str, stat: &Stat, tz: &jiff::tz::TimeZone| {
            super::render(template, escapes, &Shown { name, link: None, stat }, tz)
        };
        assert_eq!(render("%s %n\n", false, "a.txt", &s, &tz), "14 a.txt\n");
        assert_eq!(render("%F|%a|%A\n", false, "a.txt", &s, &tz), "regular file|644|-rw-r--r--\n");
        assert_eq!(render("%-5s|%05s|%04a\n", false, "a.txt", &s, &tz), "14   |00014|0644\n");
        assert_eq!(render("%s|%n\\n", true, "a.txt", &s, &tz), "14|a.txt\n");
        let dir = Stat { is_dir: true, ..Stat::default() };
        assert_eq!(render("%F %a\n", false, "d1", &dir, &tz), "directory 755\n");
        assert_eq!(render("%b %N %q\\x41\\e", true, "a b", &s, &tz), "8 'a b' ?A\u{1b}");
        let link = Shown { name: "l", link: Some("a b"), stat: &s };
        assert_eq!(super::render("%N|%n%l", false, &link, &tz), "'l' -> 'a b'|l -> a b");
    }

    #[test]
    fn times_print_with_the_fraction_asked_for() {
        // @param nanos: since 1970.
        let at = |nanos| jiff::Timestamp::from_nanosecond(nanos).ok().map(std::time::SystemTime::from);
        assert_eq!(epoch(at(1_500_000_000), None), "1");
        assert_eq!(epoch(at(1_234_567_890), Some(3)), "1.234");
        assert_eq!(epoch(at(1_234_567_890), Some(12)), "1.234567890000");
        assert_eq!([epoch(at(-500_000_000), Some(1)), epoch(at(-1_250_000_000), Some(1))], ["-0.5", "-1.2"]);
    }
}
