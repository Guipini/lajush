//! Process management

use std::{
    path::PathBuf,
    sync::{Arc, PoisonError},
};

use futures::FutureExt;

use crate::{
    ExecutionResult, error,
    limits::Limits,
    openfiles::OpenFiles,
    signals::{Signals, Waiting},
    sys,
};

/// A waitable future that will yield the results of a child process's execution.
pub(crate) type WaitableChildProcess = std::pin::Pin<
    Box<dyn futures::Future<Output = Result<ExecutionResult, std::io::Error>> + Send>,
>;

/// Tracks a child process being awaited.
pub struct ChildProcess {
    /// A waitable future that will yield the results of a child process's execution.
    /// It's only ever reached through `&mut self` (with `get_mut`, which never locks); the
    /// mutex just makes this `Sync` without the future having to be.
    exec_future: std::sync::Mutex<WaitableChildProcess>,
    /// The process ID of the child, if it's a native process of the shell's.
    pid: Option<sys::process::ProcessId>,
    /// If available, the process group ID of the child.
    pgid: Option<sys::process::ProcessId>,
    /// Whether waiting for the child is over when it stops.
    is_controlled: bool,
    /// Told when the child stops, by which signal, and when it goes on.
    on_stop: Option<StopWatcher>,
    /// The wait of the shell that started the child, until the child has ended or stopped.
    waiting: Option<Waiting>,
}

/// Called with the signal that stopped a process, or `None` once it goes on.
type StopWatcher = Box<dyn Fn(Option<i32>) + Send + Sync>;

impl ChildProcess {
    /// Wraps a future that yields the result of a process, for a
    /// [`ProcessLauncher`](crate::extensions::ProcessLauncher) to return.
    ///
    /// # Arguments
    ///
    /// * `future` - The future that will yield the process's result.
    pub fn from_future(
        future: impl futures::Future<Output = Result<ExecutionResult, std::io::Error>> + Send + 'static,
    ) -> Self {
        Self {
            exec_future: std::sync::Mutex::new(Box::pin(future)),
            pid: None,
            pgid: None,
            is_controlled: false,
            on_stop: None,
            waiting: None,
        }
    }

    /// Marks the process as a native child of the shell's, with the given IDs: job
    /// control signals it, and waiting for it notices when it stops.
    ///
    /// # Arguments
    ///
    /// * `pid` - The process ID, if known.
    /// * `pgid` - The process group ID, if the process has one.
    #[allow(dead_code, reason = "unused on platforms that can't start processes")]
    #[must_use]
    pub(crate) const fn native_child(
        mut self,
        pid: Option<sys::process::ProcessId>,
        pgid: Option<sys::process::ProcessId>,
    ) -> Self {
        self.pid = pid;
        self.pgid = pgid;
        self
    }

    /// Notes which shell started the process, and waits for it.
    ///
    /// # Arguments
    ///
    /// * `signals` - The signals of the shell.
    #[must_use]
    pub(crate) fn started_by(mut self, signals: &Arc<Signals>) -> Self {
        self.waiting = Some(signals.wait_for_program());
        self
    }

    /// Notes how the process ended.
    fn has_ended(&mut self, result: &ExecutionResult) {
        if let Some(mut waiting) = self.waiting.take() {
            waiting.child_ended(result.ended_by);
        }
    }

    /// Has waiting for the process return when it stops, as a shell with job control does.
    pub(crate) const fn control(&mut self) {
        self.is_controlled = true;
    }

    /// Has a host told when the process stops and goes on, while the shell waits for it.
    ///
    /// # Arguments
    ///
    /// * `watcher` - Called with the signal that stopped the process, or `None` once it goes on.
    #[must_use]
    pub fn watch_stops(mut self, watcher: impl Fn(Option<i32>) + Send + Sync + 'static) -> Self {
        self.on_stop = Some(Box::new(watcher));
        self
    }

    /// Returns the process's ID, if it's a native process of the shell's.
    pub const fn pid(&self) -> Option<sys::process::ProcessId> {
        self.pid
    }

    /// Returns the process's group ID.
    pub const fn pgid(&self) -> Option<sys::process::ProcessId> {
        self.pgid
    }

    /// Waits for the process to exit or, under job control, to stop.
    pub async fn wait(&mut self) -> Result<ProcessWaitResult, error::Error> {
        // A shell without job control leaves the terminal's stop to stop it, too.
        #[allow(unused_mut, reason = "only mutated on some platforms")]
        let mut sigtstp = if self.is_controlled {
            Some(sys::signal::tstp_signal_listener()?)
        } else {
            None
        };
        #[allow(unused_mut, reason = "only mutated on some platforms")]
        let mut sigchld = sys::signal::chld_signal_listener()?;

        // The child may have stopped before there were listeners to hear about it
        // (e.g., straight after `fg` resumed it).
        #[allow(clippy::ignored_unit_patterns)]
        loop {
            // Only this child's stop counts: another wait may be under way at the same time
            // (e.g., a background job's), for a child of its own, and the terminal's stop
            // may reach the shell without stopping this child.
            if let Some(signal) = self.look_for_stop()? {
                self.waiting = None;
                break Ok(ProcessWaitResult::Stopped(signal));
            }
            let stop_key = async {
                match &mut sigtstp {
                    Some(sigtstp) => _ = sigtstp.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                output = self.exec_future.get_mut().unwrap_or_else(PoisonError::into_inner) => {
                    let result = output?;
                    self.has_ended(&result);
                    break Ok(ProcessWaitResult::Completed(result))
                },
                () = stop_key => {},
                _ = sigchld.recv() => {},
            }
        }
    }

    /// Returns the signal that has stopped the process, if waiting is over then, and tells
    /// whoever asked of each change.
    fn look_for_stop(&self) -> Result<Option<i32>, error::Error> {
        let Some(pid) = self.pid else {
            return Ok(None);
        };
        let mut stopped_by = None;
        while sys::signal::poll_for_stop(pid, |signal| {
            if let Some(on_stop) = &self.on_stop {
                on_stop(signal);
            }
            stopped_by = signal;
        })? {
            if stopped_by.is_some() && self.is_controlled {
                return Ok(stopped_by);
            }
        }
        Ok(None)
    }

    pub(crate) fn poll(&mut self) -> Option<Result<ExecutionResult, error::Error>> {
        let checkable_future = self
            .exec_future
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        checkable_future
            .now_or_never()
            .map(|result| result.map_err(Into::into))
    }
}

/// Represents the result of waiting for an executing process.
pub enum ProcessWaitResult {
    /// The process completed.
    Completed(ExecutionResult),
    /// The process was stopped by this signal and has not yet completed.
    Stopped(i32),
}

/// A process for the shell to launch: a program the shell has already resolved
/// (builtins, functions, and the like never get this far), with everything it
/// should start with.
#[non_exhaustive]
pub struct LaunchRequest {
    /// Path to the executable, as resolved by the shell; relative to
    /// [`Self::working_dir`], if it's relative.
    pub program: PathBuf,
    /// The value the process should observe as `argv[0]`.
    pub argv0: String,
    /// Arguments to the process, not including `argv[0]`.
    pub args: Vec<String>,
    /// The complete environment for the process.
    pub env: Vec<(String, String)>,
    /// The working directory the process should start in.
    pub working_dir: PathBuf,
    /// The process's file descriptors. A standard stream (0, 1, or 2) that isn't
    /// among them is closed; a launcher that can't start a process with one closed
    /// gives it the null device, as the default launcher does, never one of the
    /// shell's own. The shell's own standard streams
    /// ([`OpenFile::Stdin`](crate::openfiles::OpenFile::Stdin), and so on) are
    /// shared with the process, under whichever descriptors hold them.
    pub open_files: OpenFiles,
    /// The process group the process should run in.
    pub process_group: ProcessGroup,
    /// The numbers of the signals the process starts with ignored, as the shell ignores
    /// them.
    pub ignored_signals: Vec<i32>,
    /// What the shell holds the process to.
    pub limits: Limits,
    /// Whether to kill the process if the shell drops the [`ChildProcess`] for it
    /// before it exits.
    pub kill_on_drop: bool,
}

/// The process group a process should run in. Platforms and
/// [`ProcessLauncher`](crate::extensions::ProcessLauncher)s without process
/// groups ignore this.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProcessGroup {
    /// The shell's process group.
    Inherit,
    /// An existing process group, with the given ID.
    Join(sys::process::ProcessId),
    /// A new process group, led by the process.
    New {
        /// Whether the new group should become the terminal's foreground group.
        take_foreground: bool,
    },
    /// An existing process group, with the given ID, that the shell takes no notice of: the
    /// host keeps what the process sends its group (`kill 0`) from reaching the shell.
    Placed(sys::process::ProcessId),
    /// A new session, led by the process, with the terminal as its controlling
    /// terminal.
    NewSession,
}
