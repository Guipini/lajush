//! Path searching utilities.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};

use crate::sys;
use crate::sys::fs::PathExt;

/// Encapsulates the result of a path search.
pub struct ExecutablePathSearch<PI, N> {
    working_dir: PathBuf,
    paths: VecDeque<PI>,
    filename: N,
}

impl<PI, N> Iterator for ExecutablePathSearch<PI, N>
where
    PI: AsRef<Path>,
    N: AsRef<Path>,
{
    type Item = PathBuf;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(path) = self.paths.pop_front() {
            let path = directory(path.as_ref()).join(self.filename.as_ref());
            if let Some(resolved) = resolve_executable_in(&self.working_dir, path) {
                return Some(resolved);
            }
        }

        None
    }
}

/// Returns the executable file that a path names, if any.
///
/// The platform resolves the path to an actual file, which on Windows may involve appending a
/// `PATHEXT` extension. A directory carries the execute bit on Unix but is never a command. It's
/// the *resolved* path that must not be one: a `prog` directory must not stop `prog.exe` in the
/// same `PATH` entry from being found.
///
/// # Arguments
///
/// * `working_dir` - What a relative path starts from.
/// * `path` - The path, which stays relative.
fn resolve_executable_in(working_dir: &Path, path: PathBuf) -> Option<PathBuf> {
    if path.is_absolute() {
        return sys::fs::resolve_executable(path).filter(|resolved| !resolved.is_dir());
    }
    let resolved = sys::fs::resolve_executable(working_dir.join(&path))?;
    if resolved.is_dir() {
        return None;
    }
    Some(path.with_file_name(resolved.file_name()?))
}

/// The directory that an entry of `PATH` stands for: an empty one is the current one.
///
/// # Arguments
///
/// * `entry` - The entry.
fn directory(entry: &Path) -> &Path {
    if entry.as_os_str().is_empty() {
        Path::new(".")
    } else {
        entry
    }
}

pub(crate) struct ExecutablePathPrefixSearch<PI> {
    working_dir: PathBuf,
    paths: VecDeque<PI>,
    queued_items: VecDeque<PathBuf>,
    filename_prefix: String,
    case_insensitive: bool,
}

impl<PI> Iterator for ExecutablePathPrefixSearch<PI>
where
    PI: AsRef<Path>,
{
    type Item = PathBuf;

    fn next(&mut self) -> Option<Self::Item> {
        // If we already found some items and queued them, then yield one now.
        if let Some(item) = self.queued_items.pop_front() {
            return Some(item);
        }

        while let Some(path) = self.paths.pop_front() {
            let path = self.working_dir.join(directory(path.as_ref()));

            if let Ok(readdir) = path.read_dir() {
                for entry in readdir.flatten() {
                    if let Ok(mut filename) = entry.file_name().into_string() {
                        if self.case_insensitive {
                            filename = filename.to_ascii_lowercase();
                        }

                        if !filename.starts_with(&self.filename_prefix) {
                            continue;
                        }
                    }

                    let entry_path = entry.path();
                    if let Ok(file_type) = entry.file_type() {
                        if file_type.is_file() && entry_path.executable() {
                            self.queued_items.push_back(entry_path);
                            continue;
                        }
                        if file_type.is_symlink() && entry_path.executable() {
                            self.queued_items.push_back(entry_path);
                        }
                    }
                }
            }
            if let Some(item) = self.queued_items.pop_front() {
                return Some(item);
            }
        }

        None
    }
}

/// Search for the given executable name in the provided paths.
///
/// # Arguments
///
/// * `working_dir` - What relative paths start from.
/// * `paths` - An iterator over the paths to search.
/// * `filename` - The name of the executable file to search for.
pub fn search_for_executable<P, PI, N>(
    working_dir: &Path,
    paths: P,
    filename: N,
) -> ExecutablePathSearch<PI, N>
where
    P: Iterator<Item = PI>,
    PI: AsRef<Path>,
    N: AsRef<Path>,
{
    ExecutablePathSearch {
        working_dir: working_dir.to_owned(),
        paths: paths.collect(),
        filename,
    }
}

/// Resolves a command name the way the shell does when it is about to run it.
///
/// Returns the first executable in search order, or -- if there is none -- the first entry
/// that exists and is not a directory, which the shell reports as the command and then
/// fails to run.
///
/// # Arguments
///
/// * `working_dir` - What relative paths start from.
/// * `paths` - An iterator over the paths to search.
/// * `filename` - The name of the command to resolve.
pub fn resolve_command<P, PI, N>(working_dir: &Path, paths: P, filename: N) -> Option<PathBuf>
where
    P: IntoIterator<Item = PI>,
    PI: AsRef<Path>,
    N: AsRef<Path>,
{
    let mut first_non_executable = None;

    for dir in paths {
        let path = directory(dir.as_ref()).join(filename.as_ref());

        // Remember the first non-directory entry seen, in case no executable turns up.
        let is_file = |path: &Path| {
            let metadata = working_dir.join(path).metadata();
            metadata.is_ok_and(|metadata| !metadata.is_dir())
        };
        if first_non_executable.is_none() && is_file(&path) {
            first_non_executable = Some(path.clone());
        }

        if let Some(resolved) = resolve_executable_in(working_dir, path) {
            return Some(resolved);
        }
    }

    first_non_executable
}

/// Finds the first file of a name that can be read, whether or not it can be run.
///
/// # Arguments
///
/// * `working_dir` - What relative paths start from.
/// * `paths` - An iterator over the paths to search.
/// * `name` - The file's name.
pub(crate) fn find_readable<P, PI>(working_dir: &Path, paths: P, name: &str) -> Option<PathBuf>
where
    P: IntoIterator<Item = PI>,
    PI: AsRef<Path>,
{
    paths
        .into_iter()
        .map(|folder| directory(folder.as_ref()).join(name))
        .find(|path| {
            let path = working_dir.join(path);
            path.readable() && !path.is_dir()
        })
}

pub(crate) fn search_for_executable_with_prefix<P, PI>(
    working_dir: &Path,
    paths: P,
    filename_prefix: &str,
    case_insensitive: bool,
) -> ExecutablePathPrefixSearch<PI>
where
    P: Iterator<Item = PI>,
    PI: AsRef<Path>,
{
    let stored_prefix = if case_insensitive {
        filename_prefix.to_ascii_lowercase()
    } else {
        filename_prefix.into()
    };

    ExecutablePathPrefixSearch {
        working_dir: working_dir.to_owned(),
        paths: paths.collect(),
        queued_items: VecDeque::new(),
        filename_prefix: stored_prefix,
        case_insensitive,
    }
}

#[cfg(test)]
#[expect(clippy::panic_in_result_fn)]
mod tests {
    use anyhow::Result;

    use super::*;

    /// A directory carries the execute bit on Unix, so it must not be mistaken for a
    /// command; an executable later in the search order takes its place.
    #[test]
    fn directory_is_not_a_command() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let first = scratch.path().join("first");
        let second = scratch.path().join("second");
        std::fs::create_dir_all(first.join("prog"))?;
        std::fs::create_dir_all(&second)?;
        std::fs::write(second.join("prog"), "")?;

        let paths = [first.as_path(), second.as_path()];

        // The plain (non-executable) file wins over the directory, rather than the
        // directory being reported as the command.
        assert_eq!(
            resolve_command(scratch.path(), paths, "prog"),
            Some(second.join("prog"))
        );

        // ...and a directory is never yielded as an executable at all.
        let mut found = search_for_executable(scratch.path(), paths.iter(), "prog");
        assert_eq!(found.next(), None);

        Ok(())
    }

    /// A script needs to be readable only, and a folder is none.
    #[test]
    fn a_script_is_a_file_that_can_be_read() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        std::fs::create_dir_all(scratch.path().join("first").join("lib"))?;
        std::fs::create_dir(scratch.path().join("second"))?;
        std::fs::write(scratch.path().join("second").join("lib"), "")?;

        let found = find_readable(scratch.path(), ["first", "second"], "lib");
        assert_eq!(found, Some(Path::new("second").join("lib")));
        assert_eq!(find_readable(scratch.path(), ["first"], "lib"), None);
        Ok(())
    }

    /// A relative directory is one in the shell's own, whatever that of the process is, and an
    /// empty one is that itself.
    #[test]
    fn relative_directories_are_the_shell_s() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        std::fs::create_dir(scratch.path().join("d"))?;
        std::fs::write(scratch.path().join("d").join("here"), "")?;
        std::fs::write(scratch.path().join("there"), "")?;

        for (name, expected) in [
            ("here", Some(Path::new("d").join("here"))),
            ("there", Some(Path::new(".").join("there"))),
            ("nowhere", None),
        ] {
            let found = resolve_command(scratch.path(), ["d", ""], name);
            assert_eq!(found, expected);
        }

        Ok(())
    }

    /// On Windows, `PATHEXT` resolution has to run before directories are rejected: a
    /// `prog` directory must not keep `prog.bat` in the same PATH entry from being found.
    #[cfg(windows)] // ast-grep-ignore: platform-cfg-outside-sys
    #[test]
    fn same_named_directory_does_not_hide_a_pathext_match() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        std::fs::create_dir_all(scratch.path().join("prog"))?;
        std::fs::write(scratch.path().join("prog.bat"), "@echo off\r\n")?;

        let paths = [scratch.path()];
        for found in [
            search_for_executable(scratch.path(), paths.iter(), "prog").next(),
            resolve_command(scratch.path(), paths, "prog"),
        ] {
            assert!(
                found.as_ref().is_some_and(|path| path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("bat"))),
                "unexpected resolution: {found:?}"
            );
        }

        Ok(())
    }
}
