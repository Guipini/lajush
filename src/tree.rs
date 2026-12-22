//! `tree`: folders listed as a tree, as `tree` 2 (Steve Baker's)
//! lists them in a UTF-8 locale, instead of Windows' `tree.com`.
//!
//! Options: `-a` (hidden names too), `-d` (folders only), `-L LEVEL`, `-I
//! PATTERN` (names to leave out, `|` between globs), `-P PATTERN` (files to
//! keep), `-f` (full path), `-F` (`/` after folders), `-i` (no lines),
//! `--dirsfirst`, `--noreport`. Entries are sorted by name. Status: 0; 2
//! when a folder cannot be opened (`[error opening dir]`, as tree).

use std::io::Write;
use std::path::Path;

use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::fnmatch::fnmatch;
use crate::tool::{Io, broken_pipe, tool};

tool!(Tree, "tree", "list folders as a tree", run);

const USAGE: &str = "usage: tree [-adfiF] [-L level] [-P pattern] [-I pattern] [--dirsfirst] [--noreport] [<directory list>]";

#[derive(Default)]
struct Options {
    all: bool,
    dirs_only: bool,
    level: Option<usize>,
    ignore: Vec<String>,
    keep: Vec<String>,
    full: bool,
    classify: bool,
    no_indent: bool,
    dirs_first: bool,
    no_report: bool,
    roots: Vec<String>,
}

fn parse(args: &[&str]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        i += 1;
        let mut value = || {
            i += 1;
            args.get(i - 1).map(|s| (*s).to_owned()).ok_or_else(|| format!("Missing argument to {a} option."))
        };
        match a {
            "-a" => o.all = true,
            "-d" => o.dirs_only = true,
            "-L" => {
                let v = value()?;
                o.level = Some(v.parse().ok().filter(|&n| n > 0).ok_or("Invalid level, must be greater than 0.")?);
            }
            "-I" => o.ignore.extend(value()?.split('|').map(str::to_owned)),
            "-P" => o.keep.extend(value()?.split('|').map(str::to_owned)),
            "-f" => o.full = true,
            "-F" => o.classify = true,
            "-i" => o.no_indent = true,
            "--dirsfirst" => o.dirs_first = true,
            "--noreport" => o.no_report = true,
            "--" => {
                o.roots.extend(args[i..].iter().map(|s| (*s).to_owned()));
                break;
            }
            _ if a.starts_with('-') && a.len() > 1 => return Err(format!("Invalid argument `{a}'.")),
            _ => o.roots.push(a.to_owned()),
        }
    }
    Ok(o)
}

struct Counts {
    dirs: usize,
    files: usize,
}

struct Entry {
    name: String,
    dir: bool,
}

/// Whether `name` matches the shell glob `pattern`.
fn glob(pattern: &str, name: &str) -> bool {
    fnmatch(&pattern.chars().collect::<Vec<_>>(), &name.chars().collect::<Vec<_>>(), false)
}

/// The entries of `dir` to show, sorted.
fn entries(o: &Options, dir: &Path) -> std::io::Result<Vec<Entry>> {
    let mut list = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if !o.all && name.starts_with('.') {
            continue;
        }
        let is_dir = e.path().is_dir();
        if o.dirs_only && !is_dir {
            continue;
        }
        if o.ignore.iter().any(|p| glob(p, &name)) {
            continue;
        }
        if !is_dir && !o.keep.is_empty() && !o.keep.iter().any(|p| glob(p, &name)) {
            continue;
        }
        list.push(Entry { name, dir: is_dir });
    }
    list.sort_by(|a, b| {
        let first = if o.dirs_first { b.dir.cmp(&a.dir) } else { std::cmp::Ordering::Equal };
        first.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())).then_with(|| a.name.cmp(&b.name))
    });
    Ok(list)
}

/// Writes a folder's entries. @param o: the options. @param out: where to. @param dir: the folder. @param shown: its name as shown. @param lead: the prefix of each line.
/// @param depth: how deep it is. @param counts: counts what is written.
fn walk(o: &Options, out: &mut dyn Write, dir: &Path, shown: &str, lead: &str, depth: usize, counts: &mut Counts) -> std::io::Result<()> {
    if o.level.is_some_and(|l| depth > l) {
        return Ok(());
    }
    let Ok(list) = entries(o, dir) else {
        return Ok(());
    };
    let last_index = list.len().saturating_sub(1);
    for (k, e) in list.iter().enumerate() {
        crate::stop::check();
        let last = k == last_index;
        let branch = if o.no_indent {
            ""
        } else if last {
            "└── "
        } else {
            "├── "
        };
        let path = if shown.is_empty() { e.name.clone() } else { format!("{shown}/{}", e.name) };
        let label = if o.full { path.as_str() } else { e.name.as_str() };
        let mark = if o.classify && e.dir { "/" } else { "" };
        writeln!(out, "{lead}{branch}{label}{mark}")?;
        if e.dir {
            counts.dirs += 1;
            let next = if o.no_indent { String::new() } else { format!("{lead}{}", if last { "    " } else { "│   " }) };
            walk(o, out, &dir.join(&e.name), &path, &next, depth + 1, counts)?;
        } else {
            counts.files += 1;
        }
    }
    Ok(())
}

/// Runs `tree`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let mut o = match parse(args) {
        Ok(o) => o,
        Err(message) => {
            return io.refuse(2, &format!("tree: {message}\n{USAGE}"));
        }
    };
    if o.roots.is_empty() {
        o.roots.push(".".to_owned());
    }
    let mut counts = Counts { dirs: 0, files: 0 };
    let mut status = 0;
    let roots = std::mem::take(&mut o.roots);
    for root in &roots {
        let path = io.path(root);
        let written = match std::fs::read_dir(&path) {
            Ok(_) => {
                // tree 2 counts each root it lists, and marks it with -F too.
                counts.dirs += 1;
                let shown = if o.full { root.as_str() } else { "" };
                let mark = if o.classify { "/" } else { "" };
                writeln!(io.out, "{root}{mark}").and_then(|()| walk(&o, &mut io.out, &path, shown, "", 1, &mut counts))
            }
            Err(e) => {
                status = 2;
                let reason = if path.exists() { os_error_text(&e) } else { "error opening dir".to_owned() };
                writeln!(io.out, "{root}  [{reason}]")
            }
        };
        if let Err(e) = written {
            return if broken_pipe(&e) { BROKEN_PIPE_STATUS } else { 1 };
        }
    }
    if !o.no_report {
        let plural = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let report = if o.dirs_only {
            plural(counts.dirs, "directory", "directories")
        } else {
            format!("{}, {}", plural(counts.dirs, "directory", "directories"), plural(counts.files, "file", "files"))
        };
        let _ = writeln!(io.out, "\n{report}");
    }
    status
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn options_and_roots() {
        let o = parse(&["-a", "-L", "2", "-I", "target|*.o", "src"]).unwrap();
        assert!(o.all);
        assert_eq!((o.level, o.ignore, o.roots), (Some(2), vec!["target".to_owned(), "*.o".to_owned()], vec!["src".to_owned()]));
        assert!(parse(&["-L", "0"]).is_err());
    }
}
