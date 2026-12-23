//! The shell's task spawner: every task brush starts runs on tokio's
//! blocking pool, never on an async worker thread.
//!
//! Audit of brush-core 0.6 (fork rev 0cb4ee9): `TaskSpawner::spawn` has
//! three call sites, all shell work that can busy-loop without yielding
//! (an asynchronous list, a coprocess body, a process-substitution
//! subshell), and `spawn_blocking` has four (a compound subshell, builtin
//! and function pipeline stages, a command substitution), which already
//! ran on the blocking pool. With the default spawner the first three ran
//! on the worker's two async threads, so two busy-loop background jobs
//! held both and starved the foreground's timers and any further job
//! (D-2, #24). Here both go to the blocking pool, where the operating
//! system preempts them, and the async threads stay free to drive timers
//! and I/O.
//!
//! Admission is fail-fast: at most [`crate::config::MAX_SHELL_TASKS`]
//! shell tasks are admitted per spawner family (one worker, or one
//! standalone shell), below the runtime's blocking-pool ceiling so other
//! blocking work keeps headroom. A task past the cap is rejected at once
//! with an error handle, never queued: a parent task can hold a permit
//! while it waits for a child, so waiting for admission could deadlock.
//! The rejected future is dropped immediately, so pipes and shell clones
//! it held are released even if nobody ever awaits its handle.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use brush_core::extensions::TaskSpawner;
use brush_core::signals::{Signals, Within};
use brush_core::tasks::TaskHandle;

use crate::background::{self, Ends, Work};
use crate::config;
use crate::stop::Here;

/// Starts brush's tasks on the blocking pool under one shared admission
/// cap. Clones share the cap: a worker's template shell and every request
/// shell cloned from it admit against the same count, so background work
/// left by one request counts against the next.
pub struct ShellTaskSpawner {
    inner: Arc<Admission>,
    /// The statuses of jobs this shell has waited for, by ID, for `wait` to answer again.
    waited: Mutex<HashMap<i64, u8>>,
}

impl Clone for ShellTaskSpawner {
    /// A shell that is made from another has none of its jobs.
    fn clone(&self) -> Self {
        background::copied();
        Self { inner: Arc::clone(&self.inner), waited: Mutex::default() }
    }
}

struct Admission {
    cap: usize,
    /// Tasks admitted and not yet finished, including any still queued
    /// on the blocking pool: the permit is taken before dispatch.
    active: AtomicUsize,
    /// Set when the shell's engine is stopped for good (the MCP core's in-process shell, [`crate::core_shell`]): a task ends where it waits or next looks ([`crate::stop`]) instead of running its next command, and no new task is admitted.
    /// `None` where a process ends the shell instead (the worker, the single-process run), so nothing there changes.
    stop: Option<Arc<StopGate>>,
    /// The blocking-pool threads running admitted tasks, named so a
    /// stopped engine can lower their priority (see `stop`).
    threads: Option<Arc<Mutex<Vec<u64>>>>,
}

/// A task thread's place in the registry, removed when the task ends.
struct ThreadPlace {
    threads: Arc<Mutex<Vec<u64>>>,
    id: u64,
}

impl Drop for ThreadPlace {
    fn drop(&mut self) {
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(place) = threads.iter().position(|id| *id == self.id) {
            threads.remove(place);
        }
    }
}

/// One admitted task's place, released when the task's closure ends,
/// panic included.
struct Permit {
    admission: Arc<Admission>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let previous = self.admission.active.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0, "admission permit released twice");
    }
}

impl Default for ShellTaskSpawner {
    fn default() -> Self {
        Self::new(config::DEFAULT_SHELL_TASKS)
    }
}

impl ShellTaskSpawner {
    /// A spawner for a shell that ends with its process. @param cap: how many shell tasks it admits at once.
    pub fn new(cap: usize) -> Self {
        assert!((1..=config::MAX_SHELL_TASKS).contains(&cap), "shell task cap {cap} out of range");
        Self { inner: Arc::new(Admission { cap, active: AtomicUsize::new(0), stop: None, threads: None }), waited: Mutex::default() }
    }

    /// A spawner for a shell that must be stoppable without ending the process. @param cap: how many shell tasks it admits at once.
    /// @param stop: once set, drops every admitted task that yields and admits no more. @param threads: gets the threads tasks run on.
    pub(crate) fn with_stop(cap: usize, stop: Arc<StopGate>, threads: Arc<Mutex<Vec<u64>>>) -> Self {
        assert!((1..=config::MAX_SHELL_TASKS).contains(&cap), "shell task cap {cap} out of range");
        Self {
            inner: Arc::new(Admission { cap, active: AtomicUsize::new(0), stop: Some(stop), threads: Some(threads) }),
            waited: Mutex::default(),
        }
    }

    /// A spawner for a shell that a command starts: what stops the command stops its tasks. @param here: what the command's thread does.
    pub(crate) fn within(here: &Here) -> Self {
        let gate = here.gate.clone();
        let inner = Admission { cap: config::DEFAULT_SHELL_TASKS, active: AtomicUsize::new(0), stop: gate, threads: None };
        Self { inner: Arc::new(inner), waited: Mutex::default() }
    }

    /// Notes how a job went. @param id: the job's ID. @param status: its status.
    pub(crate) fn remember(&self, id: i64, status: u8) {
        self.waited.lock().unwrap_or_else(PoisonError::into_inner).insert(id, status);
    }

    /// How a job went that was waited for before. @param id: the job's ID.
    pub(crate) fn remembered(&self, id: i64) -> Option<u8> {
        self.waited.lock().unwrap_or_else(PoisonError::into_inner).get(&id).copied()
    }

    /// Forgets how jobs went, as bash does after a `wait` for all of them.
    pub(crate) fn forget(&self) {
        self.waited.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }

    /// Whether this spawner's engine has been stopped for good.
    fn stopped(&self) -> bool {
        self.inner.stop.as_ref().is_some_and(|stop| stop.is_stopped())
    }

    /// Shell tasks admitted and not yet finished. The worker adds this to
    /// the runtime's async task count for its background-work accounting:
    /// blocking-pool tasks are not async tasks, so neither count alone
    /// sees all the work left running.
    pub fn active_count(&self) -> usize {
        self.inner.active.load(Ordering::Acquire)
    }

    /// Takes a permit if one is free; never waits.
    fn try_acquire(&self) -> Option<Permit> {
        self.inner.active.try_update(Ordering::AcqRel, Ordering::Acquire, |active| (active < self.inner.cap).then_some(active + 1)).ok()?;
        Some(Permit { admission: Arc::clone(&self.inner) })
    }

    /// Runs `work` on the blocking pool if admitted. On rejection the
    /// work is dropped here, at once, and the cap is returned for the
    /// error message.
    fn dispatch<T>(&self, work: impl FnOnce() -> T + Send + 'static) -> Result<tokio::task::JoinHandle<T>, usize>
    where
        T: Send + 'static,
    {
        if self.stopped() {
            drop(work);
            return Err(self.inner.cap);
        }
        let Some(permit) = self.try_acquire() else {
            drop(work);
            return Err(self.inner.cap);
        };
        let threads = self.inner.threads.clone();
        Ok(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _place = threads.map(|threads| {
                let id = crate::job::current_thread_id();
                threads.lock().unwrap_or_else(PoisonError::into_inner).push(id);
                ThreadPlace { threads, id }
            });
            work()
        }))
    }

    /// The handle of a task that does not start: an error each time it is asked. @param cap: the limit it is past; none where the engine has stopped.
    fn refused<T>(cap: Option<usize>) -> TaskHandle<T> {
        TaskHandle::from_future(std::future::poll_fn(move |_| {
            let kind = cap.map_or(brush_core::ErrorKind::Interrupted, |cap| {
                let why = format!("lajush: too many concurrent shell tasks (limit: {cap}); task not started");
                brush_core::ErrorKind::TaskError(Box::new(std::io::Error::new(std::io::ErrorKind::ResourceBusy, why)))
            });
            Poll::Ready(Err(kind.into()))
        }))
    }

    /// Drives a shell future on the blocking pool, where a stretch that never yields holds only its own thread. It looks first whether it is to stop, for the end of a program may wake it at that moment, and a
    /// job that a signal ended tells its other parts nothing, for they would report it. @param future: it. @param work: its job. @param whole: whether it is all of it.
    fn dispatch_future<F>(&self, future: F, work: Option<Arc<Work>>, whole: bool) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let runtime = tokio::runtime::Handle::current();
        let within = if whole { Within::default() } else { Within::now() };
        let here = Here { work: work.clone(), gate: self.inner.stop.clone(), within };
        let (job, part) = if whole { (work.clone(), None) } else { (None, Some(here.clone())) };
        let ends = job.clone().map(Ends);
        let run = move || {
            let _ends = ends;
            here.run(future, |whole| runtime.block_on(whole))
        };
        let handle = match self.dispatch(run) {
            Ok(join) => TaskHandle::from_future(async move {
                let mut join = std::pin::pin!(join);
                let mut silent = false;
                let done = std::future::poll_fn(|cx| {
                    if silent {
                        return Poll::Pending;
                    }
                    let done = join.as_mut().poll(cx);
                    silent = matches!(done, Poll::Ready(Ok(None))) && part.as_ref().is_some_and(Here::is_ended);
                    if silent { Poll::Pending } else { done }
                });
                match done.await.map_err(join_error)? {
                    Some(output) => Ok(output),
                    None => Err(brush_core::ErrorKind::Interrupted.into()),
                }
            }),
            Err(cap) => Self::refused((!self.stopped()).then_some(cap)),
        };
        match job {
            Some(job) => handle.with_info(Arc::new(background::Known(job))),
            None => handle,
        }
    }
}

/// Leaves a runtime as it is, for a process that ends next: stopping it would fail the `sleep`
/// of a job left behind, which then runs its next command. @param runtime: the shell's.
pub fn leave_runtime(runtime: tokio::runtime::Runtime) {
    std::mem::forget(runtime);
}

/// How often [`finish_in_background`] looks whether the work is done.
const WORK_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Ends the runtime of a shell that is done, in a process that lives on, once its background work has ended.
/// @param runtime: the shell's; @param spawner: admitted its tasks.
pub(crate) fn finish_in_background(runtime: tokio::runtime::Runtime, spawner: ShellTaskSpawner) {
    if crate::exec_core::background_work(runtime.metrics().num_alive_tasks(), &spawner) == 0 {
        return runtime.shutdown_background();
    }
    std::thread::spawn(move || {
        runtime.block_on(async {
            while crate::exec_core::background_work(tokio::runtime::Handle::current().metrics().num_alive_tasks(), &spawner) > 0 {
                tokio::time::sleep(WORK_POLL).await;
            }
        });
        runtime.shutdown_background();
    });
}

/// An engine's stop signal: a flag tasks can poll and a notification
/// that wakes them the moment it is set. The notification is the
/// point: polling lost the race against an external child being
/// killed, which woke its shell task into its next command before
/// the poll looked again (a timed-out command's background subshell
/// ran on). `notify_waiters` wakes every task waiting now; a task
/// that arrives later sees the flag first.
pub(crate) struct StopGate {
    stopped: AtomicBool,
    notify: tokio::sync::Notify,
}

impl StopGate {
    pub(crate) fn new() -> Self {
        Self { stopped: AtomicBool::new(false), notify: tokio::sync::Notify::new() }
    }

    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(crate) async fn wait(&self) {
        loop {
            // Register before looking, so a stop between the look
            // and the wait still wakes this task.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_stopped() {
                return;
            }
            notified.await;
        }
    }
}

/// What the shell is told of a task that did not end by itself. @param err: how it ended.
fn join_error(err: tokio::task::JoinError) -> brush_core::Error {
    if err.is_panic() {
        drop(err.into_panic());
        return brush_core::ErrorKind::TaskError(Box::new(Panicked)).into();
    }
    brush_core::ErrorKind::TaskError(Box::new(err)).into()
}

/// A shell task that panicked, for the task error its waiter gets.
#[derive(Debug)]
struct Panicked;

impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a shell task panicked")
    }
}

impl std::error::Error for Panicked {}

impl TaskSpawner for ShellTaskSpawner {
    /// @param future: a job of its own.
    fn spawn<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.dispatch_future(future, Some(Work::start(background::Shape::default(), Arc::default())), true)
    }

    /// @param future: the job. @param shell: starts it. @param command_line: its text. @param signals: those of the job's own shell.
    fn spawn_job<F, SE>(
        &self,
        future: F,
        shell: &brush_core::Shell<SE>,
        command_line: &str,
        signals: &Arc<Signals>,
    ) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
        SE: brush_core::extensions::ShellExtensions,
    {
        let work = Work::start(crate::jobs::shape(shell, command_line), Arc::clone(signals));
        self.dispatch_future(future, Some(work), true)
    }

    /// @param signals: those of the subshell.
    fn subshell_id(&self, signals: &Arc<Signals>) -> Option<i64> {
        Some(background::subshell_id(signals))
    }

    /// @param future: a part of the job that this thread does, if it does one.
    fn spawn_blocking<F>(&self, future: F) -> impl Future<Output = TaskHandle<F::Output>> + Send + use<F>
    where
        F: Future + Send + 'static,
        F::Output: Send + Sync + 'static,
    {
        background::child();
        // Admitted and dispatched now, so the caller may go on at once,
        // exactly as the default spawner's blocking path behaved.
        std::future::ready(self.dispatch_future(future, background::current(), false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(config::MAX_BLOCKING_THREADS)
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn cloned_spawners_share_admission() {
        let first = ShellTaskSpawner::new(1);
        let second = first.clone();
        let permit = first.try_acquire().unwrap();
        assert_eq!(second.active_count(), 1);
        assert!(second.try_acquire().is_none());
        drop(permit);
        assert_eq!(second.active_count(), 0);
        assert!(second.try_acquire().is_some());
    }

    #[test]
    fn separate_spawners_admit_independently() {
        let first = ShellTaskSpawner::new(1);
        let second = ShellTaskSpawner::new(1);
        let _permit = first.try_acquire().unwrap();
        assert!(second.try_acquire().is_some(), "no process-global admission state");
    }

    #[test]
    fn rejection_drops_the_work_at_once() {
        let spawner = ShellTaskSpawner::new(1);
        let _permit = spawner.try_acquire().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let result = spawner.dispatch(move || drop(tx));
        assert_eq!(result.err(), Some(1));
        assert!(
            matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected)),
            "rejected work released its captures immediately"
        );
    }

    #[test]
    fn a_panicking_task_releases_its_permit() {
        let spawner = ShellTaskSpawner::new(1);
        runtime().block_on(async {
            let join = spawner.dispatch(|| -> () { panic!("intentional task panic") }).unwrap();
            assert!(join.await.unwrap_err().is_panic());
        });
        assert_eq!(spawner.active_count(), 0);
        assert!(spawner.try_acquire().is_some());
    }

    #[test]
    fn a_detached_task_holds_its_permit_until_it_ends() {
        let spawner = ShellTaskSpawner::new(1);
        let (release, wait) = std::sync::mpsc::channel::<()>();
        runtime().block_on(async {
            let handle = spawner.spawn(async move {
                let _ = wait.recv();
                42
            });
            drop(handle);
            assert_eq!(spawner.active_count(), 1, "dropping the handle does not free the permit");
            assert!(spawner.try_acquire().is_none());
            release.send(()).unwrap();
            for _ in 0..200 {
                if spawner.active_count() == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        assert_eq!(spawner.active_count(), 0, "the permit is freed when the task ends");
    }

    #[test]
    fn a_thousand_short_tasks_leak_no_permits() {
        let spawner = ShellTaskSpawner::new(4);
        runtime().block_on(async {
            for _ in 0..250 {
                let mut handles = Vec::new();
                for _ in 0..4 {
                    handles.push(spawner.spawn(async { 42 }));
                }
                for handle in handles {
                    assert_eq!(handle.await.unwrap(), 42);
                }
                assert_eq!(spawner.active_count(), 0);
            }
        });
    }

    /// Tasks that never wait and never look whether they are to stop leave the timers alone.
    #[test]
    fn busy_tasks_do_not_starve_the_runtime_timer() {
        let spawner = ShellTaskSpawner::new(config::DEFAULT_SHELL_TASKS);
        runtime().block_on(async {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut busy = Vec::new();
            for _ in 0..8 {
                let stop = Arc::clone(&stop);
                busy.push(spawner.spawn(async move {
                    while !stop.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                }));
            }
            let start = std::time::Instant::now();
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(start.elapsed() < std::time::Duration::from_secs(1), "timer starved: {:?}", start.elapsed());
            assert_eq!(spawner.active_count(), 8);
            stop.store(true, Ordering::Relaxed);
            for handle in busy {
                handle.await.unwrap();
            }
            assert_eq!(spawner.active_count(), 0);
        });
    }

    #[test]
    fn a_rejected_future_errors_when_awaited() {
        let spawner = ShellTaskSpawner::new(1);
        let _permit = spawner.try_acquire().unwrap();
        runtime().block_on(async {
            let handle = spawner.spawn(async { 42 });
            let err = handle.await.unwrap_err();
            assert!(format!("{err:?}").contains("too many concurrent shell tasks") || format!("{err}").contains("task"), "{err}");
        });
    }
}
