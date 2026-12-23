//! Limits of processes, where the system has none like these.

use std::io;

use crate::limits::Limit;

/// Returns the mode bits that this process's new files lack.
pub(crate) const fn process_file_mask() -> u32 {
    0
}

/// Runs `work` with a file mask.
pub(crate) fn with_file_mask<T>(_mask: Option<u32>, work: impl FnOnce() -> T) -> T {
    work()
}

/// Returns this process's limit on a resource.
pub(crate) fn process_limit(_resource: i32) -> io::Result<Limit> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Checks whether a process may change its limit on a resource so.
pub(crate) fn check_limit(_resource: i32, _before: Limit, _limit: Limit) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
