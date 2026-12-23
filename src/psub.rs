//! Device names in a started program's arguments.
//!
//! A Windows program cannot open bash's device names, so before a program
//! starts, lajush rewrites two kinds of argument (each only when it is the
//! whole argument):
//!
//! - `/dev/null` becomes `NUL` on Windows, as Git Bash passes it to Windows
//!   programs (elsewhere the device is there to open).
//! - `/dev/fd/N` with N the read end of a pipe, the name `<(…)` passes, is read
//!   to its end into a temporary file, and the program gets that file's path;
//!   the file is removed once the program ends. Git Bash passes
//!   `/proc/<pid>/fd/N`, which a Windows program cannot open either. A file,
//!   unlike a pipe, can be looked at, opened again and seeked, as Windows
//!   programs expect. The cost: the program starts only once the command has
//!   finished, so a command that never ends never lets it start.
//!
//! lajush's built-ins read these names themselves (see
//! [`crate::builtin_io::device`]). Not covered: `>(…)`, `--opt=/dev/fd/N`,
//! and `/dev/stdin`; they reach the program as written.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::time::{Duration, SystemTime};

use brush_core::ShellFd;
use brush_core::extensions::{DefaultProcessLauncher, ProcessLauncher};
use brush_core::openfiles::OpenFile;
use brush_core::processes::{ChildProcess, LaunchRequest, ProcessWaitResult};
#[cfg(windows)]
use brush_core::results::ExecutionResult;

use crate::background::{self, Work};

/// Start of every temporary file's name.
const PREFIX: &str = "lajush-psub-";

/// Age past which a temporary file left by a process that was stopped before
/// it could remove it is removed by the next one that makes such a file.
const STALE: Duration = Duration::from_secs(24 * 60 * 60);

/// The external programs one in-process shell engine started, contained
/// as a worker's job contained its whole tree: on Windows each program
/// is put in a kill-on-close job of the engine's own as soon as it
/// starts, so everything it starts from then on is in the job too; on
/// Unix each program is recorded by pid and start time, and ending the
/// containment kills those programs and their descendants as found by
/// parent chain. The shell itself is in the core process and cannot be
/// in the job (ending it would end the core), so this contains only
/// what the shell started outside itself. Two races a worker did not
/// have stay: a program that starts another in the moment before it is
/// put in the job leaves that other outside it (Windows), and a program
/// that daemonizes out of the parent chain leaves the recorded tree
/// (Unix). Both are recorded limitations of removing the worker.
pub(crate) struct Containment {
    /// The engine's job (Windows). Unix has no job a process can be put
    /// in after it starts, so the recorded pids are the containment.
    #[cfg(windows)]
    job: Option<crate::job::Job>,
    /// Programs started, by pid and start time, pruned as they end.
    pids: Mutex<Vec<(u32, Option<u64>)>>,
    /// Set once the engine is stopped for good: no program starts after
    /// it, and what is running is ended.
    stopped: AtomicBool,
}

impl Containment {
    pub(crate) fn new() -> std::io::Result<Self> {
        Ok(Self {
            #[cfg(windows)]
            job: Some(crate::job::Job::new()?),
            pids: Mutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
        })
    }

    /// A containment that contains nothing and refuses every program:
    /// for an engine whose job could not be made, which therefore
    /// never runs a command at all.
    pub(crate) fn uncontained() -> Self {
        Self {
            #[cfg(windows)]
            job: None,
            pids: Mutex::new(Vec::new()),
            stopped: AtomicBool::new(true),
        }
    }

    /// Whether the engine has been stopped for good.
    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Takes a program that just started into the containment. Called
    /// before the shell is told the program exists, so the window in
    /// which it can start something outside the job is as small as the
    /// spawn itself leaves.
    fn register(&self, pid: u32) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            let _ = job.assign_pid(pid);
        }
        let start = crate::job::process_start_time(pid);
        self.pids.lock().unwrap_or_else(PoisonError::into_inner).push((pid, start));
        if self.stopped() {
            // Stopped while the program was starting: it must not run on.
            self.terminate();
        }
    }

    /// Whether any program the shell started is still running: work
    /// left behind, as a worker's job holding a new process was.
    pub(crate) fn has_live(&self) -> bool {
        #[cfg(windows)]
        if self.job.as_ref().is_some_and(|job| job.active_processes().is_ok_and(|n| n > 0)) {
            return true;
        }
        let mut pids = self.pids.lock().unwrap_or_else(PoisonError::into_inner);
        pids.retain(|(pid, start)| live(*pid, *start));
        !pids.is_empty()
    }

    /// Ends every program still running, and refuses new ones. Safe to
    /// call again: a program registered after the first call ends
    /// itself through `register`.
    pub(crate) fn terminate(&self) {
        self.stopped.store(true, Ordering::Release);
        #[cfg(windows)]
        if let Some(job) = &self.job {
            let _ = job.terminate(1);
        }
        let pids = self.pids.lock().unwrap_or_else(PoisonError::into_inner).clone();
        #[cfg(unix)]
        {
            // Descendants first, found by parent chain while the
            // recorded programs are still there to be descended from;
            // a daemon that already left the chain is not found.
            // Only recorded programs still alive as themselves are
            // roots: a dead one's pid may have been reused since.
            let mut tree: Vec<u32> = pids.iter().filter(|(pid, start)| live(*pid, *start)).map(|(pid, _)| *pid).collect();
            if let Ok(all) = crate::job::processes() {
                loop {
                    let before = tree.len();
                    for entry in &all {
                        if tree.contains(&entry.parent) && !tree.contains(&entry.pid) {
                            tree.push(entry.pid);
                        }
                    }
                    if tree.len() == before {
                        break;
                    }
                }
            }
            for pid in tree {
                crate::job::kill_process(pid);
            }
        }
        #[cfg(windows)]
        for (pid, start) in pids {
            // The job already ended what was in it; this ends a program
            // that could not be put in it. The start time keeps a
            // reused pid from being ended in its place.
            if live(pid, start) {
                let _ = crate::job::terminate_process(pid, 1);
            }
        }
    }
}

impl Drop for Containment {
    fn drop(&mut self) {
        // The backstop: an engine dropped without being stopped still
        // ends what its shell started, as dropping a worker's job did.
        self.terminate();
    }
}

/// Whether a process still runs. @param pid: its ID, which another may have by now.
/// @param start: when it started; where that could not be read, any process of this ID counts as it.
pub(crate) fn live(pid: u32, start: Option<u64>) -> bool {
    crate::job::process_alive(pid) && start.is_none_or(|start| crate::job::process_start_time(pid) == Some(start))
}

/// The panic payload an `exec` in an in-process shell unwinds with once
/// the program it exec'd has ended: the shell is gone, as a worker that
/// exec'd was gone, and the engine reports the shell died. Caught at
/// the engine boundary; never printed (see [`crate::core_shell`]).
pub(crate) struct ExecExit;

/// Starts programs as brush does, after rewriting device names (see the
/// module documentation). A launcher with a [`Containment`] is one
/// in-process engine's: every program it starts is contained, and
/// `exec` runs the program as a child and ends the shell after it,
/// instead of replacing the core process the shell lives in.
#[derive(Clone, Default)]
pub struct Launcher {
    containment: Option<Arc<Containment>>,
}

impl Launcher {
    pub(crate) fn with_containment(containment: Arc<Containment>) -> Self {
        Self { containment: Some(containment) }
    }

    /// A git command that a waiting process answers, and the real git if that one cannot. @param asked: the question.
    /// @param stop: ends the process when the command is given up. @param request: the command.
    #[cfg(windows)]
    fn answered(&self, asked: crate::git_ready::Asked, stop: crate::git_ready::Stop, request: LaunchRequest) -> ChildProcess {
        let containment = self.containment.clone();
        let mut task = tokio::task::JoinSet::new();
        task.spawn(async move {
            let _stop = stop;
            if let Some(status) = tokio::task::spawn_blocking(|| asked.answer()).await.map_err(std::io::Error::other)? {
                return Ok(ExecutionResult::new(status));
            }
            let mut child = DefaultProcessLauncher.spawn(request)?;
            if let (Some(containment), Some(pid)) = (&containment, child.pid()) {
                containment.register(pid as u32);
            }
            match child.wait().await.map_err(std::io::Error::other)? {
                ProcessWaitResult::Completed(result) => Ok(result),
                ProcessWaitResult::Stopped => Err(std::io::Error::other("the program stopped")),
            }
        });
        ChildProcess::from_future(async move { task.join_next().await.unwrap_or_else(|| unreachable!()).map_err(std::io::Error::other)? })
    }

    /// Starts a program as brush does, and takes it into the containment when there is one. If its job is over by then, nothing ever hears that the
    /// program ended, so that the job does not go on to its next command. @param request: the program. @param work: the job that starts it, which `kill` may end.
    fn start(&self, request: LaunchRequest, work: Option<&Work>) -> Result<ChildProcess, std::io::Error> {
        if self.containment.as_ref().is_some_and(|c| c.stopped()) {
            return Err(std::io::Error::other("lajush: the shell has stopped"));
        }
        #[cfg(windows)]
        crate::job::share_hidden_console();
        #[cfg(windows)]
        let request = crate::git_direct::skip_launcher(request);
        #[cfg(windows)]
        if self.containment.is_some()
            && let Some((asked, stop)) = crate::git_ready::ask(&request)
        {
            return Ok(self.answered(asked, stop, request));
        }
        let child = DefaultProcessLauncher.spawn(request)?;
        if let (Some(containment), Some(pid)) = (&self.containment, child.pid()) {
            containment.register(pid as u32);
        }
        if let (Some(work), Some(pid)) = (work, child.pid())
            && let Some(signal) = background::started(work, pid as u32)
        {
            let _ = crate::kill::deliver(pid.into(), signal);
            return Ok(ChildProcess::from_future(async move {
                let _child = child;
                std::future::pending().await
            }));
        }
        Ok(child)
    }
}

impl ProcessLauncher for Launcher {
    /// @param request: the program.
    fn spawn(&self, mut request: LaunchRequest) -> Result<ChildProcess, std::io::Error> {
        background::child();
        let mut found = Vec::new();
        for (i, arg) in request.args.iter_mut().enumerate() {
            if cfg!(windows) && arg == "/dev/null" {
                "NUL".clone_into(arg);
            } else if let Some(fd) = substitution_fd(arg)
                && matches!(request.open_files.try_fd(fd), Some(OpenFile::PipeReader(_)))
            {
                found.push((i, fd));
            }
        }
        let pipes: Vec<(usize, OpenFile)> = found.into_iter().filter_map(|(i, fd)| Some((i, request.open_files.remove_fd(fd)?))).collect();
        if pipes.is_empty() {
            return self.start(request, background::current().as_deref());
        }
        // Started now, not when the shell first waits: a pipeline waits for its
        // stages in order, and an earlier stage may need this one running.
        let launcher = self.clone();
        let work = background::current();
        let task = tokio::spawn(async move {
            let mut files = TempFiles(Vec::new());
            for (i, pipe) in pipes {
                let path = tokio::task::spawn_blocking(move || drain(pipe)).await.map_err(std::io::Error::other)??;
                request.args[i] = path.display().to_string();
                files.0.push(path);
            }
            let mut child = launcher.start(request, work.as_deref())?;
            match child.wait().await.map_err(std::io::Error::other)? {
                ProcessWaitResult::Completed(result) => Ok(result),
                ProcessWaitResult::Stopped => Err(std::io::Error::other("the program stopped")),
            }
        });
        Ok(ChildProcess::from_future(async move { task.await.map_err(std::io::Error::other)? }))
    }

    /// @param request: the program that takes the shell's place.
    fn exec(&self, request: LaunchRequest) -> std::io::Error {
        let Some(containment) = &self.containment else {
            #[cfg(windows)]
            crate::job::share_hidden_console();
            #[cfg(windows)]
            let request = crate::git_direct::skip_launcher(request);
            return DefaultProcessLauncher.exec(request);
        };
        // The shell lives in the core process: replacing it would end
        // the MCP session, not just the shell. Run the program as a
        // contained child instead, wait for it here (the shell task's
        // thread; output still flows through the readers), then unwind
        // as the shell having died, as a worker that exec'd was gone
        // when its program ended. The program's exit status is the
        // worker-died status either way, as it was through a worker.
        let child = match self.start(request, background::current().as_deref()) {
            Ok(child) => child,
            Err(e) => return e,
        };
        match child.pid() {
            Some(pid) => {
                let pid = pid as u32;
                let start = crate::job::process_start_time(pid);
                while live(pid, start) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            // A program started after a process substitution is drained
            // has no pid to wait on: wait until the containment is
            // empty, which its registration and end bring about. A
            // program that never registers (the drain failed) leaves
            // the containment empty at once.
            None => {
                while containment.has_live() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        std::panic::panic_any(ExecExit);
    }
}

/// N for an argument that is exactly `/dev/fd/N`.
fn substitution_fd(arg: &str) -> Option<ShellFd> {
    let n = arg.strip_prefix("/dev/fd/")?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// Reads `pipe` to its end into a new temporary file; returns its path.
fn drain(mut pipe: OpenFile) -> std::io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static SWEEP: Once = Once::new();
    let dir = std::env::temp_dir();
    SWEEP.call_once(|| sweep(&dir));
    let path = dir.join(format!("{PREFIX}{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
    let copied = std::io::copy(&mut pipe, &mut file).and_then(|_| file.flush());
    drop(file);
    match copied {
        Ok(()) => Ok(path),
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            Err(e)
        }
    }
}

/// Removes this module's temporary files in `dir` older than [`STALE`]: those
/// of a call stopped before its program ended.
fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > STALE));
        if old && entry.file_name().to_string_lossy().starts_with(PREFIX) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Temporary files removed when dropped, whether the program ran or not.
struct TempFiles(Vec<PathBuf>);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}
