//! Startup stage timestamps, env-gated (`LAJUSH_STARTUP_TRACE`).
//!
//! Set `LAJUSH_STARTUP_TRACE=1` to print one line per stage to standard
//! error: `lajush-trace <ms> pid=<pid> epoch_ms=<epoch> <stage>`, where
//! `<ms>` is the time since the first mark in this process (a monotonic
//! clock, for same-process durations) and `<epoch>` is the wall-clock
//! Unix time in milliseconds. The epoch is the common clock that lines
//! the parent's marks up with an executed worker's: on Windows the worker
//! is a fresh process whose monotonic zero is its own, so without the
//! epoch the two traces cannot be merged into one timeline (#26 P0).
//! Wall-clock adjustments can distort cross-process intervals; a reader
//! must flag a negative or inconsistent interval, never clamp it away.
//! The marks split a cold `lajush run` into its stages (process entry,
//! shim, session spawn, worker init, shell build, first request, session
//! teardown) so startup work can be profiled on a real build instead of
//! guessed at.
//!
//! Off by default: when the variable is unset or anything but `1`, each
//! mark costs one atomic load and nothing else, and no output is written.
//! The worker's standard error is the null device under a session, so a
//! traced `lajush run` also needs the session to inherit the worker's
//! stderr while tracing (see [`crate::session`]): that only happens while
//! tracing is on, never in production.

use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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

/// Wall-clock Unix time in milliseconds, the cross-process clock. Zero
/// when the system clock is before the epoch (never in practice): the
/// mark still prints, and a reader sees the interval as inconsistent.
fn epoch_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// One trace line: monotonic milliseconds in this process, the process
/// id, wall-clock epoch milliseconds, then the stage name last, so a
/// reader can split the line and take the final field as the stage.
fn format_line(elapsed_ms: f64, pid: u32, epoch_ms: f64, stage: &str) -> String {
    format!("lajush-trace {elapsed_ms:.3} pid={pid} epoch_ms={epoch_ms:.3} {stage}\n")
}

/// Prints one trace line for `stage` when tracing is on, nothing otherwise.
/// The line goes out in a single direct write (see [`write_direct`]), so
/// in the usual case (a short line to a pipe, atomic up to `PIPE_BUF`)
/// the marks of two processes sharing one standard error do not
/// interleave mid-line, as split `eprintln!` writes once garbled them.
pub fn mark(stage: &str) {
    if enabled() {
        let line = format_line(start().elapsed().as_secs_f64() * 1000.0, std::process::id(), epoch_ms(), stage);
        write_direct(line.as_bytes());
    }
}

/// Writes `bytes` to standard error in one call, bypassing the standard
/// library's stderr lock. Best-effort only: a partial write or `EINTR`
/// drops the rest without a retry, and the `PIPE_BUF` guarantee does not
/// cover a file or a terminal. This is diagnostics, never output a
/// caller may rely on.
///
/// Bypassing the lock is load-bearing in a single-process `lajush run`
/// (#26 C2): the waiting thread holds the stderr lock for the whole run,
/// so a mark from the execution thread through `eprint!` waited on it
/// until the ready deadline and the run failed with 125 — in the worker
/// the same mark was in another process, with a lock of its own.
// The count cast is to the platform's `size_t`, so it is only redundant
// where that is `usize` itself.
#[cfg_attr(unix, allow(clippy::unnecessary_cast))]
pub fn write_direct(bytes: &[u8]) {
    #[cfg(unix)]
    // SAFETY: plain arguments; the write is one call, and a failure
    // here is diagnostic only.
    unsafe {
        libc::write(2, bytes.as_ptr().cast(), bytes.len() as _);
    }
    #[cfg(windows)]
    crate::job::write_stderr_direct(bytes);
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::Write;
        let _ = std::io::stderr().write_all(bytes);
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

    /// The v2 line (#26 P0): monotonic ms first (as v1), then pid and
    /// epoch for cross-process alignment, stage last. A reader splitting
    /// on whitespace recovers every field; the stage is the final field,
    /// never field three as in v1.
    #[test]
    fn a_trace_line_carries_pid_epoch_and_stage_last() {
        let line = format_line(1.25, 4242, 1_767_000_000_123.5, "worker-ready");
        assert_eq!(line, "lajush-trace 1.250 pid=4242 epoch_ms=1767000000123.500 worker-ready\n");
        let fields: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(fields.len(), 5);
        assert_eq!(fields[0], "lajush-trace");
        assert_eq!(fields[4], "worker-ready");
    }

    /// The epoch clock is a real wall clock: a sane, increasing Unix time
    /// in milliseconds, so parent and worker marks share one timeline.
    #[test]
    fn the_epoch_clock_is_a_sane_wall_clock() {
        let a = epoch_ms();
        let b = epoch_ms();
        assert!(a > 1_700_000_000_000.0, "epoch_ms {a} is not a current wall clock");
        assert!(b >= a, "epoch_ms went backwards: {a} then {b}");
    }
}
