//! Tasks the shell runs concurrently with itself.

use std::{
    any::Any,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use futures::future::BoxFuture;

use crate::error;

/// A future that yields a task's output when it finishes.
type TaskFuture<T> = Pin<Box<dyn Future<Output = Result<T, error::Error>> + Send + Sync>>;

/// What a host knows of a background job it runs; see
/// [`TaskSpawner::spawn_job`](crate::extensions::TaskSpawner::spawn_job). The shell keeps
/// it for as long as `$!` names the job, and hands it to subshells.
pub trait JobInfo: Any + Send + Sync {
    /// Returns the process ID `$!` expands to: that of a process that stands for the
    /// job, or a number of the host's own that its `kill` and `wait` know. It's awaited
    /// when a script asks for it, so it may wait for the job's program to start, but
    /// shouldn't wait for long.
    fn process_id(&self) -> BoxFuture<'_, Option<i64>>;
}

/// Tracks a task started on the shell's behalf. Awaiting it yields the task's
/// output, or an error if the task couldn't run to completion (e.g., it
/// panicked).
///
/// Dropping the handle doesn't stop the task.
pub struct TaskHandle<T> {
    future: TaskFuture<T>,
    info: Option<Arc<dyn JobInfo>>,
}

impl<T> TaskHandle<T> {
    /// Tracks a task through a future that yields its output when it finishes.
    ///
    /// # Arguments
    ///
    /// * `future` - The future to await for the task's output.
    pub fn from_future(
        future: impl Future<Output = Result<T, error::Error>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            future: Box::pin(future),
            info: None,
        }
    }

    /// Adds what the host knows of the task, for one that's a background job.
    ///
    /// # Arguments
    ///
    /// * `info` - What the host knows.
    #[must_use]
    pub fn with_info(mut self, info: Arc<dyn JobInfo>) -> Self {
        self.info = Some(info);
        self
    }

    /// Returns what the host knows of the task, if it said so.
    pub const fn info(&self) -> Option<&Arc<dyn JobInfo>> {
        self.info.as_ref()
    }
}

impl<T> Future for TaskHandle<T> {
    type Output = Result<T, error::Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.future.as_mut().poll(cx)
    }
}
