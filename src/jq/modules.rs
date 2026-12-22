//! jq's modules: where `import` and `include` look for files, and what those hold.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::read;
use super::value::{Str, Val};
use crate::builtin_io::os_error_text;

/// The folders jq looks in without `-L`.
const FOLDERS: [&str; 3] = ["~/.jq", "$ORIGIN/../lib/jq", "$ORIGIN/../lib"];

/// Where modules are looked for.
pub(super) struct Shelf<'a> {
    /// Makes a path absolute against the shell's folder.
    absolute: &'a dyn Fn(&str) -> PathBuf,
    /// What `-L` named, or [`FOLDERS`].
    folders: Vec<String>,
    /// The user's folder, for `~`.
    pub(super) home: Option<String>,
    /// The folder of the filter's file, or the shell's.
    pub(super) origin: String,
}

impl<'a> Shelf<'a> {
    /// @param absolute: makes a path absolute. @param folders: what `-L` named, if it was given. @param home: the user's folder. @param file: the filter's file.
    pub(super) fn new(absolute: &'a dyn Fn(&str) -> PathBuf, folders: Option<&[String]>, home: Option<String>, file: Option<&str>) -> Self {
        let mut shelf = Shelf { absolute, folders: FOLDERS.map(str::to_owned).to_vec(), home, origin: String::new() };
        if let Some(folders) = folders {
            shelf.folders = folders.iter().map(|folder| shelf.real(folder)).collect();
        }
        shelf.origin = shelf.real(file.map_or(".", parent));
        shelf
    }

    /// @returns the folders as `get_search_list` gives them.
    pub(super) fn list(&self) -> Val {
        Val::from(self.folders.iter().map(|folder| Val::from(folder.as_str())).collect::<Vec<_>>())
    }

    /// @param path: names a file. @returns its real path, or the same if there is none.
    fn real(&self, path: &str) -> String {
        std::fs::canonicalize((self.absolute)(path)).map_or_else(|_| path.to_owned(), |real| shown(&real))
    }

    /// @param folder: one to look in, as written. @param origin: folder of the file that names it. @returns it as a path.
    /// `$ORIGIN` is the current folder, as for a jq that is started without a path.
    fn folder(&self, folder: &str, origin: Option<&str>) -> Result<String, String> {
        let mut folder = folder.to_owned();
        if let Some(rest) = folder.strip_prefix("~/") {
            let Some(home) = &self.home else {
                return Err(format!("Could not expand {folder}. (Could not find home directory.)"));
            };
            folder = format!("{home}/{rest}");
        }
        Ok(match (folder.strip_prefix("$ORIGIN/"), origin) {
            _ if folder == "." => folder,
            (Some(rest), _) => format!("./{rest}"),
            (None, Some(origin)) if !folder.starts_with('/') && !Path::new(&folder).is_absolute() => format!("{origin}/{folder}"),
            _ => folder,
        })
    }

    /// @param name: a module, as `import` names it. @param search: folders to look in; `None` stands for the usual ones.
    /// @param end: what its file name ends in. @param origin: folder of the file that names it. @returns its real path, or why there is none. Without an origin, as for `modulemeta`, only the usual folders count.
    pub(super) fn find(&self, name: &str, search: Option<&Val>, end: &str, origin: Option<&str>) -> Result<String, String> {
        if name.contains('\\') {
            return Err(format!("Modules must be named by relative paths using '/', not '\\' ({name})"));
        }
        let mut before = None;
        for part in name.split('/') {
            if part == ".." {
                return Err(format!("Relative paths to modules may not traverse to parent directories ({name})"));
            }
            if before == Some(part) {
                return Err(format!("module names must not have equal consecutive components: {name}"));
            }
            before = Some(part);
        }
        let base = &name[name.rfind('/').unwrap_or(0)..];
        let mut folders: Vec<&str> = Vec::new();
        match search {
            Some(Val::Arr(list)) => folders.extend(list.iter().filter_map(Val::text)),
            Some(folder) => folders.extend(folder.text()),
            None => {
                folders.extend(origin.map(|_| "."));
                folders.extend(self.folders.iter().map(String::as_str));
            }
        }
        let mut why = String::new();
        for folder in folders {
            let folder = match self.folder(folder, origin) {
                Ok(folder) => folder,
                Err(reason) => {
                    why = format!(" ({reason})");
                    continue;
                }
            };
            if folder.is_empty() {
                continue;
            }
            for path in [format!("{folder}/{name}{end}"), format!("{folder}/{name}/jq/main{end}"), format!("{folder}/{name}/{base}{end}")] {
                match std::fs::canonicalize((self.absolute)(&path)) {
                    Ok(path) => return Ok(shown(&path)),
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(_) => break,
                }
            }
        }
        Err(format!("module not found: {name}{why}"))
    }
}

/// @param path: a file. @returns the folder it is in.
pub(super) fn parent(path: &str) -> &str {
    match Path::new(path).parent().and_then(Path::to_str) {
        Some("") | None => ".",
        Some(folder) => folder,
    }
}

/// @param path: a real path. @returns it as text, on Windows in the form that every program takes.
fn shown(path: &Path) -> String {
    let text = path.to_string_lossy();
    match (text.strip_prefix(r"\\?\UNC\"), text.strip_prefix(r"\\?\")) {
        (Some(share), _) => format!(r"\\{share}"),
        (None, Some(plain)) => plain.to_owned(),
        (None, None) => text.into_owned(),
    }
}

/// @param path: a file. @returns what it holds, or jq's words for why it cannot be read.
fn bytes(path: &str) -> Result<Vec<u8>, String> {
    let why = match std::fs::read(path) {
        Ok(bytes) => return Ok(bytes),
        Err(_) if Path::new(path).is_dir() => "It's a directory".to_owned(),
        Err(error) => os_error_text(&error),
    };
    Err(format!("Could not open {path}: {why}"))
}

/// @param path: a file. @returns its text.
pub(super) fn text(path: &str) -> Result<String, String> {
    bytes(path).map(|bytes| read::lossy(&bytes))
}

/// @param path: a file. @returns the array of the JSON values in it.
pub(super) fn data(path: &str) -> Result<Val, String> {
    bytes(path).and_then(|bytes| read::many(bytes.into())).map(Val::from)
}

/// @param of: an object. @param name: a key. @returns what it holds there.
pub(super) fn part<'v>(of: &'v Val, name: &str) -> Option<&'v Val> {
    match of {
        Val::Obj(map) => map.get(&Str::from(name)),
        _ => None,
    }
}
