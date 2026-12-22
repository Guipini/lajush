//! Work a shell started with `&`: the programs that run in it, whether it is over, and what ends it. See `docs/file-tools.md`.

use std::cell::{Cell, RefCell};
use std::io;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;
use std::time::{Duration, Instant};

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::ExecutionContext;
use brush_core::jobs::{Job, JobState};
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

thread_local! {
    /// Changes with each program, subshell or pipeline that the shell on this thread waits for; no two threads ever have the same number.
    static CHILD: Cell<u64> = Cell::new(next_child());
    /// What [`CHILD`] was before a shell was copied, as long as nothing else has changed it since.
    static COPIED: Cell<Option<u64>> = const { Cell::new(None) };
    /// The work this thread does.
    static CURRENT: RefCell<Option<Arc<Work>>> = const { RefCell::new(None) };
    /// While [`look`] asks a job whose work it is: the answer.
    static ASKED: RefCell<Option<Option<Arc<Work>>>> = const { RefCell::new(None) };
}

/// Work that has an ID of [`FIRST_ID`] or above, for `kill` in any shell of this process.
static NAMED: Mutex<Vec<(i64, Weak<Work>)>> = Mutex::new(Vec::new());

fn next_child() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed)
}

/// Notes that the shell on this thread runs something bash has a process of its own for, and waits for it.
pub(crate) fn child() {
    CHILD.set(next_child());
    COPIED.set(None);
}

/// Notes that the shell on this thread is copied: for a subshell that it waits for, unless [`Work::new`] says that it is for a job.
pub(crate) fn copied() {
    let before = CHILD.replace(next_child());
    COPIED.set(Some(before));
}

/// The work of one job.
pub(crate) struct Work {
    state: Mutex<State>,
    changed: Notify,
    began: Instant,
    /// What [`CHILD`] was when it began.
    child: u64,
}

#[derive(Default)]
struct State {
    /// The programs started in it, with the time each started, for an ID may be used again.
    programs: Vec<(u32, Option<u64>)>,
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
    id: Option<i64>,
    /// `disown` took it off the shell's list.
    disowned: bool,
    /// `jobs` has shown it.
    shown: bool,
}

impl Work {
    /// Work that the shell on this thread starts now.
    pub(crate) fn new() -> Self {
        if let Some(before) = COPIED.take() {
            CHILD.set(before);
        }
        Self { state: Mutex::default(), changed: Notify::new(), began: Instant::now(), child: CHILD.get() }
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

    pub(crate) fn disown(&self) {
        self.state().disowned = true;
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

    /// Waits until a signal ends it. Looks on every wake, for the end of a program may wake the job before the word that it is ended does.
    pub(crate) async fn ended(&self) {
        let mut told = std::pin::pin!(self.until(|s| s.ended_by.is_some()));
        std::future::poll_fn(|cx| if self.ended_by().is_some() { Poll::Ready(()) } else { told.as_mut().poll(cx) }).await;
    }

    /// The ID this shell knows it by: its first program's where it is programs only, else a number of its own.
    /// @param shape: from [`crate::jobs::shape`].
    pub(crate) async fn id(self: &Arc<Self>, shape: Shape) -> i64 {
        if shape.programs > 0 {
            let started = self.until(|s| s.id.is_some() || s.first.is_some() || s.over || s.ended_by.is_some());
            let _ = tokio::time::timeout(START, started).await;
        }
        let mut state = self.state();
        if let Some(id) = state.id {
            return id;
        }
        let id = match state.first {
            Some(pid) if shape.programs > 0 => i64::from(pid),
            _ => {
                static GIVEN: AtomicI64 = AtomicI64::new(0);
                let id = FIRST_ID + i64::from(std::process::id() % PROCESSES) * STEP + GIVEN.fetch_add(4, Ordering::Relaxed) % STEP;
                let mut named = NAMED.lock().unwrap_or_else(PoisonError::into_inner);
                named.retain(|(_, work)| work.strong_count() > 0);
                named.push((id, Arc::downgrade(self)));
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

    /// Sends a signal to its programs, and ends the rest of it if the signal would end a shell. Programs that have all started answer for themselves.
    /// @param signal: the signal; 0 only asks whether it runs. @param shape: from [`crate::jobs::shape`]. @param send: sends a signal to a process.
    pub(crate) fn signal(&self, signal: i32, shape: Shape, send: impl Fn(u32, i32) -> io::Result<()>) -> io::Result<()> {
        let mut state = self.state();
        if state.over || state.ended_by.is_some() {
            return Err(io::ErrorKind::NotFound.into());
        }
        state.programs.retain(|&(pid, start)| crate::psub::live(pid, start));
        if signal != 0 {
            for job in state.timed.iter().filter_map(Weak::upgrade) {
                #[cfg(unix)]
                job.signal(signal.unsigned_abs());
                #[cfg(windows)]
                let _ = job.terminate(128 + signal.unsigned_abs());
            }
        }
        let mut sent = Ok(());
        for &(pid, _) in &state.programs {
            sent = sent.and(send(pid, signal).or_else(|e| if e.kind() == io::ErrorKind::PermissionDenied { Err(e) } else { Ok(()) }));
        }
        if signal != 0 && !HARMLESS.contains(&signal) && !(shape.programs > 0 && state.started >= shape.programs) {
            state.ended_by = Some(signal);
            state.end = Some(Instant::now());
            drop(state);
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
    CURRENT.with_borrow(Clone::clone)
}

/// Makes `work` this thread's until the answer is dropped. @param work: the work, if it is a job's.
pub(crate) fn enter(work: Option<Arc<Work>>) -> Place {
    Place(CURRENT.replace(work))
}

/// What a thread did before [`enter`].
pub(crate) struct Place(Option<Arc<Work>>);

impl Drop for Place {
    fn drop(&mut self) {
        CURRENT.set(self.0.take());
    }
}

/// Marks work as over when it is dropped, a panic included.
pub(crate) struct Ends(pub(crate) Arc<Work>);

impl Drop for Ends {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.over = true;
        state.end.get_or_insert_with(Instant::now);
        drop(state);
        self.0.changed.notify_waiters();
    }
}

/// Notes a program that this work started. @param work: the work. @param pid: the program.
/// @returns the signal to send to it at once, where one ended the work meanwhile.
pub(crate) fn started(work: &Work, pid: u32) -> Option<i32> {
    let mut state = work.state();
    if state.programs.len() >= 16 {
        state.programs.retain(|&(pid, start)| crate::psub::live(pid, start));
    }
    state.programs.push((pid, crate::job::process_start_time(pid)));
    state.first.get_or_insert(pid);
    state.started += 1;
    let ended = state.ended_by;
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
    named.iter().find(|(known, _)| *known == id).and_then(|(_, work)| work.upgrade())
}

/// Whether [`look`] asks: work then says who it is and does nothing else. @param work: the work polled.
pub(crate) fn answers(work: &Arc<Work>) -> bool {
    ASKED.with_borrow_mut(|asked| asked.as_mut().map(|answer| *answer = Some(Arc::clone(work))).is_some())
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
    ASKED.set(Some(None));
    let polled = job.poll_done();
    match (ASKED.take().flatten(), polled) {
        (Some(work), _) => Look::Work(work),
        (None, Ok(Some(result))) => Look::Over(result),
        (None, Ok(None)) if matches!(job.state, JobState::Done) => Look::Gone,
        (None, Ok(None)) => Look::Programs,
        (None, Err(e)) => Look::Over(Err(e)),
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
        self.0.execute(context).await
    }
}
