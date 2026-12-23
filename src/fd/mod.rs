//! `fd`: finds files and folders by name with the rules and words of fd 10 (MIT, see `docs/licenses/fd.txt`). Unlike fd it writes `/` between names on Windows too,
//! always writes in path order, and never writes colors or links for a terminal.

mod filter;
mod flags;
mod run;

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::{ExecutionResult, Shell, rawbytes};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::{DirEntry, Error, WalkBuilder};

use self::filter::{Filter, Seen};
use self::flags::{Asked, Options, Strip};
use crate::walk::{Plan, Root, Want, broken_link};

/// The `fd` builtin.
pub struct Fd {
    args: Vec<CommandArg>,
}

impl ParseArgs for Fd {
    /// @param name: the command. @param content_type: what is asked for. @param _options: how.
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - find files by name, as fd does\n"),
            _ => String::new(),
        })
    }

    /// @param invocation: the command line.
    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

impl<SE: ShellExtensions> Builtin<SE> for Fd {
    type Error = brush_core::Error;

    /// Runs `fd`.
    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let o = match flags::parse(crate::builtin_io::arg_texts(&self.args)) {
            Ok(Asked::Search(o)) => *o,
            Ok(Asked::Text(text)) => {
                let _ = context.stdout().write_all(text.as_bytes());
                return Ok(ExecutionResult::new(0));
            }
            Err(message) => {
                if let Some(program) = crate::system::program(&context) {
                    return crate::system::run(context, program, self.args).await;
                }
                let _ = context.stderr().write_all(format!("error: {message}\n\nFor more information, try '--help'.\n").as_bytes());
                return Ok(ExecutionResult::new(2));
            }
        };
        let status = match elsewhere(&context, &o) {
            Ok(shell) => search(&context, shell.as_ref().unwrap_or(context.shell), &o).await,
            Err(message) => Err(message),
        };
        Ok(ExecutionResult::new(status.unwrap_or_else(|message| {
            complain(&context, &message);
            1
        })))
    }
}

/// Finds what is asked for, and shows it or runs commands on it. @param context: the running command. @param shell: where it looks. @param o: what is asked for.
/// @returns the status.
async fn search<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, shell: &Shell<SE>, o: &Options) -> Result<u8, String> {
    let found = find(context, shell, o)?;
    if o.quiet {
        return Ok(u8::from(found.is_empty()));
    }
    if o.commands.is_empty() {
        return Ok(print(context, o, &found));
    }
    let paths: Vec<PathBuf> = found.into_iter().map(|found| found.path).collect();
    Ok(if o.batch { run::all(context, shell, o, &paths).await } else { run::each(context, shell, o, &paths).await })
}

/// Says what is wrong. @param context: the running command. @param message: what.
fn complain<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, message: &str) {
    let _ = context.stderr().write_all(&rawbytes::encode(&format!("[fd error]: {message}\n")));
}

/// The shell in the folder that `-C` names, if it does. @param context: the running command. @param o: what is asked for.
fn elsewhere<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, o: &Options) -> Result<Option<Shell<SE>>, String> {
    let Some(base) = &o.base else { return Ok(None) };
    let path = context.shell.absolute_path(base);
    if !path.is_dir() {
        return Err(format!("The '--base-directory' path {base:?} is not a directory."));
    }
    let mut shell = context.shell.clone();
    shell.set_working_dir(path).map_err(|e| format!("Could not set {base:?} as the current working directory: {e}"))?;
    Ok(Some(shell))
}

/// One result: its path as it is shown, and whether it is a folder.
struct Found {
    path: PathBuf,
    is_dir: bool,
}

/// Finds what is asked for, in path order. @param context: the running command. @param shell: where it looks. @param o: what is asked for.
fn find<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, shell: &Shell<SE>, o: &Options) -> Result<Vec<Found>, String> {
    let roots = roots(shell, o, |message| complain(context, message));
    if roots.is_empty() {
        return Err("No valid search paths given.".to_owned());
    }
    patterns_make_sense(shell, o)?;
    let filter = Filter::new(o, shell.env_str("TZ").as_deref())?;
    let left_out = left_out(o, &roots[0].path).map_err(|e| format!("Malformed exclude pattern: {e}"))?;
    let plan = Plan {
        threads: o.threads.unwrap_or_else(crate::walk::threads),
        want: if o.quiet { Want::Any } else { o.max_results.map_or(Want::All, Want::First) },
        prune: o.prune,
    };
    let strip = o.paths.is_empty()
        && match o.strip {
            Strip::Auto => !o.print0 && o.commands.is_empty(),
            Strip::Always => true,
            Strip::Never => false,
        };
    let mut all = Vec::new();
    for (number, root) in roots.iter().enumerate() {
        let (walk, faults) = walk(shell, o, &root.path, &left_out);
        for fault in faults.iter().filter(|_| number == 0) {
            complain(context, fault);
        }
        if o.ignore_contain.iter().any(|name| root.path.join(name).exists()) {
            continue;
        }
        // @param path: one below the folder. @returns the whole of it.
        let whole = |path: &Path| {
            let path = shell.working_dir().join(clean(&root.shown(path))).into_os_string();
            if cfg!(windows) { path.to_string_lossy().replace('\\', "/").into() } else { path }
        };
        // @param entry: one below the folder.
        let wanted = |entry: &DirEntry| {
            let seen = Seen { path: entry.path(), depth: entry.depth(), kind: entry.file_type() };
            filter.has(&seen, || whole(entry.path()), || entry.metadata().ok())
        };
        let plan = match plan.want {
            Want::First(most) if most > all.len() => Plan { want: Want::First(most - all.len()), ..plan },
            Want::First(_) => break,
            Want::Any if !all.is_empty() => break,
            _ => plan,
        };
        let found = crate::walk::below(&root.path, &walk, plan, wanted);
        let mut paths: Vec<(PathBuf, bool)> =
            found.entries.into_iter().map(|e| (e.path().to_owned(), e.file_type().is_some_and(|kind| kind.is_dir()))).collect();
        let whole_ones = paths.len();
        for (_, e) in found.errors.iter().filter(|(minor, _)| !minor) {
            if let Some(path) = broken_link(e, None) {
                let data = || path.symlink_metadata().ok();
                let depth = path.strip_prefix(&root.path).map_or(0, |below| below.components().count());
                let seen = Seen { path, depth, kind: data().map(|data| data.file_type()) };
                if filter.has(&seen, || whole(path), data) {
                    paths.push((path.to_owned(), false));
                }
            } else if o.show_errors {
                complain(context, &root.error(e));
            }
        }
        if paths.len() > whole_ones {
            let length = root.path.as_os_str().len();
            paths.sort_by(|a, b| crate::walk::order(&a.0, &b.0, length));
        }
        all.extend(paths.into_iter().map(|(path, is_dir)| {
            let shown = root.shown(&path);
            let short = clean(&shown);
            let path = if strip && !short.as_os_str().as_encoded_bytes().starts_with(b"-") { short.to_owned() } else { shown };
            Found { path, is_dir }
        }));
    }
    if let Want::First(most) = plan.want {
        all.truncate(most);
    }
    Ok(all)
}

/// A path without `./` before it. @param path: the path.
fn clean(path: &Path) -> &Path {
    path.strip_prefix(".").unwrap_or(path)
}

/// The folders to look in. @param shell: where they are. @param o: what is asked for. @param say: tells what is no folder.
fn roots<SE: ShellExtensions>(shell: &Shell<SE>, o: &Options, say: impl Fn(&str)) -> Vec<Root> {
    let here = [".".to_owned()];
    let names = if o.paths.is_empty() { &here[..] } else { &o.paths };
    // @param name: a folder, as it was given.
    let one = |name: &String| {
        let path = shell.absolute_path(name);
        if !path.is_dir() {
            say(&format!("Search path {name:?} is not a directory."));
            return None;
        }
        let path: PathBuf = path.components().collect();
        let shown = match name.as_str() {
            _ if o.absolute && cfg!(unix) => path.canonicalize().unwrap_or_else(|_| path.clone()).to_string_lossy().into_owned(),
            _ if o.absolute => path.to_string_lossy().replace('\\', "/"),
            "." => "./".to_owned(),
            "-" => "./-".to_owned(),
            name => name.to_owned(),
        };
        Some(Root { shown: Some(shown), path })
    };
    names.iter().filter_map(one).collect()
}

/// Says why patterns cannot match anything. @param shell: where the folders are. @param o: what is asked for.
fn patterns_make_sense<SE: ShellExtensions>(shell: &Shell<SE>, o: &Options) -> Result<(), String> {
    // @param pattern: a pattern.
    let is_path =
        |pattern: &&String| pattern.contains('/') || (cfg!(windows) && pattern.contains('\\') && shell.absolute_path(pattern).is_dir());
    if let Some(pattern) = o.patterns.iter().find(is_path).filter(|_| !o.full_path) {
        return Err(format!(
            "The search pattern '{pattern}' contains a path-separation character and will not lead to any search results.\n\n\
             If you want to search for all files inside the '{pattern}' directory, use a match-all pattern:\n\n  fd . '{pattern}'\n\n\
             Instead, if you want your pattern to match the full file path, use:\n\n  fd --full-path '{pattern}'"
        ));
    }
    if cfg!(unix) && !o.hidden && o.patterns.iter().any(|pattern| filter::wants_dot(o.kind, pattern)) {
        return Err("The pattern(s) seems to only match files with a leading dot, but hidden files are filtered by default. \
                    Consider adding -H/--hidden to search hidden files as well or adjust your search pattern(s)."
            .to_owned());
    }
    Ok(())
}

/// What `-E` leaves out. @param o: what is asked for. @param root: the first folder, which it is relative to.
fn left_out(o: &Options, root: &Path) -> Result<Override, Error> {
    let mut globs = OverrideBuilder::new(root);
    for glob in &o.excludes {
        globs.add(&format!("!{glob}"))?;
    }
    globs.build()
}

/// How to walk a folder, and what is wrong with the files of rules.
type Walk = (WalkBuilder, Vec<String>);

/// @param shell: where it is. @param o: what is asked for. @param root: the folder.
/// @param left_out: what `-E` says.
fn walk<SE: ShellExtensions>(shell: &Shell<SE>, o: &Options, root: &Path, left_out: &Override) -> Walk {
    let (dot, vcs) = (!o.unheeded.all, !o.unheeded.all && !o.unheeded.vcs);
    let mut walk = WalkBuilder::new(root);
    walk.hidden(!o.hidden)
        .ignore(dot)
        .parents(!o.unheeded.parent && dot)
        .git_ignore(vcs)
        .git_global(vcs)
        .git_exclude(vcs)
        .require_git(!o.no_require_git)
        .overrides(left_out.clone())
        .follow_links(o.follow)
        .same_file_system(o.one_file_system)
        .max_depth(o.max_depth)
        .current_dir(shell.working_dir());
    if dot {
        walk.add_custom_ignore_filename(".fdignore");
    }
    if !o.ignore_contain.is_empty() {
        let names = o.ignore_contain.clone();
        walk.filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            !(is_dir && names.iter().any(|name| entry.path().join(name).exists()))
        });
    }
    let own = global_rules(shell).filter(|file| dot && !o.unheeded.global && file.is_file());
    let own = own.map(|path| (Root { shown: None, path }, "global"));
    let given = o.ignore_files.iter().map(|name| (Root { shown: Some(name.clone()), path: shell.absolute_path(name) }, "custom"));
    let mut faults = Vec::new();
    for (file, which) in own.into_iter().chain(given) {
        if let Some(e) = walk.add_ignore(&file.path).filter(|e| !matches!(e, Error::Partial(_))) {
            faults.push(format!("Malformed pattern in {which} ignore file. {}.", file.error(&e)));
        }
    }
    (walk, faults)
}

/// The user's own file of rules. @param shell: whose variables say where it is.
fn global_rules<SE: ShellExtensions>(shell: &Shell<SE>) -> Option<PathBuf> {
    // @param name: a variable that names a folder.
    let folder = |name: &str| {
        let path = shell.env_str(name)?;
        let is_whole = path.starts_with('/') || Path::new(&*path).is_absolute();
        is_whole.then(|| shell.absolute_path(&*path))
    };
    let settings =
        if cfg!(windows) { folder("APPDATA") } else { folder("XDG_CONFIG_HOME").or_else(|| Some(folder("HOME")?.join(".config"))) };
    Some(settings?.join("fd/ignore"))
}

/// Writes the names. @param context: the running command. @param o: how. @param found: the names. @returns the status.
fn print<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, o: &Options, found: &[Found]) -> u8 {
    let mut out = BufWriter::with_capacity(64 * 1024, context.stdout());
    let separator = o.separator.as_deref();
    let format = o.format.as_deref().map(run::Template::new);
    let end = if o.print0 { "\0" } else { "\n" };
    let mut write = || {
        for Found { path, is_dir } in found {
            if let Some(format) = &format {
                out.write_all(&rawbytes::encode(&format.fill(path, separator)))?;
            } else if separator.is_none() && cfg!(unix) {
                out.write_all(path.as_os_str().as_encoded_bytes())?;
            } else {
                out.write_all(&rawbytes::encode(&run::shown(path, separator)))?;
            }
            if *is_dir && format.is_none() {
                out.write_all(separator.unwrap_or("/").as_bytes())?;
            }
            out.write_all(end.as_bytes())?;
        }
        out.flush()
    };
    let Err(e) = write() else { return 0 };
    if e.kind() != std::io::ErrorKind::BrokenPipe {
        complain(context, &format!("Could not write to output: {e}"));
    }
    1
}
