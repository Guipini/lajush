//! `diff`: compares files line by line, as GNU diffutils' `diff` does: the
//! normal format (default), unified (`-u`, `-U N`) and context (`-c`,
//! `-C N`) formats, `-q` (only whether they differ), `-s` (say when they are
//! the same), `-r` over folders, `-N` (a missing file is empty), and the
//! comparisons `-i` (case), `-w` (all white space), `-b` (changes in white
//! space) and `--strip-trailing-cr`. The edit script is Myers' shortest one
//! (GNU's may slide a change by a line where several are equally short).
//! Exit status: 0 same, 1 different, 2 trouble.

use std::io::{self, Write};
use std::time::SystemTime;

use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::tool::{Io, broken_pipe, tool};

tool!(Diff, "diff", "compare files line by line", run);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Format {
    Normal,
    Unified(usize),
    Context(usize),
    Brief,
}

#[derive(Clone, Debug)]
struct Options {
    format: Format,
    ignore_case: bool,
    ignore_all_space: bool,
    ignore_space_change: bool,
    strip_cr: bool,
    recursive: bool,
    new_file: bool,
    text: bool,
    report_same: bool,
    /// The options as typed, for the `diff -r a b` lines of a folder compare.
    switches: Vec<String>,
}

/// A change: lines `a.0..a.1` of the first file become `b.0..b.1` of the
/// second (half-open, from 0).
#[derive(Clone, Copy, PartialEq, Debug)]
struct Change {
    a: (usize, usize),
    b: (usize, usize),
}

/// A file read as lines (without their newlines).
struct Lines<'a> {
    lines: Vec<&'a [u8]>,
    /// The last line has no newline.
    no_newline: bool,
}

fn split_lines(data: &[u8]) -> Lines<'_> {
    let mut lines: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    let no_newline = !data.is_empty() && data.last() != Some(&b'\n');
    if !no_newline {
        lines.pop();
    }
    Lines { lines, no_newline }
}

/// Reports a usage error; returns its status.
/// @param io: the command's streams. @param message: what is wrong.
fn usage(io: &mut Io, message: &str) -> u8 {
    io.refuse(2, &format!("diff: {message}\ndiff: Try 'diff --help' for more information."))
}

fn context_lines(value: &str) -> Option<usize> {
    value.parse().ok()
}

/// Runs `diff`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let mut o = Options {
        format: Format::Normal,
        ignore_case: false,
        ignore_all_space: false,
        ignore_space_change: false,
        strip_cr: false,
        recursive: false,
        new_file: false,
        text: false,
        report_same: false,
        switches: Vec::new(),
    };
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
            continue;
        }
        o.switches.push(a.to_owned());
        if let Some(long) = a.strip_prefix("--") {
            let (key, value) = match long.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (long, None),
            };
            match key {
                "brief" => o.format = Format::Brief,
                "unified" => match value.map_or(Some(3), context_lines) {
                    Some(n) => o.format = Format::Unified(n),
                    None => return usage(io, &format!("invalid context length '{}'", value.unwrap_or_default())),
                },
                "context" => match value.map_or(Some(3), context_lines) {
                    Some(n) => o.format = Format::Context(n),
                    None => return usage(io, &format!("invalid context length '{}'", value.unwrap_or_default())),
                },
                "ignore-case" => o.ignore_case = true,
                "ignore-all-space" => o.ignore_all_space = true,
                "ignore-space-change" => o.ignore_space_change = true,
                "strip-trailing-cr" => o.strip_cr = true,
                "recursive" => o.recursive = true,
                "new-file" => o.new_file = true,
                "text" => o.text = true,
                "report-identical-files" => o.report_same = true,
                "normal" => o.format = Format::Normal,
                "color" | "no-dereference" => {
                    if io.leave_to_system() {
                        return 2;
                    }
                }
                _ => return usage(io, &format!("unrecognized option '{a}'")),
            }
            continue;
        }
        let chars: Vec<char> = a[1..].chars().collect();
        let mut k = 0;
        while k < chars.len() {
            let c = chars[k];
            k += 1;
            match c {
                'q' => o.format = Format::Brief,
                'u' => o.format = Format::Unified(3),
                'c' => o.format = Format::Context(3),
                'i' => o.ignore_case = true,
                'w' => o.ignore_all_space = true,
                'b' => o.ignore_space_change = true,
                'r' => o.recursive = true,
                'N' => o.new_file = true,
                'a' => o.text = true,
                's' => o.report_same = true,
                'U' | 'C' => {
                    let rest: String = chars[k..].iter().collect();
                    let value = if rest.is_empty() {
                        i += 1;
                        args.get(i - 1).map(|s| (*s).to_owned())
                    } else {
                        Some(rest)
                    };
                    let Some(n) = value.as_deref().and_then(context_lines) else {
                        return usage(io, &format!("invalid context length '{}'", value.unwrap_or_default()));
                    };
                    o.format = if c == 'U' { Format::Unified(n) } else { Format::Context(n) };
                    break;
                }
                _ => return usage(io, &format!("invalid option -- '{c}'")),
            }
        }
    }
    match names.len() {
        0 => return usage(io, "missing operand after 'diff'"),
        1 => return usage(io, &format!("missing operand after '{}'", names[0])),
        2 => {}
        _ => return usage(io, &format!("extra operand '{}'", names[2])),
    }
    compare(io, &o, names[0], names[1], true)
}

/// Whether `name` (as the shell sees it) is a folder.
fn is_dir(io: &Io, name: &str) -> bool {
    name != "-" && io.path(name).is_dir()
}

/// Compares two operands, files or folders; returns the status.
fn compare(io: &mut Io, o: &Options, left: &str, right: &str, top: bool) -> u8 {
    let (ld, rd) = (is_dir(io, left), is_dir(io, right));
    match (ld, rd) {
        (true, true) => compare_dirs(io, o, left, right),
        (true, false) if top => {
            let inner = join(left, base_name(right));
            compare_files(io, o, &inner, right, false)
        }
        (false, true) if top => {
            let inner = join(right, base_name(left));
            compare_files(io, o, left, &inner, false)
        }
        (true, false) | (false, true) => {
            let text = if ld {
                format!("File {left} is a directory while file {right} is a regular file\n")
            } else {
                format!("File {left} is a regular file while file {right} is a directory\n")
            };
            write(io, text.as_bytes()).map_or(BROKEN_PIPE_STATUS, |()| 1)
        }
        (false, false) => compare_files(io, o, left, right, !top),
    }
}

fn base_name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

/// Writes to stdout; `Err` when it cannot be written (a closed pipe).
fn write(io: &mut Io, bytes: &[u8]) -> io::Result<()> {
    io.out.write_all(bytes)
}

fn compare_dirs(io: &mut Io, o: &Options, left: &str, right: &str) -> u8 {
    let list = |io: &Io, dir: &str| -> io::Result<Vec<String>> {
        let mut names: Vec<String> =
            std::fs::read_dir(io.path(dir))?.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        Ok(names)
    };
    let (ln, rn) = match (list(io, left), list(io, right)) {
        (Ok(l), Ok(r)) => (l, r),
        (Err(e), _) => {
            io.complain("diff", &format!("{left}: {}", os_error_text(&e)));
            return 2;
        }
        (_, Err(e)) => {
            io.complain("diff", &format!("{right}: {}", os_error_text(&e)));
            return 2;
        }
    };
    let mut all: Vec<&String> = ln.iter().chain(rn.iter()).collect();
    all.sort();
    all.dedup();
    let mut status = 0;
    for name in all {
        let (inl, inr) = (ln.contains(name), rn.contains(name));
        let (lp, rp) = (join(left, name), join(right, name));
        let one = if inl && inr {
            let (ld, rd) = (is_dir(io, &lp), is_dir(io, &rp));
            if ld && rd && !o.recursive {
                let text = format!("Common subdirectories: {lp} and {rp}\n");
                if write(io, text.as_bytes()).is_err() {
                    return BROKEN_PIPE_STATUS;
                }
                0
            } else {
                compare(io, o, &lp, &rp, false)
            }
        } else if o.new_file && !is_dir(io, if inl { &lp } else { &rp }) {
            compare_files(io, o, &lp, &rp, true)
        } else {
            let (dir, n) = if inl { (left, name) } else { (right, name) };
            let text = format!("Only in {}: {n}\n", dir.trim_end_matches('/'));
            if write(io, text.as_bytes()).is_err() {
                return BROKEN_PIPE_STATUS;
            }
            1
        };
        if one == BROKEN_PIPE_STATUS {
            return one;
        }
        status = status.max(one);
    }
    status
}

/// Reads an operand; a missing file under `-N` reads as empty (`None`).
fn read(io: &mut Io, o: &Options, name: &str) -> Result<Option<Vec<u8>>, u8> {
    match io.read_all(name) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if o.new_file && e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => {
            io.complain("diff", &format!("{name}: {}", os_error_text(&e)));
            Err(2)
        }
    }
}

fn compare_files(io: &mut Io, o: &Options, left: &str, right: &str, inner: bool) -> u8 {
    let a = match read(io, o, left) {
        Ok(a) => a,
        Err(status) => return status,
    };
    let b = match read(io, o, right) {
        Ok(b) => b,
        Err(status) => return status,
    };
    let (ab, bb) = (a.as_deref().unwrap_or_default(), b.as_deref().unwrap_or_default());
    let same_bytes = ab == bb;
    let binary = !o.text && (ab[..ab.len().min(4096)].contains(&0) || bb[..bb.len().min(4096)].contains(&0));
    let report_same = |io: &mut Io| -> u8 {
        if o.report_same {
            let text = format!("Files {left} and {right} are identical\n");
            if write(io, text.as_bytes()).is_err() {
                return BROKEN_PIPE_STATUS;
            }
        }
        0
    };
    if same_bytes {
        return report_same(io);
    }
    if binary {
        let text = format!("Binary files {left} and {right} differ\n");
        return if write(io, text.as_bytes()).is_err() { BROKEN_PIPE_STATUS } else { 1 };
    }
    let (la, lb) = (split_lines(ab), split_lines(bb));
    let changes = changes_between(&la, &lb, o);
    if changes.is_empty() {
        return report_same(io);
    }
    let mut text = Vec::new();
    if o.format == Format::Brief {
        text.extend_from_slice(format!("Files {left} and {right} differ\n").as_bytes());
    } else {
        // GNU names the pair inside a folder compare.
        if inner {
            text.extend_from_slice(format!("diff {} {left} {right}\n", o.switches.join(" ")).as_bytes());
        }
        let stamp = |io: &Io, name: &str, present: bool| -> String {
            let time = if present && name != "-" {
                std::fs::metadata(io.path(name)).and_then(|m| m.modified()).ok()
            } else if present {
                Some(SystemTime::now())
            } else {
                Some(SystemTime::UNIX_EPOCH)
            };
            format!("{name}\t{}", time_text(time))
        };
        match o.format {
            Format::Unified(_) => {
                text.extend_from_slice(format!("--- {}\n+++ {}\n", stamp(io, left, a.is_some()), stamp(io, right, b.is_some())).as_bytes());
            }
            Format::Context(_) => {
                text.extend_from_slice(format!("*** {}\n--- {}\n", stamp(io, left, a.is_some()), stamp(io, right, b.is_some())).as_bytes());
            }
            _ => {}
        }
        render(&mut text, o.format, &la, &lb, &changes);
    }
    match io.out.write_all(&text) {
        Ok(()) => 1,
        Err(e) if broken_pipe(&e) => BROKEN_PIPE_STATUS,
        Err(_) => 2,
    }
}

/// @param time: instant to format.
fn time_text(time: Option<SystemTime>) -> String {
    let Some(ts) = time.and_then(|t| jiff::Timestamp::try_from(t).ok()) else { return String::new() };
    ts.to_zoned(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M:%S.%N %z").to_string()
}

/// A line as compared under the options.
fn key(line: &[u8], o: &Options) -> Vec<u8> {
    let mut line = line;
    if o.strip_cr && line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    let mut out = Vec::with_capacity(line.len());
    if o.ignore_all_space {
        out.extend(line.iter().copied().filter(|b| !b.is_ascii_whitespace()));
    } else if o.ignore_space_change {
        let mut blank = false;
        for &b in line {
            if b.is_ascii_whitespace() {
                blank = true;
            } else {
                if blank && !out.is_empty() {
                    out.push(b' ');
                }
                blank = false;
                out.push(b);
            }
        }
    } else {
        out.extend_from_slice(line);
    }
    if o.ignore_case {
        out.make_ascii_lowercase();
    }
    out
}

/// The changes that turn `a` into `b`, in order.
/// The changes that turn `a` into `b`; none when they are the same.
fn changes_between(a: &Lines, b: &Lines, o: &Options) -> Vec<Change> {
    let changes = edit_script(&a.lines, &b.lines, o);
    if changes.is_empty() && a.no_newline != b.no_newline {
        // Only the final newline differs: the last line changes.
        return vec![Change { a: (a.lines.len() - 1, a.lines.len()), b: (b.lines.len() - 1, b.lines.len()) }];
    }
    changes
}

/// The unified-diff hunks (no `---` and `+++` lines) that turn `a` into
/// `b`, with `context` lines around each change; empty when they are the same.
pub(crate) fn unified_hunks(a: &[u8], b: &[u8], context: usize) -> Vec<u8> {
    let o = Options {
        format: Format::Unified(context),
        ignore_case: false,
        ignore_all_space: false,
        ignore_space_change: false,
        strip_cr: false,
        recursive: false,
        new_file: false,
        text: true,
        report_same: false,
        switches: Vec::new(),
    };
    let (la, lb) = (split_lines(a), split_lines(b));
    let mut out = Vec::new();
    render(&mut out, o.format, &la, &lb, &changes_between(&la, &lb, &o));
    out
}

fn edit_script(a: &[&[u8]], b: &[&[u8]], o: &Options) -> Vec<Change> {
    let mut ids = std::collections::HashMap::new();
    let mut id = |line: &[u8]| -> u32 {
        let next = u32::try_from(ids.len()).unwrap_or(u32::MAX);
        *ids.entry(key(line, o)).or_insert(next)
    };
    let a: Vec<u32> = a.iter().map(|l| id(l)).collect();
    let b: Vec<u32> = b.iter().map(|l| id(l)).collect();
    let matched = matches(&a, &b);
    let mut changes = Vec::new();
    let (mut x, mut y) = (0, 0);
    for (mx, my) in matched.into_iter().chain([(a.len(), b.len())]) {
        if mx > x || my > y {
            changes.push(Change { a: (x, mx), b: (y, my) });
        }
        x = mx + 1;
        y = my + 1;
    }
    changes
}

/// The pairs of equal lines on one shortest edit path (Myers 1986), after
/// the common start and end are taken off.
fn matches(a: &[u32], b: &[u32]) -> Vec<(usize, usize)> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..].iter().rev().zip(b[prefix..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (ma, mb) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    let mut out: Vec<(usize, usize)> = (0..prefix).map(|i| (i, i)).collect();
    out.extend(myers(ma, mb).into_iter().map(|(x, y)| (x + prefix, y + prefix)));
    out.extend((0..suffix).map(|i| (a.len() - suffix + i, b.len() - suffix + i)));
    out
}

/// The lines both have, by Myers' algorithm: a shortest edit script's. @param a: the old lines' numbers. @param b: the new lines'.
fn myers(a: &[u32], b: &[u32]) -> Vec<(usize, usize)> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    if n == 0 || m == 0 {
        return Vec::new();
    }
    let max = n + m;
    let offset = max as usize;
    let mut v = vec![0isize; 2 * offset + 2];
    // trace[d] holds v[-d..=d] after step d.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    for d in 0..=max {
        crate::stop::check();
        let mut k = -d;
        while k <= d {
            let idx = (k + offset as isize) as usize;
            let mut x = if k == -d || (k != d && v[idx - 1] < v[idx + 1]) { v[idx + 1] } else { v[idx - 1] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            k += 2;
            if x >= n && y >= m {
                found = Some(d);
            }
            if found.is_some() {
                break;
            }
        }
        let lo = (offset as isize - d) as usize;
        let hi = (offset as isize + d) as usize;
        trace.push(v[lo..=hi].to_vec());
        if found.is_some() {
            break;
        }
    }
    let Some(depth) = found else { return Vec::new() };
    let mut out = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (1..=depth).rev() {
        let prev = &trace[(d - 1) as usize];
        let at = |k: isize| prev[(k + d - 1) as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && at(k - 1) < at(k + 1)) { k + 1 } else { k - 1 };
        let prev_x = at(prev_k);
        let prev_y = prev_x - prev_k;
        let (start_x, start_y) = if prev_k == k + 1 { (prev_x, prev_x - prev_k + 1) } else { (prev_x + 1, prev_y) };
        while x > start_x && y > start_y {
            x -= 1;
            y -= 1;
            out.push((x as usize, y as usize));
        }
        x = prev_x;
        y = prev_y;
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        out.push((x as usize, y as usize));
    }
    out.reverse();
    out
}

/// A normal-format range: `N` or `N,M`, counting from 1.
fn normal_range(lo: usize, hi: usize) -> String {
    if hi - lo == 1 { format!("{}", lo + 1) } else { format!("{},{hi}", lo + 1) }
}

fn push_line(out: &mut Vec<u8>, prefix: &[u8], lines: &Lines, i: usize) {
    out.extend_from_slice(prefix);
    out.extend_from_slice(lines.lines[i]);
    out.push(b'\n');
    if lines.no_newline && i + 1 == lines.lines.len() {
        out.extend_from_slice(b"\\ No newline at end of file\n");
    }
}

fn render(out: &mut Vec<u8>, format: Format, a: &Lines, b: &Lines, changes: &[Change]) {
    match format {
        Format::Normal | Format::Brief => {
            for c in changes {
                let (dels, adds) = (c.a.1 > c.a.0, c.b.1 > c.b.0);
                let head = match (dels, adds) {
                    (true, true) => format!("{}c{}\n", normal_range(c.a.0, c.a.1), normal_range(c.b.0, c.b.1)),
                    (true, false) => format!("{}d{}\n", normal_range(c.a.0, c.a.1), c.b.0),
                    _ => format!("{}a{}\n", c.a.0, normal_range(c.b.0, c.b.1)),
                };
                out.extend_from_slice(head.as_bytes());
                for i in c.a.0..c.a.1 {
                    push_line(out, b"< ", a, i);
                }
                if dels && adds {
                    out.extend_from_slice(b"---\n");
                }
                for i in c.b.0..c.b.1 {
                    push_line(out, b"> ", b, i);
                }
            }
        }
        Format::Unified(ctx) | Format::Context(ctx) => {
            for group in hunks(changes, ctx) {
                let first = group[0];
                let last = group[group.len() - 1];
                let a_lo = first.a.0.saturating_sub(ctx);
                let a_hi = (last.a.1 + ctx).min(a.lines.len());
                let b_lo = first.b.0 - (first.a.0 - a_lo);
                let b_hi = last.b.1 + (a_hi - last.a.1);
                if let Format::Unified(_) = format {
                    let range = |lo: usize, hi: usize| match hi - lo {
                        0 => format!("{lo},0"),
                        1 => format!("{}", lo + 1),
                        len => format!("{},{len}", lo + 1),
                    };
                    out.extend_from_slice(format!("@@ -{} +{} @@\n", range(a_lo, a_hi), range(b_lo, b_hi)).as_bytes());
                    let mut pos = a_lo;
                    for c in group {
                        for i in pos..c.a.0 {
                            push_line(out, b" ", a, i);
                        }
                        for i in c.a.0..c.a.1 {
                            push_line(out, b"-", a, i);
                        }
                        for i in c.b.0..c.b.1 {
                            push_line(out, b"+", b, i);
                        }
                        pos = c.a.1;
                    }
                    for i in pos..a_hi {
                        push_line(out, b" ", a, i);
                    }
                } else {
                    let range = |lo: usize, hi: usize| match hi - lo {
                        0 => format!("{lo}"),
                        1 => format!("{}", lo + 1),
                        _ => format!("{},{hi}", lo + 1),
                    };
                    out.extend_from_slice(b"***************\n");
                    out.extend_from_slice(format!("*** {} ****\n", range(a_lo, a_hi)).as_bytes());
                    if group.iter().any(|c| c.a.1 > c.a.0) {
                        side(out, a, a_lo, a_hi, group, true);
                    }
                    out.extend_from_slice(format!("--- {} ----\n", range(b_lo, b_hi)).as_bytes());
                    if group.iter().any(|c| c.b.1 > c.b.0) {
                        side(out, b, b_lo, b_hi, group, false);
                    }
                }
            }
        }
    }
}

/// One side of a context-format hunk.
fn side(out: &mut Vec<u8>, lines: &Lines, lo: usize, hi: usize, group: &[Change], left: bool) {
    let mut i = lo;
    while i < hi {
        let hit = group.iter().find(|c| {
            let r = if left { c.a } else { c.b };
            i >= r.0 && i < r.1
        });
        let prefix: &[u8] = match hit {
            Some(c) if c.a.1 > c.a.0 && c.b.1 > c.b.0 => b"! ",
            Some(_) if left => b"- ",
            Some(_) => b"+ ",
            None => b"  ",
        };
        push_line(out, prefix, lines, i);
        i += 1;
    }
}

/// Changes grouped into hunks: two changes share one when the lines between
/// them are no more than twice the context.
fn hunks(changes: &[Change], ctx: usize) -> Vec<&[Change]> {
    let mut out = Vec::new();
    let mut start = 0;
    for i in 1..=changes.len() {
        if i == changes.len() || changes[i].a.0 - changes[i - 1].a.1 > 2 * ctx {
            out.push(&changes[start..i]);
            start = i;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Format, Options, edit_script, render, split_lines, unified_hunks};

    #[test]
    fn hunks_alone_with_their_context() {
        let (a, b) = (b"1\n2\n3\n4\n5\n6\n7\n", b"1\n2\n3\nfour\n5\n6\n7\n");
        assert_eq!(unified_hunks(a, b, 2), b"@@ -2,5 +2,5 @@\n 2\n 3\n-4\n+four\n 5\n 6\n");
        assert_eq!(unified_hunks(a, a, 2), b"");
        assert_eq!(unified_hunks(b"x\n", b"x", 0), b"@@ -1 +1 @@\n-x\n+x\n\\ No newline at end of file\n");
    }

    fn opts() -> Options {
        Options {
            format: Format::Normal,
            ignore_case: false,
            ignore_all_space: false,
            ignore_space_change: false,
            strip_cr: false,
            recursive: false,
            new_file: false,
            text: false,
            report_same: false,
            switches: Vec::new(),
        }
    }

    fn show(format: Format, a: &str, b: &str) -> String {
        let (la, lb) = (split_lines(a.as_bytes()), split_lines(b.as_bytes()));
        let changes = edit_script(&la.lines, &lb.lines, &opts());
        let mut out = Vec::new();
        render(&mut out, format, &la, &lb, &changes);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn formats_match_gnu_diff() {
        let (a, b) = ("one\ntwo\nthree\n", "one\n2\nthree\nfour\n");
        assert_eq!(show(Format::Normal, a, b), "2c2\n< two\n---\n> 2\n3a4\n> four\n");
        assert_eq!(show(Format::Unified(3), a, b), "@@ -1,3 +1,4 @@\n one\n-two\n+2\n three\n+four\n");
        assert_eq!(
            show(Format::Context(3), a, b),
            "***************\n*** 1,3 ****\n  one\n! two\n  three\n--- 1,4 ----\n  one\n! 2\n  three\n+ four\n"
        );
        assert_eq!(show(Format::Normal, "a\nb\nc\n", "a\nc\n"), "2d1\n< b\n");
        assert_eq!(show(Format::Normal, "a\n", "a\nb"), "1a2\n> b\n\\ No newline at end of file\n");
        assert_eq!(show(Format::Normal, "x\ny\n", ""), "1,2d0\n< x\n< y\n");
    }
}
