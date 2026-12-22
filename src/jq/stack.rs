//! Room for filters and values nested as deep as they like: what no longer fits on a thread's stack goes on in a thread of its own, while the first one waits.

use std::cell::Cell;

use super::value::{apart, telling_apart};

/// How much of the stack it starts on a filter may use; the threads that run built-ins have more than twice that.
const FIRST: usize = 384 * 1024;
/// The stack of each further thread. Only what is used of it takes memory.
const NEXT: usize = 256 * 1024 * 1024;
/// How many further threads may wait for one another.
const THREADS: usize = 4;
/// What is left for the steps between two looks.
const SPARE: usize = 128 * 1024;

thread_local! {
    /// The lowest address this thread's stack may reach here; 0 before a filter runs.
    static FLOOR: Cell<usize> = const { Cell::new(0) };
    /// How many threads wait for this one.
    static WAITING: Cell<usize> = const { Cell::new(0) };
}

/// @returns about where this thread's stack ends now.
#[inline(always)]
fn here() -> usize {
    let mark = 0u8;
    std::ptr::from_ref(&mark).addr()
}

/// @param body: what to run with room measured from here. @returns its result.
pub(super) fn enter<T>(body: impl FnOnce() -> T) -> T {
    /// Puts the floor back, even if the body panics.
    struct Restore(usize);
    impl Drop for Restore {
        fn drop(&mut self) {
            FLOOR.set(self.0);
        }
    }
    let _restore = Restore(FLOOR.replace(here().saturating_sub(FIRST)));
    body()
}

/// @param body: a step that may call itself. @returns its result, or `None` if there is no room left at all.
#[inline(always)]
pub(super) fn roomy<T>(body: impl FnOnce() -> T) -> Option<T> {
    if here() > FLOOR.get() { Some(body()) } else { grow(body) }
}

/// What is handed to the next thread and back.
struct Handed<T>(T);

// SAFETY: the thread that hands it over waits until the other has ended, so only one of them ever uses it.
unsafe impl<T> Send for Handed<T> {}

/// @param body: what to run on a new stack. @returns its result, or `None` if that cannot be had.
#[cold]
#[inline(never)]
pub(super) fn grow<T>(body: impl FnOnce() -> T) -> Option<T> {
    crate::stop::check();
    let waiting = WAITING.get();
    let on = apart();
    if waiting == THREADS {
        return None;
    }
    let body = Handed(body);
    let what = crate::stop::Here::now();
    std::thread::scope(|scope| {
        let run = move || {
            let body = body;
            let _before = what.enter();
            FLOOR.set(here() - NEXT + SPARE);
            WAITING.set(waiting + 1);
            Handed(telling_apart(on, body.0))
        };
        match std::thread::Builder::new().stack_size(NEXT).spawn_scoped(scope, run).ok()?.join() {
            Ok(result) => Some(result.0),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}
