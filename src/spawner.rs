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

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use brush_core::extensions::TaskSpawner;
use brush_core::tasks::TaskHandle;

use crate::config;

/// Starts brush's tasks on the blocking pool under one shared admission
/// cap. Clones share the cap: a worker's template shell and every request
/// shell cloned from it admit against the same count, so background work
/// left by one request counts against the next.
#[derive(Clone)]
pub struct ShellTaskSpawner {
    inner: Arc<Admission>,
}

struct Admission {
    cap: usize,
    /// Tasks admitted and not yet finished, including any still queued
    /// on the blocking pool: the permit is taken before dispatch.
    active: AtomicUsize,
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
    /// A spawner admitting at most `cap` shell tasks at once.
    pub fn new(cap: usize) -> Self {
        assert!((1..=config::MAX_SHELL_TASKS).contains(&cap), "shell task cap {cap} out of range");
        Self { inner: Arc::new(Admission { cap, active: AtomicUsize::new(0) }) }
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
        let Some(permit) = self.try_acquire() else {
            drop(work);
            return Err(self.inner.cap);
        };
        Ok(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        }))
    }

    /// The handle for a task admitted under the cap: its output, or a
    /// task error if it panicked. Dropping the handle does not stop the
    /// task (a running blocking task cannot be aborted); the permit is
    /// held by the task itself until it ends.
    fn handle<T>(join: tokio::task::JoinHandle<T>) -> TaskHandle<T>
    where
        T: Send + 'static,
    {
        TaskHandle::from_future(async move { join.await.map_err(join_error) })
    }

    /// The handle for a rejected task: an error as soon as it is awaited,
    /// which for a background job is when it is waited for.
    fn rejected<T>(cap: usize) -> TaskHandle<T> {
        // The future captures only the cap, so it is `Sync` whatever `T`
        // is; a ready `Err` value would need `T: Sync`, which `spawn`
        // does not promise.
        TaskHandle::from_future(async move {
            let error = std::io::Error::new(
                std::io::ErrorKind::ResourceBusy,
                format!("lajush: too many concurrent shell tasks (limit: {cap}); task not started"),
            );
            Err(brush_core::ErrorKind::TaskError(Box::new(error)).into())
        })
    }

    /// Dispatches a shell future to the blocking pool, driving it there
    /// with the runtime's handle: the future's own awaits (timers, child
    /// processes, nested tasks) still run on the runtime, but a stretch
    /// that never yields holds only its blocking thread.
    fn dispatch_future<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let runtime = tokio::runtime::Handle::current();
        match self.dispatch(move || runtime.block_on(future)) {
            Ok(join) => Self::handle(join),
            Err(cap) => Self::rejected(cap),
        }
    }
}

/// Ends a runtime that ran a shell without waiting for shell tasks
/// still running on its blocking pool. A running blocking task cannot
/// be aborted, so dropping the runtime would wait for it: a shell that
/// left a background job behind would not exit until the job ended, and
/// a busy loop would hold it for good. The foreground is already done
/// when this is called; what is left is background or detached work,
/// whose threads end with the process and whose child processes stay in
/// the worker's job or session for the parent to end. This is not
/// cancellation, and it must not be used to cut short foreground work.
pub fn shutdown_runtime(runtime: tokio::runtime::Runtime) {
    runtime.shutdown_timeout(std::time::Duration::ZERO);
}

fn join_error(err: tokio::task::JoinError) -> brush_core::Error {
    brush_core::ErrorKind::TaskError(Box::new(err)).into()
}

impl TaskSpawner for ShellTaskSpawner {
    fn spawn<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.dispatch_future(future)
    }

    fn spawn_blocking<F>(&self, future: F) -> impl Future<Output = TaskHandle<F::Output>> + Send + use<F>
    where
        F: Future + Send + 'static,
        F::Output: Send + Sync + 'static,
    {
        // Admitted and dispatched now, so the caller may go on at once,
        // exactly as the default spawner's blocking path behaved.
        std::future::ready(self.dispatch_future(future))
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

    #[test]
    fn busy_tasks_do_not_starve_the_runtime_timer() {
        let spawner = ShellTaskSpawner::new(config::DEFAULT_SHELL_TASKS);
        runtime().block_on(async {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut busy = Vec::new();
            for _ in 0..8 {
                let stop = Arc::clone(&stop);
                busy.push(spawner.spawn(async move {
                    // A shell busy loop: never yields. The flag only lets
                    // the test end; nothing in the shell can stop such a
                    // task, which is the point of the exercise.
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
