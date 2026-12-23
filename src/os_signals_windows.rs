//! Ctrl-C in the console of a process that runs one shell: the shell may have a `trap` for it, or wait for a program that sees to it.

use std::sync::{Arc, Condvar, Mutex, Once, PoisonError, Weak};
use std::time::Duration;

use brush_core::signals::{Signals, Source};
use brush_core::sys::signal::Signal;
use brush_core::traps::TrapSignal;
use windows_sys::Win32::System::Console::{CTRL_C_EVENT, SetConsoleCtrlHandler};

/// The shell that gets them.
static TO: Mutex<Weak<Signals>> = Mutex::new(Weak::new());

const INT: TrapSignal = TrapSignal::Signal(Signal::SIGINT);
/// How often Ctrl-C came, and how often when the last program began.
static COUNTS: Mutex<(u64, u64)> = Mutex::new((0, 0));
static CAME: Condvar = Condvar::new();
/// How long a program's end waits at most for the Ctrl-C that ended it: the console tells each process on a thread of its own.
const SETTLING: Duration = Duration::from_millis(100);

/// Passes Ctrl-C on to a shell from now on: once it sets a `trap` for `INT` or `EXIT`, and once it waits for a program. @param signals: the shell's.
pub(crate) fn pass_on(signals: &Arc<Signals>) {
    *TO.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(signals);
    crate::foreground::set_trapped(signals.handles(INT));
    signals.listen_to(Process);
}

/// Has the console tell this process of Ctrl-C.
fn take() {
    static TAKEN: Once = Once::new();
    // SAFETY: the handler is a function of this program, which stays.
    TAKEN.call_once(|| unsafe {
        SetConsoleCtrlHandler(Some(note), 1);
    });
}

/// What the console sends this process.
struct Process;

impl Source for Process {
    /// @param signal: what the shell has a trap for; @param is_set: whether it has, or no longer.
    fn trap_changed(&self, signal: TrapSignal, is_set: bool) {
        if signal == INT {
            crate::foreground::set_trapped(is_set);
        }
        if is_set && [INT, TrapSignal::Exit].contains(&signal) {
            take();
        }
    }

    fn wait_begins(&self) {
        crate::foreground::begin();
        take();
        let mut counts = COUNTS.lock().unwrap_or_else(PoisonError::into_inner);
        counts.1 = counts.0;
    }

    /// @param ended_by: the signal that ended the program.
    fn wait_ends(&self, ended_by: Option<i32>) -> bool {
        let is_interrupted = ended_by == Some(Signal::SIGINT as i32);
        if is_interrupted {
            let counts = COUNTS.lock().unwrap_or_else(PoisonError::into_inner);
            drop(CAME.wait_timeout_while(counts, SETTLING, |counts| counts.0 == counts.1));
        }
        crate::foreground::end(is_interrupted)
    }
}

/// The console's handler, which the system calls on a thread of its own. @param event: what happened. @returns whether the shell sees to it: if not, it ends the process.
unsafe extern "system" fn note(event: u32) -> i32 {
    if event != CTRL_C_EVENT {
        return 0;
    }
    let to = TO.lock().unwrap_or_else(PoisonError::into_inner).upgrade();
    let is_seen_to = crate::foreground::interrupt() || to.is_some_and(|to| to.interrupt());
    COUNTS.lock().unwrap_or_else(PoisonError::into_inner).0 += 1;
    CAME.notify_all();
    is_seen_to.into()
}
