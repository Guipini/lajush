//! Startup stage timestamps, env-gated (`LAJUSH_STARTUP_TRACE`).
//!
//! Set `LAJUSH_STARTUP_TRACE=1` to print one line per stage to standard
//! error: `lajush-trace <ms> <stage>`, where `<ms>` is the time since the
//! first mark in this process. The marks split a cold `lajush run` into
//! its stages (process entry, shim, session spawn, worker init, shell
//! build, first request, session teardown) so startup work can be profiled
//! on a real build instead of guessed at.
//!
//! Off by default: when the variable is unset or anything but `1`, each
//! mark costs one atomic load and nothing else, and no output is written.
//! The worker's standard error is the null device under a session, so a
//! traced `lajush run` also needs the session to inherit the worker's
//! stderr while tracing (see [`crate::session`]): that only happens while
//! tracing is on, never in production.

use std::sync::OnceLock;
use std::time::Instant;

/// The variable that turns tracing on, and the only value that does.
pub const VAR: &str = "LAJUSH_STARTUP_TRACE";

/// Whether tracing is on in this process, read once.
fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| enabled_from(std::env::var(VAR).ok().as_deref()))
}

/// Whether `value` turns tracing on: exactly `"1"`.
fn enabled_from(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Whether tracing is on; for callers that change behaviour while tracing
/// (the session's worker stderr), not just for [`mark`].
pub fn is_enabled() -> bool {
    enabled()
}

/// The instant of the first mark in this process, the zero of the trace.
fn start() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Prints one trace line for `stage` when tracing is on, nothing otherwise.
/// The line goes out in a single `write`, so the marks of two processes
/// sharing one standard error cannot interleave mid-line: a short write to
/// a pipe is atomic up to `PIPE_BUF`, while `eprintln!` could split the
/// line and garble it, as two marks printed at once did.
pub fn mark(stage: &str) {
    if enabled() {
        let line = format!("lajush-trace {:.3} {stage}\n", start().elapsed().as_secs_f64() * 1000.0);
        // SAFETY: plain arguments; the write is one call, and a failure
        // here is diagnostic only.
        unsafe {
            libc::write(2, line.as_ptr().cast(), line.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_turns_tracing_on() {
        assert!(enabled_from(Some("1")));
        for off in [None, Some(""), Some("0"), Some("yes"), Some("true"), Some(" 1"), Some("1 ")] {
            assert!(!enabled_from(off), "{off:?} must not turn tracing on");
        }
    }

    #[test]
    fn a_mark_with_tracing_off_prints_nothing_and_does_not_panic() {
        // Tracing is off unless the test process sets the variable (the
        // suite never does): the mark must be a silent no-op.
        assert!(!enabled_from(std::env::var(VAR).ok().as_deref()));
        mark("test-mark");
    }
}
