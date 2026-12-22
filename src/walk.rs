//! Finds the files below a folder for `rg` and `fd`, with the rules of ripgrep's own `ignore` crate for what is left out: in path order, and with
//! several threads where the folder is large.

use std::cmp::Ordering;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, PoisonError};

use ignore::{DirEntry, Error, WalkBuilder, WalkState};

use crate::builtin_io::os_error_text;
use crate::stop::{Here, check};

/// So many entries are read by one thread before others are asked to help: starting them costs more than they save on less.
const FEW: usize = 256;

/// What was found, and what was wrong: with a place, or, where the flag is set, only with a file that says what is left out.
#[derive(Default)]
pub(crate) struct Found {
    pub(crate) entries: Vec<DirEntry>,
    pub(crate) errors: Vec<(bool, Error)>,
}

impl Found {
    /// @param result: what the walk came to. @param keep: whether an entry is wanted.
    fn take(&mut self, result: Result<DirEntry, Error>, keep: impl Fn(&DirEntry) -> bool) {
        match result {
            Ok(entry) => {
                if let Some(e) = entry.error() {
                    self.errors.push((true, e.clone()));
                }
                if keep(&entry) {
                    self.entries.push(entry);
                }
            }
            Err(e) => self.errors.push((false, e)),
        }
    }
}

/// @param e: an error, or one that says of another where it was. @returns its text, with the wording of Linux on Windows too.
pub(crate) fn error_text(e: &io::Error) -> String {
    let inner = e.get_ref().and_then(|e| e.source()).and_then(|e| e.downcast_ref::<io::Error>());
    if let Some(inner) = inner {
        return error_text(inner);
    }
    match e.raw_os_error() {
        Some(code) => format!("{} (os error {code})", os_error_text(e)),
        None => os_error_text(e),
    }
}

/// A folder of the command line: as it was given, or nothing if none was, and where it is.
pub(crate) struct Root {
    pub(crate) shown: Option<String>,
    pub(crate) path: PathBuf,
}

impl Root {
    /// @param path: one below the folder. @returns how it is shown.
    pub(crate) fn shown(&self, path: &Path) -> PathBuf {
        let below = path.strip_prefix(&self.path).unwrap_or(path);
        let shown = match &self.shown {
            Some(root) if below.as_os_str().is_empty() => PathBuf::from(root),
            Some(root) => Path::new(root).join(below),
            None => below.to_owned(),
        };
        if cfg!(windows) { PathBuf::from(shown.to_string_lossy().replace('\\', "/")) } else { shown }
    }

    /// The same for a message, where a folder that was not given is `./`. @param path: one below the folder, or another.
    pub(crate) fn named(&self, path: &Path) -> PathBuf {
        let given = self.shown.is_some() || !path.starts_with(&self.path);
        if given { self.shown(path) } else { Path::new("./").join(self.shown(path)) }
    }

    /// @param e: what the walk says. @returns its text, with paths as they are shown.
    pub(crate) fn error(&self, e: &Error) -> String {
        match e {
            Error::Partial(all) => all.iter().map(|e| self.error(e)).collect::<Vec<_>>().join("\n"),
            Error::WithLineNumber { line, err } => format!("line {line}: {}", self.error(err)),
            Error::WithPath { path, err } => format!("{}: {}", self.named(path).display(), self.error(err)),
            Error::WithDepth { err, .. } => self.error(err),
            Error::Loop { ancestor, child } => {
                format!("File system loop found: {} points to an ancestor {}", self.named(child).display(), self.named(ancestor).display())
            }
            Error::Io(e) => error_text(e),
            other => other.to_string(),
        }
    }
}

/// A link to nothing, which cannot be followed but is there. @param e: what the walk says. @param path: what that is about, if an outer error says so.
/// @returns the link.
pub(crate) fn broken_link<'a>(e: &'a Error, path: Option<&'a Path>) -> Option<&'a Path> {
    match e {
        Error::WithDepth { err, .. } => broken_link(err, path),
        Error::WithPath { path, err } => broken_link(err, Some(path)),
        Error::Io(e) if e.kind() == io::ErrorKind::NotFound => path.filter(|path| path.is_symlink()),
        _ => None,
    }
}

/// How much of what is below a folder is wanted.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Want {
    All,
    /// The first so many in path order.
    First(usize),
    /// Any one: whether there is one is all that matters.
    Any,
}

/// How to look. `prune` leaves out what is below a folder that is wanted itself.
#[derive(Clone, Copy)]
pub(crate) struct Plan {
    pub(crate) threads: usize,
    pub(crate) want: Want,
    pub(crate) prune: bool,
}

/// What one thread found: it goes to the others' when the thread is done.
struct Share<'a> {
    own: Found,
    all: &'a Mutex<Found>,
    root: usize,
}

impl Drop for Share<'_> {
    fn drop(&mut self) {
        self.own.entries.sort_unstable_by(|a, b| order(a.path(), b.path(), self.root));
        let mut all = self.all.lock().unwrap_or_else(PoisonError::into_inner);
        all.entries.append(&mut self.own.entries);
        all.errors.append(&mut self.own.errors);
    }
}

/// How two paths below one folder follow each other: name by name. @param a: a path. @param b: another. @param root: how long the folder's own is.
pub(crate) fn order(a: &Path, b: &Path, root: usize) -> Ordering {
    let [a, b] = [a, b].map(|path| &path.as_os_str().as_encoded_bytes()[root..]);
    let same = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    match (a.get(same), b.get(same)) {
        (Some(a), Some(b)) => (!is_separator(*a)).cmp(&!is_separator(*b)).then(a.cmp(b)),
        (a, b) => a.is_some().cmp(&b.is_some()),
    }
}

/// @param byte: one of a path.
fn is_separator(byte: u8) -> bool {
    std::path::is_separator(char::from(byte))
}

/// Finds what is below a folder. @param root: the folder. @param walk: how to walk it. @param plan: how to look.
/// @param keep: whether an entry is wanted; it is asked of every one that is not left out, folders too.
pub(crate) fn below(root: &Path, walk: &WalkBuilder, plan: Plan, keep: impl Fn(&DirEntry) -> bool + Sync) -> Found {
    let mut found = Found::default();
    let most = match plan.want {
        Want::All => usize::MAX,
        Want::First(most) => most,
        Want::Any => 1,
    };
    if !plan.prune {
        let mut alone = walk.clone();
        let mut entries = alone.sort_by_file_name(Ord::cmp).build();
        let few = if plan.threads > 1 && !matches!(plan.want, Want::First(_)) { FEW } else { usize::MAX };
        for _ in 0..few {
            check();
            let Some(result) = entries.next().filter(|_| found.entries.len() < most) else { return found };
            found.take(result, &keep);
        }
    }
    let all = Mutex::new(Found::default());
    let (here, root, enough) = (Here::now(), root.as_os_str().len(), AtomicBool::new(false));
    walk.clone().threads(plan.threads).build_parallel().run(|| {
        let mut share = Share { own: Found::default(), all: &all, root };
        let (here, keep, enough) = (&here, &keep, &enough);
        // @param result: what the walk came to.
        let look = move |result| {
            if here.is_told() || enough.load(Relaxed) {
                return WalkState::Quit;
            }
            let before = share.own.entries.len();
            share.own.take(result, keep);
            let wanted = share.own.entries.len() > before;
            if wanted && plan.want == Want::Any {
                enough.store(true, Relaxed);
            }
            if wanted && plan.prune { WalkState::Skip } else { WalkState::Continue }
        };
        Box::new(look)
    });
    check();
    found = all.into_inner().unwrap_or_else(PoisonError::into_inner);
    found.entries.sort_by(|a, b| order(a.path(), b.path(), root));
    found.entries.truncate(most);
    found.errors.sort_by_cached_key(|(_, e)| e.to_string());
    found
}

/// How many threads may look, where no option says so.
pub(crate) fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |threads| threads.get().min(12))
}
