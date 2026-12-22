//! `fd`: finds files and folders by name, as fd 10 does: the pattern is a
//! regex (smart case) on each name, or on the whole path with `-p`; folders
//! print with a `/` after them; hidden files and those `.gitignore` (in a
//! git work tree), `.ignore` and `.fdignore` name are left out. Paths show
//! with `/`, as lajush shows paths, and in path order (fd's own order
//! varies from run to run).
//!
//! Options: `-H`, `-I`, `-u`, `-s`, `-i`, `-g`, `-F`, `-p`, `-a`, `-0`, `-1`,
//! `--max-results N`, `-d N`, `--min-depth N`, `--exact-depth N`,
//! `-t f|d|l|x|e`, `-e EXT`, `-E GLOB`, `-x CMD… [;]`, `-X CMD… [;]`, `-q`;
//! `-L`, `-c`, `-j`, `--strip-cwd-prefix` change nothing. Commands run in a
//! subshell, as `xargs` runs them.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::{OpenFile, OpenFiles};
use regex_automata::{Input, meta};

use crate::builtin_io::BROKEN_PIPE_STATUS;
use crate::fnmatch::fnmatch;
use crate::rg::{Rules, ignored, in_git_tree, read_rules};

/// The `fd` builtin.
pub struct Fd {
    args: Vec<CommandArg>,
}

impl ParseArgs for Fd {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - find files by name, as fd does\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

#[derive(Default, Debug)]
struct Options {
    pattern: Option<String>,
    paths: Vec<String>,
    hidden: bool,
    no_ignore: bool,
    case: Option<bool>,
    glob: bool,
    fixed: bool,
    full_path: bool,
    absolute: bool,
    print0: bool,
    max_results: Option<usize>,
    max_depth: Option<usize>,
    min_depth: Option<usize>,
    types: Vec<char>,
    extensions: Vec<String>,
    excludes: Vec<String>,
    exec: Option<(Vec<String>, bool)>,
    quiet: bool,
}

fn parse(args: &[String]) -> Result<Options, String> {
    // Short flags with no value may be bundled: `-HI` is `-H -I`.
    // Not past `--`, nor in the command `-x`/`-X` run.
    let mut expanded = Vec::with_capacity(args.len());
    let (mut in_command, mut after_dashes) = (false, false);
    for a in args {
        match a.as_str() {
            "-x" | "-X" | "--exec" | "--exec-batch" if !in_command && !after_dashes => in_command = true,
            ";" if in_command => in_command = false,
            "--" if !in_command => after_dashes = true,
            _ => {}
        }
        let options = !in_command && !after_dashes;
        let flags = a.strip_prefix('-').filter(|f| options && f.len() > 1 && !f.starts_with('-'));
        match flags {
            Some(f) if f.chars().all(|c| "HIusiFgpa0qL1".contains(c)) => expanded.extend(f.chars().map(|c| format!("-{c}"))),
            _ => expanded.push(a.clone()),
        }
    }
    let args = expanded.as_slice();
    let mut o = Options::default();
    let mut i = 0;
    let mut options_end = false;
    let number = |flag: &str, v: Option<&String>| -> Result<usize, String> {
        v.and_then(|v| v.parse().ok()).ok_or_else(|| format!("invalid value for '{flag}'"))
    };
    while i < args.len() {
        let a = args[i].as_str();
        i += 1;
        if options_end || !a.starts_with('-') || a == "-" {
            if o.pattern.is_none() {
                o.pattern = Some(a.to_owned());
            } else {
                o.paths.push(a.to_owned());
            }
            continue;
        }
        let (name, inline) = match a.split_once('=') {
            Some((k, v)) if a.starts_with("--") => (k, Some(v.to_owned())),
            _ => (a, None),
        };
        // A short option with its value attached (`-d1`, `-etxt`).
        let (name, inline) = if !name.starts_with("--") && name.len() > 2 && name.chars().nth(1).is_some_and(|c| "dteEcj".contains(c)) {
            (&name[..2], Some(name[2..].to_owned()))
        } else {
            (name, inline)
        };
        let value = |i: &mut usize| -> Option<String> {
            if inline.is_some() {
                return inline.clone();
            }
            *i += 1;
            args.get(*i - 1).cloned()
        };
        match name {
            "--" => options_end = true,
            "-H" | "--hidden" => o.hidden = true,
            "-I" | "--no-ignore" => o.no_ignore = true,
            "-u" | "--unrestricted" => (o.hidden, o.no_ignore) = (true, true),
            "-s" | "--case-sensitive" => o.case = Some(true),
            "-i" | "--ignore-case" => o.case = Some(false),
            "-g" | "--glob" => o.glob = true,
            "-F" | "--fixed-strings" => o.fixed = true,
            "-p" | "--full-path" => o.full_path = true,
            "-a" | "--absolute-path" => o.absolute = true,
            "-0" | "--print0" => o.print0 = true,
            "-1" => o.max_results = Some(1),
            "-q" | "--quiet" => o.quiet = true,
            "-L" | "--follow" | "--strip-cwd-prefix" | "--show-errors" | "--no-require-git" => {}
            "-c" | "--color" | "-j" | "--threads" => {
                let _ = value(&mut i);
            }
            "--max-results" => o.max_results = Some(number(name, value(&mut i).as_ref())?),
            "-d" | "--max-depth" => o.max_depth = Some(number(name, value(&mut i).as_ref())?),
            "--min-depth" => o.min_depth = Some(number(name, value(&mut i).as_ref())?),
            "--exact-depth" => {
                let n = number(name, value(&mut i).as_ref())?;
                (o.min_depth, o.max_depth) = (Some(n), Some(n));
            }
            "-t" | "--type" => {
                let t = value(&mut i).ok_or("a value is required for '--type'")?;
                let c = match t.as_str() {
                    "f" | "file" => 'f',
                    "d" | "dir" | "directory" => 'd',
                    "l" | "symlink" => 'l',
                    "x" | "executable" => 'x',
                    "e" | "empty" => 'e',
                    _ => return Err(format!("invalid value '{t}' for '--type <filetype>'")),
                };
                o.types.push(c);
            }
            "-e" | "--extension" => o.extensions.push(value(&mut i).ok_or("a value is required for '--extension'")?),
            "-E" | "--exclude" => o.excludes.push(value(&mut i).ok_or("a value is required for '--exclude'")?),
            "-x" | "--exec" | "-X" | "--exec-batch" => {
                let mut command = Vec::new();
                while i < args.len() && args[i] != ";" {
                    command.push(args[i].clone());
                    i += 1;
                }
                i += 1;
                if command.is_empty() {
                    return Err(format!("a value is required for '{name}'"));
                }
                o.exec = Some((command, name == "-X" || name == "--exec-batch"));
            }
            _ => return Err(format!("unexpected argument '{a}' found")),
        }
    }
    Ok(o)
}

/// What decides which entries are printed.
struct Search<'a> {
    o: &'a Options,
    re: Option<meta::Regex>,
    glob: Option<Vec<char>>,
    excludes: Vec<Vec<char>>,
}

impl Search<'_> {
    fn name_matches(&self, name: &str, full: &str) -> bool {
        let subject = if self.o.full_path { full } else { name };
        match (&self.re, &self.glob) {
            (Some(re), _) => re.is_match(Input::new(subject)),
            (None, Some(g)) => fnmatch(g, &subject.chars().collect::<Vec<_>>(), false),
            (None, None) => true,
        }
    }

    fn excluded(&self, name: &str, rel: &str) -> bool {
        let name: Vec<char> = name.chars().collect();
        let rel: Vec<char> = rel.chars().collect();
        self.excludes.iter().any(|g| fnmatch(g, &name, false) || fnmatch(g, &rel, false))
    }

    fn kind_matches(&self, path: &Path, name: &str, is_dir: bool, is_link: bool) -> bool {
        if !self.o.extensions.is_empty() {
            let lower = name.to_lowercase();
            if is_dir || !self.o.extensions.iter().any(|e| lower.ends_with(&format!(".{}", e.trim_start_matches('.').to_lowercase()))) {
                return false;
            }
        }
        if self.o.types.is_empty() {
            return true;
        }
        self.o.types.iter().any(|t| match t {
            'f' => !is_dir && !is_link,
            'd' => is_dir,
            'l' => is_link,
            'x' => !is_dir && crate::ls::exec_extension(name.as_bytes()),
            'e' => {
                if is_dir {
                    std::fs::read_dir(path).is_ok_and(|mut r| r.next().is_none())
                } else {
                    std::fs::metadata(path).is_ok_and(|m| m.len() == 0)
                }
            }
            _ => false,
        })
    }
}

/// One result: its path and how it is shown.
struct Found {
    path: PathBuf,
    shown: String,
    is_dir: bool,
}

/// Searches a folder and those below it. @param s: what is searched for. @param dir: the folder. @param shown: its name as shown. @param rel: its path from the start. @param depth: how deep it is.
/// @param stack: the ignore rules above it. @param git: whether it is in a git repository. @param out: gets what is found.
#[allow(clippy::too_many_arguments)]
fn walk(s: &Search, dir: &Path, shown: &str, rel: &str, depth: usize, stack: &mut Vec<Rules>, git: bool, out: &mut Vec<Found>) {
    let o = s.o;
    if o.max_results.is_some_and(|m| out.len() >= m) {
        return;
    }
    let pushed = if o.no_ignore {
        false
    } else if let Some(rules) = read_rules(dir, rel, git, ".fdignore") {
        stack.push(rules);
        true
    } else {
        false
    };
    let mut entries: Vec<(String, PathBuf, bool, bool)> = match std::fs::read_dir(dir) {
        Ok(read) => read
            .filter_map(Result::ok)
            .map(|e| {
                let t = e.file_type().ok();
                let is_link = t.is_some_and(|t| t.is_symlink());
                let is_dir = std::fs::metadata(e.path()).is_ok_and(|m| m.is_dir());
                (e.file_name().to_string_lossy().into_owned(), e.path(), is_dir, is_link)
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path, is_dir, is_link) in entries {
        crate::stop::check();
        if name == ".git" || (!o.hidden && name.starts_with('.')) {
            continue;
        }
        let child_rel = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        if ignored(stack, &child_rel, &name, is_dir) || s.excluded(&name, &child_rel) {
            continue;
        }
        let child_shown = if shown.is_empty() { name.clone() } else { format!("{}/{name}", shown.trim_end_matches('/')) };
        let deep_enough = o.min_depth.is_none_or(|m| depth >= m);
        let full = path.to_string_lossy().replace('\\', "/");
        if deep_enough && s.name_matches(&name, &full) && s.kind_matches(&path, &name, is_dir, is_link) {
            if o.max_results.is_some_and(|m| out.len() >= m) {
                break;
            }
            out.push(Found { path: path.clone(), shown: child_shown.clone(), is_dir });
        }
        if is_dir && !is_link && o.max_depth.is_none_or(|m| depth < m) {
            walk(s, &path, &child_shown, &child_rel, depth + 1, stack, git, out);
        }
    }
    if pushed {
        stack.pop();
    }
}

/// `{}` and its kin filled in from one path, as fd fills them.
fn fill(word: &str, path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    let parent = path.rsplit_once('/').map_or(".", |(p, _)| if p.is_empty() { "/" } else { p });
    let no_ext = |p: &str| -> String {
        let last = p.rsplit('/').next().unwrap_or(p);
        match last.rfind('.') {
            Some(dot) if dot > 0 => p[..p.len() - (last.len() - dot)].to_owned(),
            _ => p.to_owned(),
        }
    };
    word.replace("{/.}", &no_ext(base)).replace("{//}", parent).replace("{/}", base).replace("{.}", &no_ext(path)).replace("{}", path)
}

fn has_placeholder(words: &[String]) -> bool {
    words.iter().any(|w| ["{}", "{/}", "{//}", "{.}", "{/.}"].iter().any(|p| w.contains(p)))
}

/// Writes `[fd error]: message` to stderr.
fn complain<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, message: &str) {
    let _ = writeln!(context.stderr(), "[fd error]: {message}");
}

impl<SE: ShellExtensions> Builtin<SE> for Fd {
    type Error = brush_core::Error;

    /// Runs `fd`.
    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let args = crate::builtin_io::arg_texts(&self.args);
        let o = match parse(&args) {
            Ok(o) => o,
            Err(message) => {
                if let Some(program) = crate::system::program(&context) {
                    return crate::system::run(context, program, self.args).await;
                }
                complain(&context, &message);
                return Ok(ExecutionResult::new(2));
            }
        };
        let pattern = o.pattern.clone().unwrap_or_default();
        let (re, glob) = if o.glob {
            (None, Some(pattern.chars().collect()))
        } else if pattern.is_empty() {
            (None, None)
        } else {
            let sensitive = o.case.unwrap_or_else(|| pattern.chars().any(char::is_uppercase));
            let text = if o.fixed { regex_syntax::escape(&pattern) } else { pattern.clone() };
            let hir = match regex_syntax::ParserBuilder::new().case_insensitive(!sensitive).build().parse(&text) {
                Ok(h) => h,
                Err(e) => {
                    complain(&context, &format!("regex parse error:\n{e}"));
                    return Ok(ExecutionResult::new(1));
                }
            };
            match meta::Regex::builder().build_from_hir(&hir) {
                Ok(re) => (Some(re), None),
                Err(e) => {
                    complain(&context, &e.to_string());
                    return Ok(ExecutionResult::new(1));
                }
            }
        };
        let search = Search { o: &o, re, glob, excludes: o.excludes.iter().map(|g| g.chars().collect()).collect() };
        let roots: Vec<String> = if o.paths.is_empty() { vec![String::new()] } else { o.paths.clone() };
        let mut found = Vec::new();
        let mut valid = 0;
        for root in &roots {
            let asked = context.shell.absolute_path(if root.is_empty() { "." } else { root });
            // `.` parts left out, so `-a` shows `C:/w/d1/x`, not `C:/w/./d1/x`.
            let path: PathBuf = asked.components().filter(|c| *c != std::path::Component::CurDir).collect();
            if !path.is_dir() {
                complain(&context, &format!("Search path \"{root}\" is not a directory."));
                continue;
            }
            valid += 1;
            let git = in_git_tree(&path);
            walk(&search, &path, root, "", 1, &mut Vec::new(), git, &mut found);
        }
        if valid == 0 {
            complain(&context, "No valid search paths given.");
            return Ok(ExecutionResult::new(1));
        }
        if o.quiet {
            return Ok(ExecutionResult::new(u8::from(found.is_empty())));
        }
        let text_of = |f: &Found| -> String { if o.absolute { f.path.to_string_lossy().replace('\\', "/") } else { f.shown.clone() } };
        if let Some((command, batch)) = &o.exec {
            let mut lines: Vec<Vec<String>> = Vec::new();
            if *batch {
                let mut words: Vec<String> = Vec::new();
                for w in command {
                    if w == "{}" {
                        words.extend(found.iter().map(&text_of));
                    } else {
                        words.push(w.clone());
                    }
                }
                if !has_placeholder(command) {
                    words.extend(found.iter().map(&text_of));
                }
                if !found.is_empty() {
                    lines.push(words);
                }
            } else {
                for f in &found {
                    let p = text_of(f);
                    let mut words: Vec<String> = command.iter().map(|w| fill(w, &p)).collect();
                    if !has_placeholder(command) {
                        words.push(p);
                    }
                    lines.push(words);
                }
            }
            let mut status = 0;
            for words in lines {
                let line = words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ");
                let Some(mut sub) = subshell(&context) else { return Ok(ExecutionResult::new(1)) };
                let params = sub.default_exec_params();
                let code: u8 = match sub.run_string(line, &brush_core::SourceInfo::default(), &params).await {
                    Ok(result) => result.exit_code.into(),
                    Err(_) => 1,
                };
                if code != 0 {
                    status = 1;
                }
            }
            return Ok(ExecutionResult::new(status));
        }
        let mut out = BufWriter::with_capacity(64 * 1024, context.stdout());
        let end: &[u8] = if o.print0 { b"\0" } else { b"\n" };
        for f in &found {
            let mut text = text_of(f);
            if f.is_dir && !o.print0 {
                text.push('/');
            }
            if let Err(e) = out.write_all(text.as_bytes()).and_then(|()| out.write_all(end)) {
                let code = if e.kind() == std::io::ErrorKind::BrokenPipe { BROKEN_PIPE_STATUS } else { 1 };
                return Ok(ExecutionResult::new(code));
            }
        }
        let code = match out.flush() {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => BROKEN_PIPE_STATUS,
            Err(_) => 1,
            Ok(()) => 0,
        };
        Ok(ExecutionResult::new(code))
    }
}

/// A word quoted for bash. @param word: the word.
pub(crate) fn quote(word: &str) -> String {
    if !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+%@".contains(c)) {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// A copy of the calling shell (a subshell) reading the null device and writing where fd writes;
/// `None` if the null device cannot be opened. @param context: the running command.
fn subshell<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>) -> Option<brush_core::Shell<SE>> {
    let mut sub = context.shell.clone();
    let null = brush_core::openfiles::null().ok()?;
    let mut files: Vec<(brush_core::ShellFd, OpenFile)> = vec![(OpenFiles::STDIN_FD, null)];
    files.extend(context.try_fd(OpenFiles::STDOUT_FD).map(|f| (OpenFiles::STDOUT_FD, f)));
    files.extend(context.try_fd(OpenFiles::STDERR_FD).map(|f| (OpenFiles::STDERR_FD, f)));
    sub.replace_open_files(files.into_iter());
    Some(sub)
}

#[cfg(test)]
mod tests {
    use super::{fill, parse};

    #[test]
    fn placeholders_fill_as_fd_fills_them() {
        assert_eq!(fill("{}", "d1/sub/y.txt"), "d1/sub/y.txt");
        assert_eq!(fill("{/}", "d1/sub/y.txt"), "y.txt");
        assert_eq!(fill("{//}", "d1/sub/y.txt"), "d1/sub");
        assert_eq!(fill("{.}", "d1/sub/y.txt"), "d1/sub/y");
        assert_eq!(fill("{/.}", "d1/sub/y.txt"), "y");
        assert_eq!(fill("{//}", "a.txt"), ".");
    }

    #[test]
    fn options_take_values_attached_or_apart() {
        let args = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let o = parse(&args(&["-d1", "-e", "md", "x", "d1"])).unwrap();
        assert_eq!((o.max_depth, o.extensions), (Some(1), vec!["md".to_owned()]));
        assert_eq!((o.pattern, o.paths), (Some("x".to_owned()), vec!["d1".to_owned()]));
        let o = parse(&args(&["-t", "f", "-x", "echo", "{}", ";", "pat"])).unwrap();
        assert_eq!((o.types, o.exec.map(|e| e.0.len()), o.pattern), (vec!['f'], Some(2), Some("pat".to_owned())));
    }

    #[test]
    fn short_flags_bundle_but_not_past_a_command_or_double_dash() {
        let args = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let o = parse(&args(&["-HI", "x"])).unwrap();
        assert_eq!((o.hidden, o.no_ignore, o.pattern), (true, true, Some("x".to_owned())));
        let o = parse(&args(&["--", "-HI"])).unwrap();
        assert_eq!((o.hidden, o.pattern), (false, Some("-HI".to_owned())));
        let o = parse(&args(&["-x", "ls", "-la", ";"])).unwrap();
        assert_eq!(o.exec.map(|e| e.0), Some(args(&["ls", "-la"])));
    }
}
