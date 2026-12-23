//! Path cache

use crate::{error, variables};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where the shell found programs, by name, so that it needn't search for them again.
#[derive(Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PathCache {
    /// The programs.
    programs: BTreeMap<String, Program>,
    /// The value of `PATH` they were found with: another one leads to others.
    search_path: String,
}

/// A program in the cache.
#[derive(Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
struct Program {
    path: PathBuf,
    /// How often it was run.
    hits: u64,
}

impl PathCache {
    /// Clears all elements from the cache.
    pub fn reset(&mut self) {
        self.programs.clear();
    }

    /// Returns whether what the cache holds was found with the given `PATH`.
    ///
    /// # Arguments
    ///
    /// * `search_path` - The value of `PATH`.
    pub(crate) fn is_for(&self, search_path: &str) -> bool {
        self.search_path == search_path
    }

    /// Forgets what was found with another `PATH` than the given one.
    ///
    /// # Arguments
    ///
    /// * `search_path` - The value of `PATH`.
    pub(crate) fn follow(&mut self, search_path: &str) {
        if !self.is_for(search_path) {
            self.reset();
            search_path.clone_into(&mut self.search_path);
        }
    }

    /// Returns the path associated with the given name.
    ///
    /// # Arguments
    ///
    /// * `name` - The name to lookup.
    pub fn get<S: AsRef<str>>(&self, name: S) -> Option<PathBuf> {
        let program = self.programs.get(name.as_ref())?;
        Some(program.path.clone())
    }

    /// Returns the programs, sorted by name: the name and path of each, and how often it was run.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Path, u64)> {
        let programs = self.programs.iter();
        programs.map(|(name, program)| (name.as_str(), program.path.as_path(), program.hits))
    }

    /// Sets the path associated with the given name.
    ///
    /// # Arguments
    ///
    /// * `name` - The name to set.
    /// * `path` - The path to associate with the name.
    pub fn set<T: Into<String>>(&mut self, name: T, path: PathBuf) {
        self.programs.insert(name.into(), Program { path, hits: 0 });
    }

    /// Notes that a program is run.
    ///
    /// # Arguments
    ///
    /// * `name` - Its name.
    pub(crate) fn count_run(&mut self, name: &str) {
        if let Some(program) = self.programs.get_mut(name) {
            program.hits = program.hits.saturating_add(1);
        }
    }

    /// Projects the cache into a shell value.
    pub fn to_value(&self) -> Result<variables::ShellValue, error::Error> {
        let pairs = self
            .iter()
            .map(|(name, path, _)| (Some(name.to_owned()), path.to_string_lossy().to_string()))
            .collect();

        variables::ShellValue::associative_array_from_literals(pairs)
    }

    /// Removes the path associated with the given name, if there is one.
    /// Returns whether or not an entry was removed.
    ///
    /// # Arguments
    ///
    /// * `name` - The name to remove.
    pub fn unset<S: AsRef<str>>(&mut self, name: S) -> bool {
        self.programs.remove(name.as_ref()).is_some()
    }
}
