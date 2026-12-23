//! What a shell holds the programs it starts to: the mode bits their new files lack
//! (`umask`) and the resources they may use (`ulimit`).
//!
//! In bash these belong to the shell's process, and a subshell is a process of its own. Here a
//! subshell, a stage of a pipeline and, in a host, another command line may share one process,
//! so they are kept as the shell's own state, which a subshell gets a copy of. The programs a
//! shell starts begin with its limits. What runs in the shell's process, as builtins do, has the
//! shell's mask, but not its other limits: those would hold the host and its other shells too.

use std::io;

use crate::sys;

/// A limit on a resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit {
    /// The limit that holds.
    pub soft: u64,
    /// What the soft limit may be raised to.
    pub hard: u64,
}

impl Limit {
    /// The value of a limit that doesn't limit.
    pub const UNLIMITED: u64 = u64::MAX;
}

/// What a shell holds the programs it starts to, where it has set that itself; for the rest,
/// they have what its process has.
#[derive(Clone, Debug, Default)]
pub struct Limits {
    /// The mode bits that new files lack.
    file_mask: Option<u32>,
    /// The limits on resources, by the system's numbers of these.
    resources: Vec<(i32, Limit)>,
}

impl Limits {
    /// Returns the mode bits that new files lack.
    pub fn file_mask(&self) -> u32 {
        self.file_mask
            .unwrap_or_else(sys::limits::process_file_mask)
    }

    /// Sets the mode bits that new files lack.
    ///
    /// # Arguments
    ///
    /// * `mask` - The bits; those past `0o777` are left out.
    pub const fn set_file_mask(&mut self, mask: u32) {
        self.file_mask = Some(mask & 0o777);
    }

    /// Returns the limit on a resource.
    ///
    /// # Arguments
    ///
    /// * `resource` - The system's number of the resource (`RLIMIT_…`).
    pub fn resource(&self, resource: i32) -> io::Result<Limit> {
        match self
            .resources
            .iter()
            .find(|(number, _)| *number == resource)
        {
            Some((_, limit)) => Ok(*limit),
            None => sys::limits::process_limit(resource),
        }
    }

    /// Sets the limit on a resource, if the system would let a process with the shell's limits
    /// do so.
    ///
    /// # Arguments
    ///
    /// * `resource` - The system's number of the resource (`RLIMIT_…`).
    /// * `limit` - The limit.
    pub fn set_resource(&mut self, resource: i32, limit: Limit) -> io::Result<()> {
        let before = self.resource(resource)?;
        sys::limits::check_limit(resource, before, limit)?;
        match self
            .resources
            .iter_mut()
            .find(|(number, _)| *number == resource)
        {
            Some((_, held)) => *held = limit,
            None => self.resources.push((resource, limit)),
        }
        Ok(())
    }

    /// Returns the limits on resources that the shell has set.
    pub(crate) fn resources(&self) -> &[(i32, Limit)] {
        &self.resources
    }

    /// Gives the calling thread the shell's file mask, for what it's about to do for the shell.
    pub(crate) fn enter(&self) {
        // The thread keeps the mask afterwards.
        sys::limits::with_file_mask(self.file_mask, || ());
    }

    /// Runs `work`, which makes a file or starts a program, with the shell's file mask.
    pub(crate) fn with_file_mask<T>(&self, work: impl FnOnce() -> T) -> T {
        sys::limits::with_file_mask(self.file_mask, work)
    }
}
