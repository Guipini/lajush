//! Where programs are, kept from one command to the next: each command has a fresh shell, which would search all of
//! `PATH` again. A place is used again only while every folder searched before it is as it was then.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use crate::engine::Shell;

/// More names than this are not looked at: a long script gains little from it.
const MOST_WORDS: usize = 64;
const MOST_PLACES: usize = 256;

/// A program, and the folders that were searched for it with the time each last changed; no time if it is not there.
struct Place {
    program: PathBuf,
    searched: Vec<(PathBuf, Option<SystemTime>)>,
}

/// Places by the value of `PATH` and the name.
static PLACES: Mutex<Option<HashMap<(String, String), Place>>> = Mutex::new(None);

/// When a folder last had a file added, removed or renamed. @param folder: the folder.
fn changed(folder: &Path) -> Option<SystemTime> {
    std::fs::metadata(folder).and_then(|m| m.modified()).ok()
}

impl Place {
    /// Notes what was searched to find a program, if it was found through `PATH`.
    /// @param program: the program. @param path: the value of `PATH`.
    fn new(program: PathBuf, path: &str) -> Option<Self> {
        let home = program.parent()?;
        let mut searched = Vec::new();
        for folder in std::env::split_paths(path) {
            // One that depends on where the command runs is another folder the next time.
            if !folder.is_absolute() {
                return None;
            }
            searched.push((folder.clone(), changed(&folder)));
            if folder == home {
                return Some(Self { program, searched });
            }
        }
        None
    }

    fn holds(&self) -> bool {
        self.searched.iter().all(|(folder, time)| changed(folder) == *time) && self.program.is_file()
    }
}

/// The words of a command that could name a program; none if it is one that a known place would change.
/// @param command: the command line.
fn names(command: &str) -> BTreeSet<&str> {
    let words: BTreeSet<&str> = command
        .split(|c: char| !(c.is_ascii_alphanumeric() || "_-.+".contains(c)))
        .filter(|w| w.starts_with(|c: char| c.is_ascii_alphabetic()))
        .collect();
    let refused = command.contains("PATH") || words.contains("hash") || words.contains("type") || words.len() > MOST_WORDS;
    if refused { BTreeSet::new() } else { words }
}

/// Tells a fresh shell where the programs of a command are. @param shell: the shell. @param command: the command line.
pub(crate) fn recall(shell: &mut Shell, command: &str) {
    let Some(path) = shell.env_str("PATH").map(std::borrow::Cow::into_owned) else { return };
    let mut places = PLACES.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(places) = places.as_mut() else { return };
    for name in names(command) {
        let key = (path.clone(), name.to_owned());
        if let Some(place) = places.get(&key) {
            if place.holds() {
                shell.program_location_cache_mut().set(name, place.program.clone());
            } else {
                places.remove(&key);
            }
        }
    }
}

/// Keeps what a shell found while it ran a command. @param shell: the shell. @param command: the command line.
pub(crate) fn learn(shell: &Shell, command: &str) {
    let Some(path) = shell.env_str("PATH") else { return };
    for name in names(command) {
        let Some(program) = shell.program_location_cache().get(name) else { continue };
        let key = (path.clone().into_owned(), name.to_owned());
        let mut places = PLACES.lock().unwrap_or_else(PoisonError::into_inner);
        let places = places.get_or_insert_default();
        if places.len() < MOST_PLACES
            && !places.contains_key(&key)
            && let Some(place) = Place::new(program, &path)
        {
            places.insert(key, place);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Place, names};

    #[test]
    fn a_place_holds_until_a_folder_before_it_changes() {
        let root = std::env::temp_dir().join(format!("lajush_places_{}", std::process::id()));
        let folder = |name: &str| root.join(name);
        for name in ["first", "home", "last"] {
            std::fs::create_dir_all(folder(name)).unwrap();
        }
        let program = folder("home").join("tool.exe");
        std::fs::write(&program, "").unwrap();
        let path = std::env::join_paths([folder("first"), folder("absent"), folder("home"), folder("last")]).unwrap();
        let place = || Place::new(program.clone(), path.to_str().unwrap()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let before = place();
        assert_eq!((before.holds(), before.searched.len()), (true, 3));
        std::fs::write(folder("last").join("tool.exe"), "").unwrap();
        assert!(before.holds(), "a folder after it does not matter");
        std::fs::write(folder("first").join("tool.exe"), "").unwrap();
        assert!(!before.holds(), "one with the same name is now found first");
        let before = place();
        std::fs::create_dir(folder("absent")).unwrap();
        assert!(!before.holds(), "a folder that was not there");
        let before = place();
        std::fs::remove_file(&program).unwrap();
        assert!(!before.holds(), "the program is gone");
        assert!(Place::new(program.clone(), "relative").is_none() && Place::new(program, folder("last").to_str().unwrap()).is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn commands_about_places_are_left_alone() {
        assert!(names("git -C /c/x log | python -").is_superset(&["git", "log", "python"].into()));
        for line in ["PATH=/x git log", "export PATH; git log", "hash git", "type git", "echo $PATH"] {
            assert!(names(line).is_empty(), "{line}");
        }
    }
}
