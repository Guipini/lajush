//! Environment support for shell.

use std::borrow::Cow;

use crate::{ShellVariable, error};

impl<SE: crate::extensions::ShellExtensions> crate::Shell<SE> {
    /// Tries to retrieve a variable from the shell's environment, converting it into its
    /// string form.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the variable to retrieve.
    pub fn env_str(&self, name: &str) -> Option<Cow<'_, str>> {
        self.env.get_str(name, self)
    }

    /// The time zone that local times are in: the one an exported `TZ` names, else the system's.
    pub fn time_zone(&self) -> jiff::tz::TimeZone {
        let value = self.env_var("TZ").filter(|var| var.is_exported());
        let Some(value) = value.map(|var| var.value().to_cow_str(self)) else {
            return crate::strftime::system_zone();
        };
        crate::strftime::zone_named(&value)
    }

    /// Whether the locale the shell's variables name is the `C` one, where every byte is a
    /// character. Without any that names one, text is UTF-8.
    pub(crate) fn counts_bytes(&self) -> bool {
        ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .filter_map(|name| self.env_str(name))
            .find(|locale| !locale.is_empty())
            .is_some_and(|locale| matches!(&*locale, "C" | "POSIX"))
    }

    /// Tries to retrieve a variable from the shell's environment.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the variable to retrieve.
    pub fn env_var(&self, name: &str) -> Option<&ShellVariable> {
        self.env.get(name).map(|(_, var)| var)
    }

    /// Tries to set a global variable in the shell's environment.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the variable to add.
    /// * `var` - The variable contents to add.
    pub fn set_env_global(&mut self, name: &str, var: ShellVariable) -> Result<(), error::Error> {
        self.env.set_global(name, var)
    }
}
