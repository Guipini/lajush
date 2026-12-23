//! Work a shell started with `&`: the programs that run in it, whether it is over, and what ends it. See `docs/file-tools.md`.

use std::any::Any;
use std::cell::Cell;
use std::io;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;
use std::time::{Duration, Instant};

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::ExecutionContext;
use brush_core::jobs::{Job, JobState};
use brush_core::signals::Signals;
use brush_core::tasks::JobInfo;
use brush_core::traps::TrapSignal;
use tokio::sync::Notify;

use crate::engine::Extensions;

/// The first ID of work that is no process: above every process ID of Linux, and none that Windows gives, for those are multiples of 4.
const FIRST_ID: i64 = (1 << 30) + 1;
/// How far the IDs of two lajush processes are apart, so that one kept in a file names no other work once its process is gone.
const STEP: i64 = 1 << 12;
/// How many processes have such a range of their own; every ID stays below 2^31.
const PROCESSES: u32 = 1 << 18;
/// How long an ID waits for the program that work starts with.
const START: Duration = Duration::from_secs(1);
/// Signals that end no program by themselves: `CHLD`, `CONT`, `STOP`, `TSTP`, `TTIN`, `TTOU`, `URG` and `WINCH`.
const HARMLESS: [i32; 8] = [17, 18, 19, 20, 21, 22, 23, 28];
const KILL: i32 = 9;
const CONT: i32 = 18;
/// Signals that stop a program: `STOP`, `TSTP`, `TTIN` and `TTOU`.
const STOPPING: [i32; 4] = [19, 20, 21, 22];
/// Signals that a stopped job is sent `CONT` with, as bash does, so that it acts on them: `HUP` and `TERM`.
const CONTINUING: [i32; 2] = [1, 15];

thread_local! {
    /// Changes with each program, subshell or pipeline that the shell on this thread waits for; no two threads ever have the same number.
    static CHILD: Cell<u64> = Cell::new(next_child());
    /// What [`CHILD`] was before a shell was copied, as long as nothing else has changed it since.
    static COPIED: Cell<Option<u64>> = const { Cell::new(None) };
}

/// What has an ID of [`FIRST_ID`] or above, for `kill` in any shell of this process: work, and subshells that asked for theirs.
static NAMED: Mutex<Vec<(i64, Named)>> = Mutex::new(Vec::new());

/// All work of this process that is not gone.
static ALL: Mutex<Vec<Weak<Work>>> = Mutex::new(Vec::new());

/// What such an ID stands for.
enum Named {
    Work(Weak<Work>),
    Shell(Weak<Signals>),
}

impl Named {
    fn is_gone(&self) -> bool {
        match self {
            Self::Work(work) => work.strong_count() == 0,
            Self::Shell(signals) => signals.strong_count() == 0,
        }
    }
}

/// Gives something an ID, and forgets what is gone. @param id: the ID. @param what: what it stands for.
fn name(id: i64, what: Named) {
    let mut named = NAMED.lock().unwrap_or_else(PoisonError::into_inner);
    named.retain(|(_, known)| !known.is_gone());
    named.push((id, what));
}

/// An ID that nothing has yet.
fn new_id() -> i64 {
    static GIVEN: AtomicI64 = AtomicI64::new(0);
    FIRST_ID + i64::from(std::process::id() % PROCESSES) * STEP + GIVEN.fetch_add(4, Ordering::Relaxed) % STEP
}

/// Gives a subshell that is no job its ID, on its first use of `$BASHPID`. @param signals: the subshell's.
pub(crate) fn subshell_id(signals: &Arc<Signals>) -> i64 {
    let id = new_id();
    name(id, Named::Shell(Arc::downgrade(signals)));
    id
}

fn next_child() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed)
}

/// Notes that the shell on this thread runs something bash has a process of its own for, and waits for it.
pub(crate) fn child() {
    CHILD.set(next_child());
    COPIED.set(None);
}

/// Notes that the shell on this thread is copied: for a subshell that it waits for, unless [`Work::start`] says that it is for a job.
pub(crate) fn copied() {
    let before = CHILD.replace(next_child());
    COPIED.set(Some(before));
}

/// The work of one job.
pub(crate) struct Work {
    shape: Shape,
    state: Mutex<State>,
    changed: Notify,
    began: Instant,
    /// What [`CHILD`] was when it began.
    child: u64,
    /// The signals of the shell that runs it.
    signals: Arc<Signals>,
}

#[derive(Default)]
struct State {
    /// The programs started in it, with the time each started, for an ID may be used again, and the process group it is in, if job control gave it one.
    programs: Vec<(u32, Option<u64>, Option<u32>)>,
    /// The first of them.
    first: Option<u32>,
    /// How many there have been.
    started: usize,
    /// What `timeout` runs in it: a signal goes to all of it, as GNU's `timeout` passes on the one it gets.
    timed: Vec<Weak<crate::job::Job>>,
    over: bool,
    /// When it was over, or a signal ended it.
    end: Option<Instant>,
    /// The signal that ended it.
    ended_by: Option<i32>,
    /// It ends at once, for its shell does not know the signal: a real-time one.
    cut: bool,
    id: Option<i64>,
    /// `disown` took it off the shell's list.
    disowned: bool,
    /// `jobs` has shown it.
    shown: bool,
    /// The signal that stopped it, until it goes on.
    stopped_by: Option<i32>,
}

impl Work {
    /// Work that the shell on this thread starts now. @param shape: from [`crate::jobs::shape`]. @param signals: those of the shell that runs it.
    pub(crate) fn start(shape: Shape, signals: Arc<Signals>) -> Arc<Self> {
        if let Some(before) = COPIED.take() {
            CHILD.set(before);
        }
        let work =
            Arc::new(Self { shape, state: Mutex::default(), changed: Notify::new(), began: Instant::now(), child: CHILD.get(), signals });
        let mut all = ALL.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|work| work.strong_count() > 0);
        all.push(Arc::downgrade(&work));
        work
    }

    /// Whether the shell on this thread waited for nothing since it started this. Until then `jobs` lists work that is over: when bash's shell
    /// next waits for a process, it hears of every other that ended, and its list loses them.
    pub(crate) fn is_new(&self) -> bool {
        self.child == CHILD.get()
    }

    /// Whether it was over before other work began. @param later: the other.
    pub(crate) fn is_before(&self, later: &Self) -> bool {
        self.state().end.is_some_and(|end| end <= later.began)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether nothing of it is left to run.
    pub(crate) fn is_over(&self) -> bool {
        let state = self.state();
        state.over || state.ended_by.is_some()
    }

    /// The signal that ended it, if one did.
    pub(crate) fn ended_by(&self) -> Option<i32> {
        self.state().ended_by
    }

    /// The signal that stopped it, if it is stopped.
    pub(crate) fn stopped_by(&self) -> Option<i32> {
        self.state().stopped_by
    }

    /// Notes that a program of it stopped or goes on. @param signal: what stopped it.
    pub(crate) fn program_stopped(&self, signal: Option<i32>) {
        self.state().stopped_by = signal;
        self.changed.notify_waiters();
    }

    pub(crate) fn disown(&self) {
        self.state().disowned = true;
        self.signals.disown();
    }

    pub(crate) fn is_disowned(&self) -> bool {
        self.state().disowned
    }

    /// Notes that `jobs` shows it. @returns whether it had before.
    pub(crate) fn show(&self) -> bool {
        std::mem::replace(&mut self.state().shown, true)
    }

    /// Waits until its state is as asked. Listens before it looks, so that a change between the two still wakes it. @param reached: whether it is.
    async fn until(&self, reached: impl Fn(&State) -> bool) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if reached(&self.state()) {
                return;
            }
            changed.await;
        }
    }

    /// Waits until nothing of it is left to run.
    pub(crate) async fn finished(&self) {
        self.until(|s| s.over || s.ended_by.is_some()).await;
    }

    /// Waits until nothing of it is left to run, or it is stopped. @returns the signal that stopped it.
    pub(crate) async fn finished_or_stopped(&self) -> Option<i32> {
        self.until(|s| s.over || s.ended_by.is_some() || s.stopped_by.is_some()).await;
        let state = self.state();
        state.stopped_by.filter(|_| !state.over && state.ended_by.is_none())
    }

    /// Waits until a signal ends it that its shell does not know. Looks on every wake, for the end of a program may wake the job before the word that it is ended does.
    pub(crate) async fn cut(&self) {
        let mut told = std::pin::pin!(self.until(|s| s.cut));
        std::future::poll_fn(|cx| if self.is_cut() { Poll::Ready(()) } else { told.as_mut().poll(cx) }).await;
    }

    pub(crate) fn is_cut(&self) -> bool {
        self.state().cut
    }

    /// The ID this shell knows it by: its first program's where it is programs only, else a number of its own.
    pub(crate) async fn id(self: &Arc<Self>) -> i64 {
        if self.shape.programs > 0 {
            let started = self.until(|s| s.id.is_some() || s.first.is_some() || s.over || s.ended_by.is_some());
            let _ = tokio::time::timeout(START, started).await;
        }
        let mut state = self.state();
        if let Some(id) = state.id {
            return id;
        }
        let id = match state.first {
            Some(pid) if self.shape.programs > 0 => i64::from(pid),
            _ => {
                let id = self.signals.id(new_id);
                name(id, Named::Work(Arc::downgrade(self)));
                id
            }
        };
        state.id = Some(id);
        id
    }

    /// The ID, if [`Work::id`] gave it one.
    pub(crate) fn given_id(&self) -> Option<i64> {
        self.state().id
    }

    /// Sends a signal to its programs, and ends the rest of it if the signal would end a shell; one with an `EXIT` trap, which may take a while, runs that first. A shell with a trap for the signal, or that leaves it to what it waits for, gets it alone, as in bash. Programs that have all started answer for themselves.
    /// @param signal: the signal; 0 only asks whether it runs. @param send: sends a signal to a process, or to a group as a negative number.
    pub(crate) fn signal(&self, signal: i32, send: impl Fn(i64, i32) -> io::Result<()>) -> io::Result<()> {
        let mut state = self.state();
        if state.over || state.ended_by.is_some() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let is_programs = self.shape.programs > 0 && state.started >= self.shape.programs;
        let trap = TrapSignal::try_from(signal).ok().filter(|_| signal != 0);
        // @param trap: the signal.
        let is_shells = |trap: &TrapSignal| !is_programs && (self.signals.handles(*trap) || self.signals.leaves_to_children(*trap));
        if let Some(trap) = trap.filter(is_shells) {
            drop(state);
            self.signals.send(trap);
            return Ok(());
        }
        state.programs.retain(|&(pid, start, _)| crate::psub::live(pid, start));
        if signal != 0 {
            for job in state.timed.iter().filter_map(Weak::upgrade) {
                #[cfg(unix)]
                job.signal(signal.unsigned_abs());
                #[cfg(windows)]
                let _ = job.terminate(128 + signal.unsigned_abs());
            }
        }
        let mut sent = Ok(());
        let mut ids: Vec<i64> =
            state.programs.iter().map(|&(pid, _, group)| group.map_or_else(|| pid.into(), |group| -i64::from(group))).collect();
        ids.dedup();
        for &id in &ids {
            sent = sent.and(send(id, signal).or_else(|e| if e.kind() == io::ErrorKind::PermissionDenied { Err(e) } else { Ok(()) }));
        }
        if signal == CONT || !is_programs && STOPPING.contains(&signal) {
            state.stopped_by = (signal != CONT).then_some(signal);
            self.signals.hold(signal != CONT);
            self.changed.notify_waiters();
        }
        let has_control = state.programs.iter().any(|(_, _, group)| group.is_some());
        if CONTINUING.contains(&signal) && (has_control || state.stopped_by.is_some()) {
            for id in ids {
                let _ = send(id, CONT);
            }
            state.stopped_by = None;
            self.signals.hold(false);
        }
        if signal != 0 && !HARMLESS.contains(&signal) && !is_programs {
            if signal == KILL || !self.signals.handles(TrapSignal::Exit) {
                state.ended_by = Some(signal);
                state.end = Some(Instant::now());
                state.cut = trap.is_none();
            }
            drop(state);
            if let Some(trap) = trap {
                self.signals.send(trap);
            }
            if self.ended_by().is_some() {
                self.signals.report_ended_by(signal);
            }
            self.changed.notify_waiters();
        }
        sent
    }
}

/// What a job is made of.
#[derive(Clone, Copy, Default)]
pub(crate) struct Shape {
    /// How many programs it is, where it is nothing else: 0 for a built-in, a function or anything of more than one step.
    pub(crate) programs: usize,
}

/// The work this thread does, if it is a job's.
pub(crate) fn current() -> Option<Arc<Work>> {
    crate::stop::Here::now().work
}

/// Marks work as over when it is dropped, a panic included.
pub(crate) struct Ends(pub(crate) Arc<Work>);

impl Drop for Ends {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.over = true;
        state.ended_by = state.ended_by.or_else(|| self.0.signals.ended_by().and_then(|signal| i32::try_from(signal).ok()));
        state.end.get_or_insert_with(Instant::now);
        drop(state);
        self.0.changed.notify_waiters();
    }
}

/// Notes a program that this work started. @param work: the work. @param pid: the program. @param group: the process group it is in, if job control gave it one.
/// @returns the signal to send to it at once, where one ended the work meanwhile.
pub(crate) fn started(work: &Work, pid: u32, group: Option<u32>) -> Option<i32> {
    let mut state = work.state();
    if state.programs.len() >= 16 {
        state.programs.retain(|&(pid, start, _)| crate::psub::live(pid, start));
    }
    state.programs.push((pid, crate::job::process_start_time(pid), group));
    state.first.get_or_insert(pid);
    state.started += 1;
    let ended = state.ended_by.or_else(|| work.signals.ending().and_then(|signal| i32::try_from(signal).ok()));
    drop(state);
    work.changed.notify_waiters();
    ended
}

/// Notes what `timeout` runs in this thread's work, if it does a job's. @param job: the processes.
pub(crate) fn timed(job: &Arc<crate::job::Job>) {
    if let Some(work) = current() {
        let mut state = work.state();
        state.timed.retain(|job| job.strong_count() > 0);
        state.timed.push(Arc::downgrade(job));
    }
}

/// Work by the ID that is no process's. @param id: the ID.
pub(crate) fn named(id: i64) -> Option<Arc<Work>> {
    let named = NAMED.lock().unwrap_or_else(PoisonError::into_inner);
    named.iter().filter(|(known, _)| *known == id).find_map(|(_, what)| if let Named::Work(work) = what { work.upgrade() } else { None })
}

/// Sends a signal to all work of a shell. @param root: the shell's signals. @param signal: the signal.
pub(crate) fn signal_all(root: &Arc<Signals>, signal: i32) {
    let all = ALL.lock().unwrap_or_else(PoisonError::into_inner).clone();
    for work in all.iter().filter_map(Weak::upgrade).filter(|work| Arc::ptr_eq(work.signals.root(), root)) {
        let _ = work.signal(signal, crate::kill::deliver);
    }
}

/// A subshell by its ID. @param id: the ID.
pub(crate) fn subshell(id: i64) -> Option<Arc<Signals>> {
    let named = NAMED.lock().unwrap_or_else(PoisonError::into_inner);
    named
        .iter()
        .filter(|(known, _)| *known == id)
        .find_map(|(_, what)| if let Named::Shell(signals) = what { signals.upgrade() } else { None })
}

/// Work, as the shell engine keeps it with its job: for `$!`, and for [`work_of`].
pub(crate) struct Known(pub(crate) Arc<Work>);

impl JobInfo for Known {
    fn process_id(&self) -> std::pin::Pin<Box<dyn Future<Output = Option<i64>> + Send + '_>> {
        Box::pin(async { Some(self.0.id().await) })
    }
}

/// @param info: what the shell engine keeps with a job. @returns the job's work.
pub(crate) fn work_of(info: &Arc<dyn JobInfo>) -> Option<Arc<Work>> {
    let known: &dyn Any = &**info;
    known.downcast_ref::<Known>().map(|known| Arc::clone(&known.0))
}

/// What a job of the shell's list is.
pub(crate) enum Look {
    /// Work of this module.
    Work(Arc<Work>),
    /// Programs that job control stopped and may have continued.
    Programs,
    /// Such programs, or work that was refused, now over: how it went.
    Over(Result<ExecutionResult, brush_core::Error>),
    /// Waited for before.
    Gone,
}

/// Looks at a job without waiting for it. @param job: the job.
pub(crate) fn look(job: &mut Job) -> Look {
    if matches!(job.state, JobState::Done) {
        return Look::Gone;
    }
    if let Some(work) = job.info().and_then(work_of) {
        return Look::Work(work);
    }
    match job.poll_done() {
        Ok(Some(result)) => Look::Over(result),
        Ok(None) if matches!(job.state, JobState::Done) => Look::Gone,
        Ok(None) => Look::Programs,
        Err(e) => Look::Over(Err(e)),
    }
}

/// A command that is a program where bash is the shell, so that bash waits for a process when it runs; here it is a builtin.
pub(crate) struct Program<B>(B);

impl<B: ParseArgs> ParseArgs for Program<B> {
    /// @param name: the command. @param content_type: what is asked for. @param options: how.
    fn content(name: &str, content_type: ContentType, options: &ContentOptions) -> Result<String, brush_core::Error> {
        B::content(name, content_type, options)
    }

    /// @param invocation: the command line.
    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        B::parse(invocation).map(Self)
    }
}

impl<B: Builtin<Extensions> + Send> Builtin<Extensions> for Program<B> {
    type Error = B::Error;

    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, Extensions>) -> Result<ExecutionResult, Self::Error> {
        child();
        let parent = Arc::clone(context.shell.signals());
        let result = self.0.execute(context).await;
        parent.child_ended();
        result
    }
}
