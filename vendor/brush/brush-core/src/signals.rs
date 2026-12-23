//! Signals sent to a shell: they wait here until the shell runs their traps, or end it.
//!
//! A subshell is a task of its parent's process, so the operating system can't signal it alone.
//! What's sent to one by its [`Signals::id`] goes through here instead, as does what a shell
//! sends itself.

use std::cell::RefCell;
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock, PoisonError,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use tokio::sync::Notify;

use crate::{ExecutionControlFlow, ExecutionResult, error, sys::signal::Signal, traps::TrapSignal};

/// What brings a shell the signals that the system sends its process.
pub trait Source: Send + Sync {
    /// Is told that the shell handles or ignores a signal from now on, or no longer does.
    /// `EXIT` stands for its exit trap.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal.
    /// * `is_set` - Whether it handles or ignores it now.
    fn trap_changed(&self, signal: TrapSignal, is_set: bool);

    /// Is told that the shell waits for one more program in the foreground. From now on, an
    /// interrupt is left to those programs, unless the shell has a trap for it.
    fn wait_begins(&self);

    /// Is told that a wait for a program is over. Returns whether an interrupt ends the shell:
    /// one that arrived while it waited, and that ended the last program, too.
    ///
    /// # Arguments
    ///
    /// * `ended_by` - The signal that ended the program, if one did.
    fn wait_ends(&self, ended_by: Option<i32>) -> bool;
}

const INT: TrapSignal = TrapSignal::Signal(Signal::SIGINT);
const QUIT: TrapSignal = TrapSignal::Signal(Signal::SIGQUIT);

/// What a shell waits for that bash runs as processes of its own. An interrupt is left to them:
/// it ends the shell only if it ended one of them too, as the terminal's does.
#[derive(Default)]
struct Children {
    /// How many waits for them are under way.
    waits: u32,
    /// Whether an interrupt arrived meanwhile.
    is_interrupted: bool,
}

impl Children {
    /// Leaves an interrupt to them. Returns whether there are any.
    const fn interrupt(&mut self) -> bool {
        self.is_interrupted = self.waits > 0;
        self.is_interrupted
    }

    const fn begin(&mut self) {
        self.waits += 1;
    }

    /// Ends a wait. Returns whether it was the last, with an interrupt meanwhile.
    const fn end(&mut self) -> bool {
        self.waits -= 1;
        self.waits == 0 && std::mem::replace(&mut self.is_interrupted, false)
    }
}

/// A wait of a shell for some of its [`Children`], until it's dropped.
pub(crate) struct Waiting {
    signals: Arc<Signals>,
    /// The shell whose process the system signals along with the child, a program that runs in
    /// the foreground.
    root: Option<Arc<Signals>>,
    /// The signal that ended the child.
    ended_by: Option<i32>,
}

impl Waiting {
    /// Notes how a child ended. Where it's the last, an interrupt that arrived meanwhile ends
    /// the shell if it ended the child, too.
    ///
    /// # Arguments
    ///
    /// * `ended_by` - The signal that ended the child, if one did.
    pub const fn child_ended(&mut self, ended_by: Option<i32>) {
        self.ended_by = ended_by;
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let is_interrupted = locked(&self.signals.children).end();
        if is_interrupted && self.ended_by == Some(Signal::SIGINT as i32) {
            self.signals.end_by(INT);
        }
        if let Some(root) = &self.root
            && let Some(source) = root.source.get()
            && source.wait_ends(self.ended_by)
        {
            root.end_by(INT);
        }
    }
}

/// The signals sent to one shell.
#[derive(Default)]
pub struct Signals {
    /// The number the shell is known by.
    id: OnceLock<i64>,
    /// Those of the shell this one is a subshell of, however many levels up.
    root: Option<Arc<Self>>,
    /// What arrived and hasn't been acted on.
    pending: Mutex<Vec<TrapSignal>>,
    /// Whether `pending` holds anything.
    any: AtomicBool,
    /// The signals the shell handles or ignores, one bit each; bit 0 is its `EXIT` trap.
    handled: AtomicU64,
    /// Those of them the shell ignores.
    ignored: AtomicU64,
    /// The signal that ends the shell, from when it arrives until the shell leaves.
    ending: Mutex<Option<TrapSignal>>,
    /// The signal that ended the shell.
    ended_by: Mutex<Option<TrapSignal>>,
    /// How many signals have ended what the shell was running.
    endings: AtomicU32,
    /// What there is to say about jobs that signals ended.
    reports: Mutex<Vec<String>>,
    /// For a job: its parent's signals and its command line, to say which signal ended it.
    job: Mutex<Option<(Arc<Self>, String)>>,
    arrived: Notify,
    /// Whether the shell, a job, is stopped.
    is_held: AtomicBool,
    /// What goes on once it isn't.
    held: Mutex<Option<std::task::Waker>>,
    /// What the shell is waiting for.
    children: Mutex<Children>,
    /// Whether no other shell waits for this one, or for the one it's part of.
    is_apart: AtomicBool,
    source: OnceLock<Box<dyn Source>>,
}

thread_local! {
    /// The shells that what runs on this thread is part of, outermost first.
    static WITHIN: RefCell<Within> = RefCell::default();
}

/// The shells some work is part of: a shell, the subshell that one waits for, and so on. The
/// work is told to stop when a signal ends any of them.
///
/// A host that runs part of a command elsewhere, as [`crate::extensions::TaskSpawner`] does,
/// takes it along to learn of that.
#[derive(Clone, Debug, Default)]
pub struct Within(Vec<(Arc<Signals>, u32)>);

impl Within {
    /// Returns the shells that what runs on this thread is part of.
    pub fn now() -> Self {
        WITHIN.with_borrow(Clone::clone)
    }

    /// Adds other shells the work is part of.
    ///
    /// # Arguments
    ///
    /// * `other` - The others.
    pub fn extend(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    /// Returns whether a signal has ended one of the shells since the work began.
    pub fn is_told(&self) -> bool {
        self.0.iter().any(|(signals, endings)| {
            signals.endings.load(Ordering::Acquire) != *endings
                || (signals.has_pending() && signals.ending().is_some())
        })
    }

    /// Waits until [`Self::is_told`]; forever if the work isn't part of any shell.
    pub async fn told(&self) {
        let each = self.0.iter().map(|(signals, endings)| {
            Box::pin(signals.until(move || {
                let is_over = signals.endings.load(Ordering::Acquire) != *endings;
                (is_over || signals.ending().is_some()).then_some(())
            }))
        });
        if self.0.is_empty() {
            std::future::pending::<()>().await;
        } else {
            futures::future::select_all(each).await;
        }
    }
}

/// Returns whether a signal is ending a shell that what runs on this thread is part of. A
/// command that's busy without waiting for anything can ask now and then, and stop.
pub fn is_told_to_stop() -> bool {
    WITHIN.with_borrow(Within::is_told)
}

/// Marks this thread as running a shell's work, until it's dropped.
struct Entered;

impl Entered {
    fn new(signals: &Arc<Signals>, endings: u32) -> Self {
        WITHIN.with_borrow_mut(|within| within.0.push((Arc::clone(signals), endings)));
        Self
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        WITHIN.with_borrow_mut(|within| within.0.pop());
    }
}

impl std::fmt::Debug for Signals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signals")
            .field("id", &self.id)
            .field("pending", &self.pending)
            .finish_non_exhaustive()
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The bit of `handled` that stands for `signal`; 0 for one that no shell can handle.
fn bit(signal: TrapSignal) -> u64 {
    if matches!(
        signal,
        TrapSignal::Signal(Signal::SIGKILL | Signal::SIGSTOP)
    ) {
        return 0;
    }
    i32::try_from(signal)
        .ok()
        .and_then(|number| 1_u64.checked_shl(number.unsigned_abs()))
        .unwrap_or(0)
}

impl Signals {
    /// Returns the signals of a new subshell of the shell these are for.
    pub(crate) fn for_subshell(self: &Arc<Self>) -> Arc<Self> {
        Arc::new(Self {
            root: Some(Arc::clone(self.root())),
            is_apart: AtomicBool::new(self.is_apart.load(Ordering::Acquire)),
            ..Self::default()
        })
    }

    /// Returns the signals of the shell that isn't a subshell: those sent to `$$`.
    pub fn root(self: &Arc<Self>) -> &Arc<Self> {
        self.root.as_ref().unwrap_or(self)
    }

    /// Returns the number the shell is known by, calling `make` for it the first time.
    ///
    /// # Arguments
    ///
    /// * `make` - Returns the number to use.
    pub fn id(&self, make: impl FnOnce() -> i64) -> i64 {
        *self.id.get_or_init(make)
    }

    /// Notes that the shell learns of the end of something bash runs as a process of its own:
    /// a program, a subshell or a pipeline's stage. Its `CHLD` trap, if any, runs for each.
    pub fn child_ended(&self) {
        const CHLD: TrapSignal = TrapSignal::Signal(Signal::SIGCHLD);
        if self.handles(CHLD) {
            self.send(CHLD);
        }
    }

    /// Notes that the shell waits for children.
    pub(crate) fn wait_for_children(self: &Arc<Self>) -> Waiting {
        locked(&self.children).begin();
        Waiting {
            signals: Arc::clone(self),
            root: None,
            ended_by: None,
        }
    }

    /// Notes that the shell waits for a program, with a process that the system signals.
    pub(crate) fn wait_for_program(self: &Arc<Self>) -> Waiting {
        let mut waiting = self.wait_for_children();
        if !self.is_apart.load(Ordering::Acquire)
            && let Some(source) = self.root().source.get()
        {
            source.wait_begins();
            waiting.root = Some(Arc::clone(self.root()));
        }
        waiting
    }

    /// Returns whether the shell leaves a signal to what it's waiting for: an interrupt that it
    /// has no trap for.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal.
    pub fn leaves_to_children(&self, signal: TrapSignal) -> bool {
        signal == INT && !self.handles(INT) && locked(&self.children).waits > 0
    }

    /// Takes an interrupt that the system sent the process of the shell, and that isn't left to
    /// a program. Returns whether the shell sees to it: if not, it ends the process.
    pub fn interrupt(&self) -> bool {
        if self.handles(INT) {
            self.send(INT);
            return true;
        }
        let has_exit_trap = self.handles(TrapSignal::Exit);
        if has_exit_trap {
            self.end_by(INT);
        }
        has_exit_trap
    }

    /// Has a signal end the shell.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal.
    fn end_by(&self, signal: TrapSignal) {
        locked(&self.ending).get_or_insert(signal);
        self.any.store(true, Ordering::Release);
        self.arrived.notify_waiters();
    }

    /// Sends a signal to the shell. It runs the signal's trap once the command it's running
    /// is done, ends if it has none and the signal would end a process, or does nothing.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal.
    pub fn send(&self, signal: TrapSignal) {
        if self.ignored.load(Ordering::Acquire) & bit(signal) != 0 {
            return;
        }
        if !self.handles(signal) {
            // Bash ignores `QUIT`, but its subshells don't.
            let is_ignored = signal == QUIT && self.root.is_none();
            let is_left = signal == INT && locked(&self.children).interrupt();
            if ends_a_process(signal) && !is_ignored && !is_left {
                self.end_by(signal);
            }
            return;
        }
        let mut pending = locked(&self.pending);
        // Bash runs a trap once for however many of a signal arrived meanwhile, except
        // the one for children, which it runs for each.
        if !pending.contains(&signal) || signal == TrapSignal::Signal(Signal::SIGCHLD) {
            pending.push(signal);
        }
        drop(pending);
        self.any.store(true, Ordering::Release);
        self.arrived.notify_waiters();
    }

    /// Returns whether a signal has arrived that the shell hasn't acted on.
    pub fn has_pending(&self) -> bool {
        self.any.load(Ordering::Acquire)
    }

    /// Waits until a signal arrives that bash's `wait` stops for, and returns the first: any
    /// but `CHLD`.
    pub async fn arrived(&self) -> TrapSignal {
        self.until(|| self.first_arrived()).await
    }

    /// Returns the signal that [`Self::arrived`] would, if it has arrived.
    pub fn first_arrived(&self) -> Option<TrapSignal> {
        const CHLD: TrapSignal = TrapSignal::Signal(Signal::SIGCHLD);
        let ending = *locked(&self.ending);
        let first = || locked(&self.pending).iter().copied().find(|s| *s != CHLD);
        ending.or_else(first)
    }

    /// Returns the signal that's ending the shell, if one is, until the shell has begun to
    /// leave.
    pub fn ending(&self) -> Option<TrapSignal> {
        *locked(&self.ending)
    }

    /// Returns the signal that ended the shell, if one did.
    pub fn ended_by(&self) -> Option<TrapSignal> {
        *locked(&self.ended_by)
    }

    /// Returns whether the shell has a trap for the signal, or ignores it. `EXIT` stands for
    /// the shell's own exit trap.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal.
    pub fn handles(&self, signal: TrapSignal) -> bool {
        self.handled.load(Ordering::Acquire) & bit(signal) != 0
    }

    /// Has the shell get the signals that the system sends its process.
    ///
    /// # Arguments
    ///
    /// * `source` - What brings them.
    pub fn listen_to(&self, source: impl Source + 'static) {
        let _ = self.source.set(Box::new(source));
    }

    /// Stops the shell, a job, or has it go on: a stopped one runs nothing of its own, but a
    /// signal still ends it.
    ///
    /// # Arguments
    ///
    /// * `is_held` - Whether it's to stop.
    pub fn hold(&self, is_held: bool) {
        self.is_held.store(is_held, Ordering::Release);
        if !is_held && let Some(waker) = locked(&self.held).take() {
            waker.wake();
        }
    }

    /// Notes what the shell does about a signal.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal.
    /// * `handler` - The command it runs for it: an empty one ignores it, and without one the
    ///   signal does what it does to any process.
    pub(crate) fn set_handler(&self, signal: TrapSignal, handler: Option<&str>) {
        let bit = bit(signal);
        if bit == 0 {
            return;
        }
        if handler == Some("") {
            self.ignored.fetch_or(bit, Ordering::AcqRel);
        } else {
            self.ignored.fetch_and(!bit, Ordering::AcqRel);
        }
        if handler.is_some() {
            self.handled.fetch_or(bit, Ordering::AcqRel);
        } else {
            self.handled.fetch_and(!bit, Ordering::AcqRel);
        }
        if let Some(source) = self.source.get() {
            source.trap_changed(signal, handler.is_some());
        }
    }

    /// Notes that the shell is a job.
    ///
    /// # Arguments
    ///
    /// * `parent` - The signals of the shell that started it.
    /// * `command_line` - Its command line.
    pub(crate) fn is_job_of(&self, parent: Arc<Self>, command_line: String) {
        *locked(&self.job) = Some((parent, command_line));
        self.stands_apart();
    }

    /// Notes that no other shell waits for this one: it runs in the background, or another
    /// reads what it writes. An interrupt isn't left to its programs then.
    pub(crate) fn stands_apart(&self) {
        self.is_apart.store(true, Ordering::Release);
    }

    /// Has nothing said if a signal ends the shell, a job that its parent disowned.
    pub fn disown(&self) {
        locked(&self.job).take();
    }

    /// Has the parent of the shell, a job, say that a signal ended it once the command the
    /// parent is running is done. It says so once, and as bash not of `TERM`, `INT` and `PIPE`.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal's number.
    pub fn report_ended_by(&self, signal: i32) {
        let Some((parent, command_line)) = locked(&self.job).take() else {
            return;
        };
        if signal != Signal::SIGTERM as i32
            && let Some(description) = describe(signal)
        {
            let _pending = locked(&parent.pending);
            locked(&parent.reports).push(format!("{description}: {command_line}"));
            parent.any.store(true, Ordering::Release);
        }
    }

    /// Takes what there is to say.
    pub(crate) fn take_reports(&self) -> Vec<String> {
        std::mem::take(&mut locked(&self.reports))
    }

    /// Takes the next signal to act on: one that ends the shell first, then by number.
    ///
    /// # Arguments
    ///
    /// * `leaves_children` - Whether to leave the ends of children for later.
    pub(crate) fn take(&self, leaves_children: bool) -> Option<Taken> {
        const CHLD: TrapSignal = TrapSignal::Signal(Signal::SIGCHLD);
        let ending = locked(&self.ending).take();
        if let Some(signal) = ending {
            *locked(&self.ended_by) = Some(signal);
            self.endings.fetch_add(1, Ordering::AcqRel);
            return Some(Taken::Ends(signal));
        }
        let mut pending = locked(&self.pending);
        let is_left = |signal: &TrapSignal| leaves_children && *signal == CHLD;
        let first = pending
            .iter()
            .copied()
            .filter(|signal| !is_left(signal))
            .min_by_key(|signal| signal.number());
        let times = pending.iter().filter(|s| Some(**s) == first).count();
        pending.retain(|signal| Some(*signal) != first);
        if pending.iter().all(is_left) && locked(&self.reports).is_empty() {
            self.any.store(false, Ordering::Release);
        }
        drop(pending);
        first.map(|signal| Taken::Runs(signal, times))
    }

    /// Runs a subshell's body until it's done, or a signal ends it.
    ///
    /// # Arguments
    ///
    /// * `body` - Runs the body.
    pub(crate) async fn run<F>(self: &Arc<Self>, body: F) -> Result<ExecutionResult, error::Error>
    where
        F: Future<Output = Result<ExecutionResult, error::Error>>,
    {
        use futures::FutureExt as _;

        // A host may end a command that's busy in this process by unwinding out of it.
        let mut body = std::pin::pin!(std::panic::AssertUnwindSafe(body).catch_unwind());
        let endings = self.endings.load(Ordering::Acquire);
        let mut body = std::future::poll_fn(|cx| {
            if self.is_held.load(Ordering::Acquire) {
                *locked(&self.held) = Some(cx.waker().clone());
                // It may have been let go in between.
                if self.is_held.load(Ordering::Acquire) {
                    return std::task::Poll::Pending;
                }
            }
            let _entered = Entered::new(self, endings);
            body.as_mut().poll(cx)
        });
        let ended = self.until(|| self.ending());
        tokio::select! {
            biased;
            result = &mut body => match result {
                Ok(result) => result,
                Err(_) if self.ending().is_some() => Ok(ExecutionResult::success()),
                Err(panic) => std::panic::resume_unwind(panic),
            },
            _ = ended => Ok(ExecutionResult::success()),
        }
    }

    /// Waits until `look` finds something. Listens before it looks, so that nothing that
    /// happens between the two is missed.
    async fn until<T>(&self, look: impl Fn() -> Option<T>) -> T {
        loop {
            let arrived = self.arrived.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            if let Some(found) = look() {
                return found;
            }
            arrived.await;
        }
    }
}

/// What a shell does about a signal.
pub(crate) enum Taken {
    /// Runs its trap, as many times.
    Runs(TrapSignal, usize),
    /// Ends.
    Ends(TrapSignal),
}

/// Returns the result of a shell that a signal ends.
pub(crate) fn ended(signal: TrapSignal) -> ExecutionResult {
    let mut result = ExecutionResult::new(status_of(signal));
    result.next_control_flow = ExecutionControlFlow::ExitShell;
    result
}

/// Returns what bash says of a program or subshell that the signal ended, if it says anything.
///
/// # Arguments
///
/// * `signal` - The signal's number.
pub(crate) fn describe(signal: i32) -> Option<&'static str> {
    Some(match Signal::try_from(signal).ok()? {
        Signal::SIGINT | Signal::SIGPIPE => return None,
        Signal::SIGHUP => "Hangup",
        Signal::SIGQUIT => "Quit",
        Signal::SIGILL => "Illegal instruction",
        Signal::SIGTRAP => "Trace/breakpoint trap",
        Signal::SIGABRT => "Aborted",
        Signal::SIGBUS => "Bus error",
        Signal::SIGFPE => "Floating point exception",
        Signal::SIGKILL => "Killed",
        Signal::SIGUSR1 => "User defined signal 1",
        Signal::SIGSEGV => "Segmentation fault",
        Signal::SIGUSR2 => "User defined signal 2",
        Signal::SIGALRM => "Alarm clock",
        Signal::SIGTERM => "Terminated",
        Signal::SIGXCPU => "CPU time limit exceeded",
        Signal::SIGXFSZ => "File size limit exceeded",
        Signal::SIGVTALRM => "Virtual timer expired",
        Signal::SIGPROF => "Profiling timer expired",
        Signal::SIGSYS => "Bad system call",
        signal => signal.as_str(),
    })
}

/// Returns the status of a process that a signal ended.
pub fn status_of(signal: TrapSignal) -> u8 {
    u8::try_from(signal.number().saturating_add(128)).unwrap_or(u8::MAX)
}

/// Returns whether a signal ends a process that has no handler for it. One that would stop
/// it does nothing to a shell here, which can't be stopped alone.
const fn ends_a_process(signal: TrapSignal) -> bool {
    match signal {
        TrapSignal::Signal(signal) => !matches!(
            signal,
            Signal::SIGCHLD
                | Signal::SIGCONT
                | Signal::SIGURG
                | Signal::SIGWINCH
                | Signal::SIGSTOP
                | Signal::SIGTSTP
                | Signal::SIGTTIN
                | Signal::SIGTTOU
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TERM: TrapSignal = TrapSignal::Signal(Signal::SIGTERM);
    const CHLD: TrapSignal = TrapSignal::Signal(Signal::SIGCHLD);

    #[test]
    fn a_signal_without_a_trap_ends_the_shell_or_does_nothing() {
        let signals = Signals::default();
        signals.send(CHLD);
        assert!(!signals.has_pending());
        signals.send(TERM);
        assert!(matches!(signals.take(false), Some(Taken::Ends(TERM))));
        assert_eq!(signals.ended_by(), Some(TERM));
    }

    #[test]
    fn a_trap_runs_once_but_for_each_child() {
        let signals = Signals::default();
        signals.set_handler(TERM, Some("trap"));
        signals.set_handler(CHLD, Some("trap"));
        for signal in [CHLD, TERM, CHLD, TERM] {
            signals.send(signal);
        }
        let mut taken = vec![];
        while let Some(Taken::Runs(signal, times)) = signals.take(false) {
            taken.push((signal, times));
        }
        assert_eq!(taken, [(TERM, 1), (CHLD, 2)]);
        assert!(!signals.has_pending());
        signals.send(CHLD);
        assert!(signals.take(true).is_none());
        assert!(
            !signals.has_pending(),
            "it's left for when the next child ends"
        );
        assert!(matches!(signals.take(false), Some(Taken::Runs(CHLD, 1))));
        signals.set_handler(TERM, Some(""));
        signals.send(TERM);
        assert!(!signals.has_pending());
    }

    #[test]
    fn an_interrupt_is_left_to_what_the_shell_waits_for() {
        let signals = Arc::new(Signals::default());
        for (ended_by, ends) in [(None, false), (Some(15), false), (Some(2), true)] {
            let mut waiting = signals.wait_for_children();
            assert!(signals.leaves_to_children(INT));
            signals.send(INT);
            assert!(!signals.has_pending());
            waiting.child_ended(ended_by);
            drop(waiting);
            assert_eq!(signals.ending() == Some(INT), ends, "{ended_by:?}");
        }
        let signals = Arc::new(Signals::default());
        signals.send(INT);
        assert_eq!(signals.ending(), Some(INT), "it waits for nothing");
    }

    #[test]
    fn an_interrupt_of_an_earlier_wait_is_forgotten() {
        let signals = Arc::new(Signals::default());
        let waiting = signals.wait_for_children();
        signals.send(INT);
        drop(waiting);
        signals.wait_for_children().child_ended(Some(2));
        assert_eq!(signals.ending(), None);
    }

    #[test]
    fn an_interrupt_of_the_process_is_left_to_programs_in_the_foreground() {
        struct Told(Arc<Mutex<Vec<String>>>);
        impl Source for Told {
            fn trap_changed(&self, signal: TrapSignal, is_set: bool) {
                locked(&self.0).push(format!("{signal} {is_set}"));
            }
            fn wait_begins(&self) {
                locked(&self.0).push("begins".to_owned());
            }
            fn wait_ends(&self, ended_by: Option<i32>) -> bool {
                locked(&self.0).push(format!("ends {ended_by:?}"));
                ended_by == Some(2)
            }
        }
        let main = Arc::new(Signals::default());
        let told = Arc::default();
        main.listen_to(Told(Arc::clone(&told)));
        let job = main.for_subshell();
        job.stands_apart();
        drop(job.for_subshell().wait_for_program());
        drop(main.for_subshell().wait_for_program());
        assert_eq!(*locked(&told), ["begins", "ends None"]);
        assert!(!main.interrupt(), "nothing sees to it");
        main.for_subshell().wait_for_program().child_ended(Some(2));
        assert_eq!(main.ending(), Some(INT));
        main.set_handler(INT, Some("x"));
        assert!(main.interrupt());
        main.set_handler(INT, None);
        assert_eq!(locked(&told)[4..], ["SIGINT true", "SIGINT false"]);
    }

    #[test]
    fn only_subshells_heed_quit() {
        let main = Arc::new(Signals::default());
        let subshell = main.for_subshell();
        main.send(QUIT);
        subshell.send(QUIT);
        assert_eq!((main.ending(), subshell.ending()), (None, Some(QUIT)));
    }

    #[tokio::test]
    async fn a_held_shell_runs_nothing_until_it_goes_on_or_ends() {
        let signals = Arc::new(Signals::default());
        let ran = AtomicBool::new(false);
        let body = async {
            ran.store(true, Ordering::Release);
            Ok(ExecutionResult::new(3))
        };
        signals.hold(true);
        let mut run = std::pin::pin!(signals.run(body));
        assert!(futures::poll!(run.as_mut()).is_pending());
        assert!(!ran.load(Ordering::Acquire));
        signals.hold(false);
        assert_eq!(
            run.await.map(|result| u8::from(result.exit_code)).ok(),
            Some(3)
        );

        signals.hold(true);
        let mut run = std::pin::pin!(signals.run(std::future::pending()));
        assert!(futures::poll!(run.as_mut()).is_pending());
        signals.send(TERM);
        assert!(run.await.is_ok());
        assert_eq!(signals.ending(), Some(TERM));
    }
}
