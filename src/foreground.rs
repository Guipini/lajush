//! Programs that this process's shell waits for in the foreground. An interrupt that the system sends is left to them, as in bash: the terminal's reaches them too, and ends the shell only if it ended the last of them. Nothing here takes a lock, so that a signal's handler may ask.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// How many waits are under way.
static WAITS: AtomicU32 = AtomicU32::new(0);
/// Whether an interrupt came meanwhile.
static IS_INTERRUPTED: AtomicBool = AtomicBool::new(false);
/// Whether the shell has a `trap` for `INT`, and so gets it whatever it waits for.
static IS_TRAPPED: AtomicBool = AtomicBool::new(false);

/// Notes a wait for one more program.
pub(crate) fn begin() {
    WAITS.fetch_add(1, Ordering::AcqRel);
}

/// Notes that a wait is over. @param is_interrupted: whether an interrupt ended the program. @returns whether it is for the shell too.
pub(crate) fn end(is_interrupted: bool) -> bool {
    WAITS.fetch_sub(1, Ordering::AcqRel) == 1 && IS_INTERRUPTED.swap(false, Ordering::AcqRel) && is_interrupted
}

/// Notes whether the shell has a `trap` for `INT`. @param is_trapped: whether it has.
pub(crate) fn set_trapped(is_trapped: bool) {
    IS_TRAPPED.store(is_trapped, Ordering::Release);
}

/// Leaves an interrupt to the programs. @returns whether it is theirs.
pub(crate) fn interrupt() -> bool {
    let is_theirs = WAITS.load(Ordering::Acquire) > 0 && !IS_TRAPPED.load(Ordering::Acquire);
    if is_theirs {
        IS_INTERRUPTED.store(true, Ordering::Release);
    }
    is_theirs
}
