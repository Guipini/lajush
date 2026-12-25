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
use brush_core::processes::{ChildProcess, LaunchRequest, ProcessGroup, ProcessWaitResult};
#[cfg(windows)]
use brush_core::results::ExecutionResult;
use brush_core::scripts::Interpreter;

use crate::background::{self, Work};

/// Start of every temporary file's name.
const PREFIX: &str = "lajush-psub-";

/// Age past which a temporary file left by a process that was stopped before
/// it could remove it is removed by the next one that makes such a file.
const STALE: Duration = Duration::from_secs(24 * 60 * 60);

/// The programs one in-process shell engine started. On Windows each is put in a kill-on-close job of the engine's own as soon as it starts, so everything it starts from then on is in the job too, but not what it started in the moment before. On Unix they share a process group of the engine's own and each is recorded by pid and start time; ending the containment kills them, their descendants and what is left of the group.
/// The shell itself is in the core process, and ending that would end the core. A daemon (Unix), which left its parent and the group, goes on after its command, as under bash, and ends with the server ([`crate::orphans`]).
pub(crate) struct Containment {
    /// The engine's job (Windows). Unix has no job a process can be put
    /// in after it starts, so the recorded pids are the containment.
    #[cfg(windows)]
    job: Option<crate::job::Job>,
    /// The jobs of programs that the engine's does not take: Windows puts no process of another job in one that already holds programs. A waiting process that is given a command was in its own from its start; Windows itself puts a packaged program in one, as those of the Microsoft Store are.
    #[cfg(windows)]
    apart: Mutex<Vec<crate::job::Job>>,
    /// Programs started, by pid and start time, pruned as they end.
    pids: Mutex<Vec<(u32, Option<u64>)>>,
    /// The process group they share.
    #[cfg(target_os = "linux")]
    group: crate::orphans::Group,
    /// Set once the engine is stopped for good: no program starts after
    /// it, and what is running is ended.
    stopped: AtomicBool,
}

/// The containments of this process.
#[cfg(unix)]
static ALL: Mutex<Vec<std::sync::Weak<Containment>>> = Mutex::new(Vec::new());

/// Ends every program that the shells of this process started, for a process that is about to end itself.
#[cfg(unix)]
pub(crate) fn end_all() {
    let all = ALL.lock().unwrap_or_else(PoisonError::into_inner).clone();
    all.iter().filter_map(std::sync::Weak::upgrade).for_each(|containment| containment.terminate());
    crate::orphans::end();
}

impl Containment {
    pub(crate) fn new() -> std::io::Result<Arc<Self>> {
        let made = Arc::new(Self {
            #[cfg(windows)]
            job: Some(crate::job::Job::new()?),
            #[cfg(windows)]
            apart: Mutex::default(),
            pids: Mutex::new(Vec::new()),
            #[cfg(target_os = "linux")]
            group: crate::orphans::Group::default(),
            stopped: AtomicBool::new(false),
        });
        #[cfg(unix)]
        {
            let mut all = ALL.lock().unwrap_or_else(PoisonError::into_inner);
            all.retain(|containment| containment.strong_count() > 0);
            all.push(Arc::downgrade(&made));
        }
        Ok(made)
    }

    /// A containment that contains nothing and refuses every program:
    /// for an engine whose job could not be made, which therefore
    /// never runs a command at all.
    pub(crate) fn uncontained() -> Self {
        Self {
            #[cfg(windows)]
            job: None,
            #[cfg(windows)]
            apart: Mutex::default(),
            pids: Mutex::new(Vec::new()),
            #[cfg(target_os = "linux")]
            group: crate::orphans::Group::default(),
            stopped: AtomicBool::new(true),
        }
    }

    /// Whether the engine has been stopped for good.
    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Takes a program that just started into the containment, before the shell is told that it exists: the window in which it can start something outside the job is as small as the spawn itself leaves.
    /// @param pid: its process ID.
    fn register(&self, pid: u32) {
        #[cfg(windows)]
        if let Some(job) = &self.job
            && job.assign_pid(pid).is_err()
            && let Ok(own) = crate::job::Job::new()
            && own.assign_pid(pid).is_ok()
        {
            self.keep(own);
        }
        let start = crate::orphans::start_of(pid);
        self.pids.lock().unwrap_or_else(PoisonError::into_inner).push((pid, start));
        if self.stopped() {
            // Stopped while the program was starting: it must not run on.
            self.terminate();
        }
    }

    /// Keeps a job beside the engine's, and lets those go in which nothing runs. @param job: the job.
    #[cfg(windows)]
    fn keep(&self, job: crate::job::Job) {
        let mut apart = self.apart.lock().unwrap_or_else(PoisonError::into_inner);
        apart.retain(holds_any);
        apart.push(job);
    }

    /// Does what `register` does for a waiting process that is given a command, which brings its own job.
    /// @param child: the process. @param job: what holds it and all it starts.
    #[cfg(windows)]
    fn register_waiting(&self, child: &std::process::Child, job: crate::job::Job) {
        self.keep(job);
        let start = crate::orphans::start_of(child.id());
        self.pids.lock().unwrap_or_else(PoisonError::into_inner).push((child.id(), start));
        if self.stopped() {
            self.terminate();
        }
    }

    /// Whether any program the shell started is still running: work
    /// left behind, as a worker's job holding a new process was. Asked after each call, it also lets go the jobs in which nothing runs.
    pub(crate) fn has_live(&self) -> bool {
        #[cfg(windows)]
        {
            let mut apart = self.apart.lock().unwrap_or_else(PoisonError::into_inner);
            apart.retain(holds_any);
            if !apart.is_empty() || self.job.as_ref().is_some_and(holds_any) {
                return true;
            }
        }
        let mut pids = self.pids.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(unix)]
        pids.retain(|&(pid, start)| live(pid, start) || !crate::job::left_in_groups(&[(pid, start)]).is_empty());
        #[cfg(windows)]
        pids.retain(|(pid, start)| live(*pid, *start));
        #[cfg(target_os = "linux")]
        if pids.is_empty() && !self.group.left().is_empty() {
            return true;
        }
        !pids.is_empty()
    }

    /// Ends every program still running, with what each started and what is left of their groups, and refuses new ones. Safe to call again: a program registered after the first call ends itself through `register`.
    /// A recorded program counts only while it is still itself, for the pid of a dead one may have been used again.
    pub(crate) fn terminate(&self) {
        self.stopped.store(true, Ordering::Release);
        #[cfg(windows)]
        if let Some(job) = &self.job {
            let _ = job.terminate(1);
        }
        #[cfg(windows)]
        for job in self.apart.lock().unwrap_or_else(PoisonError::into_inner).iter() {
            let _ = job.terminate(1);
        }
        let pids = self.pids.lock().unwrap_or_else(PoisonError::into_inner).clone();
        #[cfg(unix)]
        {
            let mut roots: Vec<u32> = pids.iter().filter(|(pid, start)| live(*pid, *start)).map(|(pid, _)| *pid).collect();
            roots.extend(crate::job::left_in_groups(&pids));
            #[cfg(target_os = "linux")]
            roots.extend(self.group.left());
            crate::job::with_descendants(roots).into_iter().for_each(crate::job::kill_process);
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

/// Whether a process runs in a job. @param job: the job.
#[cfg(windows)]
fn holds_any(job: &crate::job::Job) -> bool {
    job.active_processes().is_ok_and(|n| n > 0)
}

/// Whether a process still runs. @param pid: its ID, which another may have by now.
/// @param start: when it started; where that could not be read, any process of this ID counts as it.
pub(crate) fn live(pid: u32, start: Option<u64>) -> bool {
    crate::job::process_alive(pid) && start.is_none_or(|start| crate::job::process_start_time(pid) == Some(start))
}

/// Starts programs as brush does, after rewriting device names (see the module documentation). A launcher with a [`Containment`] is one in-process engine's: every program it starts is contained.
#[derive(Clone, Default)]
pub struct Launcher {
    containment: Option<Arc<Containment>>,
    /// Whether `exec` may put a program in this process's place. Only where the shell is all there is to the process: elsewhere the program runs as a child, and the shell ends after it.
    replaces: bool,
}

impl Launcher {
    /// For a shell that is all there is to its process.
    pub(crate) fn whole_process() -> Self {
        Self { containment: None, replaces: true }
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
            let mut child = crate::orphans::started(|| DefaultProcessLauncher.spawn(request), started_id)?;
            if let (Some(containment), Some(pid)) = (&containment, child.pid()) {
                containment.register(pid as u32);
            }
            match child.wait().await.map_err(std::io::Error::other)? {
                ProcessWaitResult::Completed(result) => Ok(result),
                ProcessWaitResult::Stopped(_) => Err(std::io::Error::other("the program stopped")),
            }
        });
        ChildProcess::from_future(async move { task.join_next().await.unwrap_or_else(|| unreachable!()).map_err(std::io::Error::other)? })
    }

    /// Sends a signal to every program that still runs. @param signal: the signal.
    pub(crate) fn signal(&self, signal: i32) {
        for (pid, start) in self.containment.iter().flat_map(|c| c.pids.lock().unwrap_or_else(PoisonError::into_inner).clone()) {
            if live(pid, start) {
                let _ = crate::kill::deliver(pid.into(), signal);
            }
        }
    }

    /// A launcher that contains what it starts. @param containment: where to.
    pub(crate) fn with_containment(containment: Arc<Containment>) -> Self {
        Self { containment: Some(containment), replaces: false }
    }

    /// Starts a program as brush does, and takes it into the containment when there is one, in a group that is not the server's: that is also the group of the agent's client, and a script's `trap 'kill 0' EXIT` would end both.
    /// If its job is over by then, nothing ever hears that the program ended, so that the job does not go on to its next command. @param request: the program. @param work: the job that starts it, which `kill` may end.
    fn start(&self, request: LaunchRequest, work: Option<&Arc<Work>>) -> Result<ChildProcess, std::io::Error> {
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
        #[cfg(target_os = "linux")]
        let (place, request) = {
            let mut request = request;
            let place = match &self.containment {
                Some(containment) if request.process_group == ProcessGroup::Inherit => Some(containment.group.enter()?),
                _ => None,
            };
            if let Some(place) = &place {
                request.process_group = ProcessGroup::Placed(place.id);
            }
            (place, request)
        };
        let leads = matches!(request.process_group, ProcessGroup::New { .. });
        let joins = if let ProcessGroup::Join(group) = request.process_group { u32::try_from(group).ok() } else { None };
        #[cfg(windows)]
        let ready = self.containment.as_ref().and_then(|c| crate::python_ready::run(&request, |child, job| c.register_waiting(child, job)));
        #[cfg(not(windows))]
        let ready: Option<std::io::Result<(ChildProcess, u32)>> = None;
        let (child, pid) = if let Some(handed_over) = ready {
            let (child, pid) = handed_over?;
            drop(request);
            (child, Some(pid))
        } else {
            let child = crate::orphans::started(|| DefaultProcessLauncher.spawn(request), started_id)?;
            let pid = child.pid().map(|pid| pid as u32);
            if let (Some(containment), Some(pid)) = (&self.containment, pid) {
                containment.register(pid);
            }
            (child, pid)
        };
        #[cfg(target_os = "linux")]
        drop(place);
        if let (Some(work), Some(pid)) = (work, pid)
            && let Some(signal) = background::started(work, pid, if leads { Some(pid) } else { joins })
        {
            let _ = crate::kill::deliver(pid.into(), signal);
            return Ok(ChildProcess::from_future(async move {
                let _child = child;
                std::future::pending().await
            }));
        }
        Ok(match work {
            Some(work) => {
                let work = Arc::clone(work);
                child.watch_stops(move |signal| work.program_stopped(signal))
            }
            None => child,
        })
    }
}

/// The ID of a program that started. @param child: what starting it gave.
fn started_id(child: &std::io::Result<ChildProcess>) -> Option<u32> {
    u32::try_from(child.as_ref().ok()?.pid()?).ok()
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
            return self.start(request, background::current().as_ref());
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
            let mut child = launcher.start(request, work.as_ref())?;
            match child.wait().await.map_err(std::io::Error::other)? {
                ProcessWaitResult::Completed(result) => Ok(result),
                ProcessWaitResult::Stopped(signal) => Ok(brush_core::ExecutionResult::stopped(signal)),
            }
        });
        Ok(ChildProcess::from_future(async move { task.await.map_err(std::io::Error::other)? }))
    }

    /// @param request: the program that takes the shell's place.
    fn exec(&self, request: LaunchRequest) -> std::io::Error {
        #[cfg(windows)]
        crate::job::share_hidden_console();
        #[cfg(windows)]
        let request = crate::git_direct::skip_launcher(request);
        DefaultProcessLauncher.exec(request)
    }

    fn replaces_process(&self) -> bool {
        self.replaces
    }

    /// This program, as `bash`.
    fn script_shell(&self) -> Option<Interpreter> {
        Some(Interpreter { program: crate::self_exe::path().ok()?, args: vec!["bash".to_owned()] })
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

#[cfg(all(test, windows))]
mod tests {
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use super::Containment;
    use crate::job::Job;

    /// A program that runs for a minute.
    fn program() -> Child {
        Command::new("ping").args(["-n", "60", "127.0.0.1"]).stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap()
    }

    /// Waits until a program has ended, well before it would by itself. @param child: the program.
    fn wait_until_ended(child: &mut Child) {
        let end = Instant::now() + Duration::from_secs(20);
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < end, "it still runs");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The programs in the jobs beside the engine's. @param containment: the engine's.
    fn apart(containment: &Containment) -> Vec<Vec<u32>> {
        containment.apart.lock().unwrap().iter().map(|job| job.process_ids().unwrap()).collect()
    }

    /// The second program is in a job already when it is registered, as Windows starts a packaged one.
    #[test]
    fn a_program_that_the_job_refuses_gets_one_of_its_own_until_it_is_over() {
        let containment = Containment::new().unwrap();
        let (mut first, mut second, mut third) = (program(), program(), program());
        let outer = Job::new().unwrap();
        outer.assign(&second).unwrap();
        containment.register(first.id());
        assert!(apart(&containment).is_empty(), "the engine's own job takes the first");
        containment.register(second.id());
        assert_eq!(apart(&containment), [[second.id()]]);
        assert!(containment.has_live());
        second.kill().unwrap();
        wait_until_ended(&mut second);
        assert!(containment.has_live(), "the first runs");
        assert!(apart(&containment).is_empty(), "let go though no other program came");
        let another = Job::new().unwrap();
        another.assign(&third).unwrap();
        containment.register(third.id());
        assert_eq!(apart(&containment), [[third.id()]]);
        containment.terminate();
        wait_until_ended(&mut first);
        wait_until_ended(&mut third);
        assert!(!containment.has_live());
    }

    /// No job takes a program that is over: nothing is kept for it, and those that run are ended as before.
    #[test]
    fn a_program_that_no_job_takes_leaves_none_behind() {
        let containment = Containment::new().unwrap();
        let (mut first, mut over) = (program(), program());
        over.kill().unwrap();
        over.wait().unwrap();
        containment.register(over.id());
        assert!(apart(&containment).is_empty() && !containment.has_live());
        containment.register(first.id());
        containment.register(over.id());
        assert!(apart(&containment).is_empty() && containment.has_live());
        containment.terminate();
        wait_until_ended(&mut first);
        assert!(!containment.has_live());
    }
}
