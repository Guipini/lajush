//! Running commands in a warm worker process: one worker at a time.
//!
//! A [`Session`] keeps one `lajush worker` process ([`crate::worker`]) ready,
//! each in its own kill-on-close [`Job`]. A session runs one call at a time.
//! This is the CLI `run_batch` and fallback `run` path; the MCP core runs
//! its shell in its own process instead ([`crate::core_shell`]). A call's
//! deadline starts when the call starts running.
//!
//! After each call the worker is checked for work left behind: background
//! tasks it reports, output pipes still held, or processes in its job that
//! were not there when it started. A worker with any of these is retired:
//! its request stream is closed, so it exits once that work ends, and its
//! frames are still read (and dropped) so it never blocks on them. Its job
//! is closed once no process is left in it. At most 16 retired workers are
//! kept per session: retiring one more stops and waits for the oldest
//! (FIFO), so that oldest background work ends instead of retired workers
//! piling up for the session's life. A worker that times out, is
//! cancelled or dies is stopped with its whole process tree. In every case a
//! replacement starts at once, so it is usually ready for the next call.
//!
//! Dropping the session closes every job: all workers and everything they
//! started end with it. Dropping alone does not wait for (reap) the
//! workers — a caller that lives on must stop and wait first (see
//! [`Session::shutdown`]).

use std::ffi::OsString;
use std::fs::File;
#[cfg(unix)]
use std::os::unix::io::{FromRawFd, IntoRawFd};
#[cfg(windows)]
use std::os::windows::io::{FromRawHandle, IntoRawHandle};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::config::{CallTimeout, Config};
use crate::frame::{read_frame, write_frame};
use crate::job::Job;
use crate::output::{Capped, KeptFile};
use crate::proto::{Reply, Request};

/// Replies queued between a worker's frame reader and the session; small,
/// so a worker that writes faster than the session reads waits.
const EVENT_QUEUE: usize = 64;

/// How often a waiting call looks at its cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// Retired workers kept per session; past this the oldest is stopped.
const RETIRED_CAP: usize = 16;

/// How to start a worker process.
#[derive(Clone)]
pub struct WorkerProgram {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Variables set for the worker on top of this process's environment.
    pub envs: Vec<(OsString, OsString)>,
}

impl WorkerProgram {
    /// This executable's `worker` mode.
    pub fn this_exe() -> std::io::Result<Self> {
        Ok(Self { program: crate::self_exe::path()?, args: vec!["worker".into()], envs: Vec::new() })
    }
}

/// Which of a command's output streams some bytes came on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// How a call ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// The command ended with status `exit` and left nothing running.
    Done { exit: u8 },
    /// The command ended with status `exit` but left work running; that
    /// work goes on, and the next call runs in a fresh shell.
    Background { exit: u8 },
    /// The deadline passed; the command and everything it started were stopped.
    Timeout,
    /// The caller cancelled; the command and everything it started were stopped.
    Cancelled,
    /// The shell ended before the command finished: a worker process
    /// died, or an in-process shell panicked or exec'd a program that
    /// has ended.
    WorkerDied,
    /// The command could not be run.
    Error(String),
}

/// How a shell death received at `now` is reported for a call with
/// `deadline`. A death can be queued before the deadline yet only be
/// received after it — the engine thread ends because the deadline
/// passed and its channel disconnects — so the deadline (then the
/// caller's cancel) is checked again on receipt, not only before the
/// receive. A death received before both is a real worker death.
pub(crate) fn death_status_at(now: Instant, deadline: Instant, cancelled: bool) -> Status {
    if now >= deadline {
        Status::Timeout
    } else if cancelled {
        Status::Cancelled
    } else {
        Status::WorkerDied
    }
}

/// What a call returns.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub stdout: String,
    pub stderr: String,
    /// Files holding all of stdout and stderr, for a stream that was cut.
    pub stdout_file: Option<KeptFile>,
    pub stderr_file: Option<KeptFile>,
    pub status: Status,
    pub elapsed: Duration,
    /// The answer was kept from an earlier run (see [`crate::cache`]).
    pub cached: bool,
    /// Bytes the command wrote to both streams, cleaned, before any cut.
    pub made: u64,
}

/// Runs commands in a warm worker process.
pub struct Session {
    config: Config,
    program: WorkerProgram,
    current: Option<Worker>,
    retired: Vec<Worker>,
    next_id: u64,
    /// Whether a new worker starts at once after each call, ready for the next.
    spare: bool,
    /// Whether a worker starts by forking this process instead of
    /// executing it again (Unix, single-threaded callers only).
    fork: bool,
    /// Whether `config` is the real one: false only for a
    /// [`Session::single_forked_early`] session still running on its
    /// placeholder, until [`Session::set_config`] attaches the real one.
    config_attached: bool,
    /// Whether the caller armed the orphan guard before the worker started.
    orphan_guard: bool,
}

impl Session {
    /// Starts the first worker right away, so it is warm by the first call.
    pub fn new(config: Config, program: WorkerProgram) -> Self {
        let current = Self::spawn_first(&program, config.frame_limit, false);
        Self {
            config,
            program,
            current,
            retired: Vec::new(),
            next_id: 1,
            spare: true,
            fork: false,
            config_attached: true,
            orphan_guard: false,
        }
    }

    /// Starts a worker, or reports when it never starts instead of failing
    /// at once: the first call then starts one instead, as [`Session::cold`]
    /// does. A worker that never starts used to vanish in `.ok()`: the
    /// first call then silently paid for a cold start, and nothing said why.
    fn spawn_first(program: &WorkerProgram, frame_limit: u32, fork: bool) -> Option<Worker> {
        match Worker::spawn(program, frame_limit, fork) {
            Ok(worker) => Some(worker),
            Err(e) => {
                crate::mcp::trace(&format!("lajush: the first worker did not start: {e}"));
                None
            }
        }
    }

    /// A session with no worker yet: one starts with the first call.
    pub fn cold(config: Config, program: WorkerProgram) -> Self {
        Self {
            config,
            program,
            current: None,
            retired: Vec::new(),
            next_id: 1,
            spare: true,
            fork: false,
            config_attached: true,
            orphan_guard: false,
        }
    }

    /// @param config: session settings. @param program: worker program; caller stops and waits first.
    pub fn single(config: Config, program: WorkerProgram) -> Self {
        Self { spare: false, ..Self::cold(config, program) }
    }

    /// @param config: session settings. @param program: worker program, forked at once before output locks; caller must be single-threaded.
    pub fn single_forked(config: Config, program: WorkerProgram) -> Self {
        let current = Self::spawn_first(&program, config.frame_limit, true);
        Self {
            config,
            program,
            current,
            retired: Vec::new(),
            next_id: 1,
            spare: false,
            fork: true,
            config_attached: true,
            orphan_guard: false,
        }
    }

    /// Like [`Session::single_forked`], but the worker starts before the
    /// caller has a config: it runs with a placeholder ([`Config::default`]
    /// with the frame limit given) until [`Session::set_config`] attaches
    /// the real one. `lajush run` forks first so the worker's start
    /// overlaps the config load instead of waiting for it; no call may run
    /// before the config is attached. The placeholder's frame limit is the
    /// real one (see [`Config::frame_limit_from_env`]), so the frames the
    /// worker is sent are sized right from the start.
    /// @param frame_limit: frame limit. @param program: worker program. @param orphan_guard: caller armed it before this call.
    pub fn single_forked_early(frame_limit: u32, program: WorkerProgram, orphan_guard: bool) -> Self {
        // Spawn first: building the placeholder (`Config::default()` reads
        // the processor count and the temp folder) then overlaps the
        // worker's start instead of preceding the fork.
        let current = Self::spawn_first(&program, frame_limit, true);
        let config = Config { frame_limit, ..Config::default() };
        Self { config, program, current, retired: Vec::new(), next_id: 1, spare: false, fork: true, config_attached: false, orphan_guard }
    }

    /// Attaches the config a [`Session::single_forked_early`] session runs
    /// with. Must be called before the first call, and its frame limit
    /// must be the one the worker was spawned with — the worker's frame
    /// reader is already sized by it.
    pub fn set_config(&mut self, config: Config) {
        debug_assert_eq!(config.frame_limit, self.config.frame_limit, "the attached config must keep the spawned frame limit");
        self.config = config;
        self.config_attached = true;
    }

    /// Whether a worker is started for the next call.
    pub fn is_warm(&self) -> bool {
        self.current.is_some()
    }

    /// Stops the worker kept for the next call, and lets go of retired
    /// workers whose work has ended. Work still running in retired workers
    /// goes on: their jobs close only when the session is dropped.
    pub fn cool(&mut self) {
        if let Some(worker) = self.current.take() {
            worker.stop();
        }
        self.reap();
    }

    /// Stops every worker this session still holds — the current one and
    /// all retired ones — and waits for each to be reaped, so none is
    /// left as a zombie. Dropping the session alone does neither: it only
    /// ends the workers (via their jobs) without waiting for them. Use
    /// before dropping a session in a process that lives on, such as
    /// `run_batch`. Retired workers are stopped even when their work is
    /// still running: that work was going to end with the session anyway
    /// (their jobs close on drop), so stopping it here only adds the
    /// wait — it changes nothing about what lives or dies.
    pub fn shutdown(&mut self) {
        if let Some(worker) = self.current.take() {
            worker.stop();
        }
        for worker in self.retired.drain(..) {
            worker.stop();
        }
    }

    /// Lets the current worker go after a clean call (see
    /// `Worker::release`), and ends retired workers as before. Only for a
    /// call that ended clean (`Status::Done`): nothing the command started
    /// is left running that the session knows of, and the worker is only
    /// released when it is alone in its job — otherwise it is stopped as
    /// before. Only use where the caller exits at once: `lajush run`
    /// returns right after this, so the released worker's zombie is
    /// reaped when the process exits. Never use from `run_batch` — the
    /// batch process lives on until every slot ends, so a released
    /// worker there would stay a zombie for the rest of the batch; batch
    /// slots call `Session::shutdown` instead, which stops and waits for
    /// each worker (current and retired alike) before the session is
    /// dropped. Never use from a long-lived server.
    pub fn release_clean(self) {
        let Self { current, retired, orphan_guard, .. } = self;
        if let Some(worker) = current {
            worker.release(orphan_guard);
        }
        drop(retired);
    }

    /// Runs `command` in `cwd` (the worker's own when `None`), stopping it
    /// after `timeout` (the configured one when `None`) or once `cancel` is
    /// set. Each output stream is kept to the configured cap.
    pub fn run(&mut self, command: &str, cwd: Option<&str>, timeout: Option<CallTimeout>, cancel: Option<&AtomicBool>) -> Outcome {
        self.run_capped(command, cwd, timeout, cancel, self.config.output_cap)
    }

    /// [`Session::run`], with each output stream kept to `cap` bytes.
    pub fn run_capped(
        &mut self,
        command: &str,
        cwd: Option<&str>,
        timeout: Option<CallTimeout>,
        cancel: Option<&AtomicBool>,
        cap: usize,
    ) -> Outcome {
        let files = self.config.output_files.clone();
        let (mut stdout, mut stderr) = (Capped::with_files(cap, &files), Capped::with_files(cap, &files));
        let (status, start) = self.run_raw(command, cwd, timeout, cancel, &mut |stream, bytes| match stream {
            Stream::Stdout => stdout.push(bytes),
            Stream::Stderr => stderr.push(bytes),
        });
        let made = stdout.total() + stderr.total();
        let ((stdout, stdout_file), (stderr, stderr_file)) = (stdout.finish_kept(), stderr.finish_kept());
        Outcome { stdout, stderr, stdout_file, stderr_file, status, elapsed: start.elapsed(), cached: false, made }
    }

    /// Runs `command` as [`Session::run`] does, but hands each piece of its
    /// output to `sink` as it comes, unchanged (not cleaned, not capped).
    /// Returns how the command ended and when the call started.
    pub fn run_raw(
        &mut self,
        command: &str,
        cwd: Option<&str>,
        timeout: Option<CallTimeout>,
        cancel: Option<&AtomicBool>,
        sink: &mut dyn FnMut(Stream, &[u8]),
    ) -> (Status, Instant) {
        debug_assert!(self.config_attached, "a single_forked_early session must have its config attached before the first call");
        let start = Instant::now();
        self.reap();
        let deadline = start + timeout.unwrap_or(self.config.timeout).get();
        let id = self.next_id;
        self.next_id += 1;
        let request = Request::Run { id, cwd: cwd.map(Into::into), command: command.into() }.encode();
        let limit = self.config.frame_limit;
        if request.len() > limit as usize {
            let message = format!("the command is {} bytes; the most is {limit} (LAJUSH_FRAME_LIMIT)", request.len());
            return (Status::Error(message), start);
        }
        let mut worker = match self.current.take() {
            Some(w) => w,
            None => match Worker::spawn(&self.program, limit, self.fork) {
                Ok(w) => w,
                Err(e) => return (Status::Error(e), start),
            },
        };
        let ready_by = Instant::now() + self.config.ready;
        match worker.wait_ready(deadline.min(ready_by), self.spare) {
            Ok(()) => {}
            // The call's own deadline came first: the worker is kept, it may
            // just be slow to start.
            Err(NotReady::TimedOut) if deadline < ready_by => {
                self.current = Some(worker);
                return (Status::Timeout, start);
            }
            Err(e) => {
                worker.stop();
                self.replace();
                let message = match e {
                    NotReady::TimedOut => format!("the worker did not start within {} ms (LAJUSH_READY_MS)", self.config.ready.as_millis()),
                    NotReady::Ended => "the worker ended while starting".into(),
                };
                return (Status::Error(message), start);
            }
        }
        crate::startup_trace::mark("session-ready");
        let sent = worker.requests.as_mut().is_some_and(|r| write_frame(r, &request, limit).is_ok());
        if sent {
            crate::startup_trace::mark("session-request-sent");
        }
        if !sent {
            worker.stop();
            self.replace();
            return (Status::WorkerDied, start);
        }

        let events = worker.events.as_ref().expect("a live worker has its events");
        let status = loop {
            // Checked on every pass: a command that prints steadily never
            // leaves the queue empty long enough for a receive to time out.
            let now = Instant::now();
            if now >= deadline {
                break Status::Timeout;
            }
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                break Status::Cancelled;
            }
            let left = deadline - now;
            let wait = if cancel.is_some() { left.min(CANCEL_POLL) } else { left };
            match events.recv_timeout(wait) {
                Ok(Event::Reply(Reply::Stdout { id: i, bytes })) if i == id => sink(Stream::Stdout, &bytes),
                Ok(Event::Reply(Reply::Stderr { id: i, bytes })) if i == id => sink(Stream::Stderr, &bytes),
                Ok(Event::Reply(Reply::Done { id: i, exit, pipes_closed, background })) if i == id => {
                    crate::startup_trace::mark("session-done-received");
                    // A single session drops its worker after the call: what it left
                    // running ends then, so its job need not be looked at.
                    let clean = pipes_closed && background == 0 && !(self.spare && worker.has_new_processes());
                    break if clean { Status::Done { exit } } else { Status::Background { exit } };
                }
                // Output of an earlier request, or a stray Ready.
                Ok(Event::Reply(_)) => {}
                Ok(Event::Ended) | Err(RecvTimeoutError::Disconnected) => {
                    break death_status_at(Instant::now(), deadline, cancel.is_some_and(|c| c.load(Ordering::Acquire)));
                }
                // The deadline and the cancel flag are checked at the top.
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        match status {
            Status::Done { .. } => self.current = Some(worker),
            Status::Background { .. } => self.retire(worker),
            _ => worker.stop(),
        }
        self.replace();
        (status, start)
    }

    /// Retired workers whose work has not ended yet.
    pub fn retired(&self) -> usize {
        self.retired.len()
    }

    /// Starts a new current worker if there is none.
    fn replace(&mut self) {
        if self.spare && self.current.is_none() {
            match Worker::spawn(&self.program, self.config.frame_limit, self.fork) {
                Ok(worker) => self.current = Some(worker),
                // A spare worker that never starts used to vanish in
                // `.ok()`, like the first worker did before 94567878
                // logged it: the next call then silently paid for a cold
                // start, and nothing said why.
                Err(e) => {
                    crate::mcp::trace(&format!("lajush: the spare worker did not start: {e}"));
                }
            }
        }
    }

    /// Closes the request stream of a worker with work left, and keeps its
    /// job open until that work ends. Finished retired workers are reaped
    /// first; past [`RETIRED_CAP`] the oldest is stopped and waited for
    /// (FIFO), ending its background work, so retired workers cannot pile
    /// up without bound over a long session.
    fn retire(&mut self, mut worker: Worker) {
        self.reap();
        while self.retired.len() >= RETIRED_CAP {
            self.retired.remove(0).stop();
        }
        worker.requests = None;
        // Dropping the receiver makes the frame reader drop what it reads.
        worker.events = None;
        self.retired.push(worker);
    }

    /// Lets go of retired workers whose jobs are empty.
    fn reap(&mut self) {
        self.retired.retain_mut(|w| {
            let done = matches!(w.job.active_processes(), Ok(0));
            if done && w.child.wait().is_err() {
                let _ = w.child.kill();
                let _ = w.child.wait();
            }
            !done
        });
    }
}

/// Why a worker is not ready.
enum NotReady {
    TimedOut,
    Ended,
}

/// What a worker's frame reader passes on.
enum Event {
    Reply(Reply),
    /// The reply stream ended or went out of step: the worker is gone.
    Ended,
}

/// A worker process, executed or (Unix) forked: the two ways to start one.
/// An executed worker is a `Child`; a forked one is only a pid — it was
/// never executed, so there is no `Child` to hand over.
enum WorkerProcess {
    Spawned(Child),
    #[cfg(unix)]
    Forked {
        pid: u32,
    },
}

impl WorkerProcess {
    fn id(&self) -> u32 {
        match self {
            Self::Spawned(child) => child.id(),
            #[cfg(unix)]
            Self::Forked { pid } => *pid,
        }
    }

    /// Ends the process. A process already gone counts as ended.
    fn kill(&mut self) -> std::io::Result<()> {
        match self {
            Self::Spawned(child) => child.kill(),
            #[cfg(unix)]
            Self::Forked { pid } => {
                // SAFETY: plain argument.
                if unsafe { libc::kill(*pid as i32, libc::SIGKILL) } == -1 {
                    let e = std::io::Error::last_os_error();
                    if e.raw_os_error() != Some(libc::ESRCH) {
                        return Err(e);
                    }
                }
                Ok(())
            }
        }
    }

    /// Waits until the process has ended. Already reaped counts as waited.
    /// An interruption is tried again, as [`Worker::reap_child`] does: the
    /// CLI installs no signal handler, so one is practically impossible,
    /// but a wait cut short must not report the child as failed to wait for.
    fn wait(&mut self) -> std::io::Result<()> {
        match self {
            Self::Spawned(child) => child.wait().map(|_| ()),
            #[cfg(unix)]
            Self::Forked { pid } => {
                let mut status = 0;
                loop {
                    // SAFETY: plain arguments; the status is written by waitpid.
                    let done = unsafe { libc::waitpid(*pid as i32, &mut status, 0) };
                    if done != -1 {
                        return Ok(());
                    }
                    let e = std::io::Error::last_os_error();
                    if e.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    if e.raw_os_error() != Some(libc::ECHILD) {
                        return Err(e);
                    }
                    return Ok(());
                }
            }
        }
    }
}

/// Whether a job holding `ids` may be released instead of stopped: the
/// worker itself must be there, with at most the one Windows console
/// host of its hidden console beside it (Brian, PR #33 review: basename
/// alone proves neither identity nor ownership, so the console host is
/// verified by its system image path, and ambiguous membership fails
/// closed). Any other process is work the command left running, and an
/// unidentifiable one counts as work too.
fn releasable(ids: &[u32], worker: u32, is_console_host: impl Fn(u32) -> bool) -> bool {
    if !ids.contains(&worker) {
        return false;
    }
    let mut extras = ids.iter().filter(|&&id| id != worker);
    match (extras.next(), extras.next()) {
        (None, _) => true,
        (Some(&extra), None) => is_console_host(extra),
        (Some(_), Some(_)) => false,
    }
}

/// One worker process and its job.
struct Worker {
    child: WorkerProcess,
    job: Job,
    requests: Option<File>,
    events: Option<Receiver<Event>>,
    /// Process ids in the job when the worker said it was ready.
    baseline: Option<Vec<u32>>,
}

impl Worker {
    /// Starts a worker and puts it in its job before it is sent anything.
    /// `fork` asks for a fork start (Unix, single-threaded callers only):
    /// the child runs the worker in this process's image, skipping the
    /// second dynamic load. Anything that rules forking out — another
    /// platform, another thread, a fork that fails — falls back to
    /// executing the program again, so the caller never sees the choice.
    fn spawn(program: &WorkerProgram, frame_limit: u32, fork: bool) -> Result<Self, String> {
        crate::startup_trace::mark("session-spawn-begin");
        let (child, requests, mut frames) = Self::start(program, fork)?;
        crate::startup_trace::mark("session-spawned");
        let job = match Job::new().and_then(|job| Self::assign(&job, &child).map(|()| job)) {
            Ok(job) => job,
            Err(e) => {
                let mut child = child;
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("cannot put the worker in a job: {e}"));
            }
        };
        crate::startup_trace::mark("session-job-assigned");
        let (events, receiver) = sync_channel(EVENT_QUEUE);
        std::thread::spawn(move || {
            let mut listening = true;
            while let Ok(Some(frame)) = read_frame(&mut frames, frame_limit) {
                let Ok(reply) = Reply::decode(&frame) else { break };
                // Once retired, keep reading so the worker never blocks.
                if listening && events.send(Event::Reply(reply)).is_err() {
                    listening = false;
                }
            }
            let _ = events.send(Event::Ended);
        });
        Ok(Self { child, job, requests: Some(requests), events: Some(receiver), baseline: None })
    }

    /// Puts `child`'s session in `job`: by pid on Unix (a forked worker
    /// has no `Child`), by handle elsewhere.
    #[cfg(unix)]
    fn assign(job: &Job, child: &WorkerProcess) -> std::io::Result<()> {
        job.assign_pid(child.id())
    }

    /// Puts `child`'s session in `job`: by pid on Unix (a forked worker
    /// has no `Child`), by handle elsewhere.
    #[cfg(not(unix))]
    fn assign(job: &Job, child: &WorkerProcess) -> std::io::Result<()> {
        match child {
            WorkerProcess::Spawned(child) => job.assign(child),
        }
    }

    /// Starts the worker process and hands back its handle and the two
    /// frame pipes (the parent's ends): requests to write, replies to read.
    fn start(program: &WorkerProgram, fork: bool) -> Result<(WorkerProcess, File, File), String> {
        // Linux only: the fork start leans on `/proc` (see
        // `job::single_threaded`) and `pipe2`, and other Unix targets
        // are not verified — they execute the worker, as before.
        #[cfg(target_os = "linux")]
        if fork && crate::job::single_threaded() {
            match Self::start_forked(program) {
                Ok(started) => return Ok(started),
                Err(e) => {
                    // A fork that fails must not fail the call: execute
                    // the worker as usual instead, and say so.
                    crate::mcp::trace(&format!("lajush: the forked worker did not start ({e}); executing it instead"));
                }
            }
        }
        let _ = fork;
        Self::start_executed(program)
    }

    /// Starts the worker by executing the program again, as before.
    fn start_executed(program: &WorkerProgram) -> Result<(WorkerProcess, File, File), String> {
        let mut command = Command::new(&program.program);
        command.args(&program.args).envs(program.envs.iter().map(|(k, v)| (k, v))).stdin(Stdio::piped()).stdout(Stdio::piped());
        // While startup tracing is on, the worker's standard error stays
        // visible so its trace marks reach the caller; otherwise it is
        // the null device, as before.
        if crate::startup_trace::is_enabled() {
            command.stderr(Stdio::inherit());
        } else {
            command.stderr(Stdio::null());
        }
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        #[cfg(unix)]
        crate::job::prepare(&mut command);
        let mut child = command.spawn().map_err(|e| format!("cannot start a worker ({}): {e}", program.program.display()))?;
        crate::startup_trace::mark("session-spawn-returned");
        let requests = child.stdin.take().expect("stdin is piped");
        let replies = child.stdout.take().expect("stdout is piped");
        Ok((WorkerProcess::Spawned(child), into_file(requests), into_file(replies)))
    }

    /// Starts the worker by forking this process (Linux): the child runs
    /// the worker in this process's image, so no second dynamic load
    /// happens. Only called single-threaded (see [`Self::start`]): after
    /// the fork the child must not touch anything another thread could hold.
    #[cfg(target_os = "linux")]
    fn start_forked(program: &WorkerProgram) -> Result<(WorkerProcess, File, File), String> {
        let (req_r, req_w) = pipe().map_err(|e| format!("cannot create the worker requests pipe: {e}"))?;
        let (rep_r, rep_w) = pipe().map_err(|e| format!("cannot create the worker replies pipe: {e}"))?;
        let (sync_r, sync_w) = pipe().map_err(|e| format!("cannot create the worker sync pipe: {e}"))?;
        // SAFETY: forking a single-threaded process; the child runs the
        // worker and never returns here.
        let pid = unsafe { libc::fork() };
        if pid == -1 {
            return Err(format!("cannot fork a worker: {}", std::io::Error::last_os_error()));
        }
        if pid == 0 {
            forked_child(req_r, rep_w, sync_w, &program.envs);
        }
        // The parent: the child's ends are closed; ours stay.
        drop(req_r);
        drop(rep_w);
        drop(sync_w);
        // Wait for the child's setsid: it writes one byte once its
        // session is started. Without this the assignment below could
        // read this process's session before the child has started one
        // of its own, and refuse the worker — a race the parent wins
        // nearly always on a loaded machine (it is already running; the
        // child still waits to be scheduled). A child that never
        // signals has failed: end it and reap it, so no worker is left
        // behind, and the caller falls back to executing the worker.
        if let Err(e) = Self::wait_for_setsid(&sync_r, pid) {
            // SAFETY: plain argument.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            Self::reap_child(pid);
            return Err(e);
        }
        drop(sync_r);
        crate::startup_trace::mark("session-forked");
        Ok((WorkerProcess::Forked { pid: pid as u32 }, req_w, rep_r))
    }

    /// Waits until the forked child `pid` has started its own session: it
    /// writes one byte to `sync` right after `setsid()`. An end-of-stream
    /// means the child ended without signalling; a timeout means it
    /// stalled. Either way the caller ends and reaps it and falls back to
    /// executing the worker.
    #[cfg(target_os = "linux")]
    fn wait_for_setsid(sync: &File, pid: i32) -> Result<(), String> {
        use std::os::unix::io::AsRawFd;
        let mut sync = sync;
        let start = Instant::now();
        let deadline = Duration::from_secs(1);
        loop {
            let remaining = deadline.saturating_sub(start.elapsed());
            let ms = i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX);
            let mut pfd = libc::pollfd { fd: sync.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: plain arguments; pfd is a local the call fills in.
            let ready = unsafe { libc::poll(&mut pfd, 1, ms) };
            if ready == -1 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("cannot wait for the forked worker's session: {e}"));
            }
            if ready == 0 {
                return Err(format!("the forked worker (pid {pid}) did not start a session of its own within 1 s"));
            }
            let mut byte = [0u8; 1];
            match std::io::Read::read(&mut sync, &mut byte) {
                Ok(1) => return Ok(()),
                Ok(_) => return Err("the forked worker ended before starting a session of its own".to_string()),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("cannot read the forked worker's session signal: {e}")),
            }
        }
    }

    /// Reaps child `pid`, waiting until it has ended (retrying
    /// interruption): every failure after a successful fork must leave no
    /// worker behind.
    #[cfg(target_os = "linux")]
    fn reap_child(pid: i32) {
        let mut status = 0;
        loop {
            // SAFETY: plain arguments; the status is written by waitpid.
            let done = unsafe { libc::waitpid(pid, &mut status, 0) };
            if done != -1 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                return;
            }
        }
    }

    /// Waits until `by` for the worker to say it is ready.
    /// With `track`, the processes in the job then are kept as the baseline
    /// [`Worker::has_new_processes`] compares with.
    fn wait_ready(&mut self, by: Instant, track: bool) -> Result<(), NotReady> {
        if self.baseline.is_some() {
            return Ok(());
        }
        let events = self.events.as_ref().expect("a live worker has its events");
        loop {
            match events.recv_timeout(by.saturating_duration_since(Instant::now())) {
                Ok(Event::Reply(Reply::Ready)) => break,
                Ok(Event::Reply(_)) => {}
                Ok(Event::Ended) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(if Instant::now() >= by { NotReady::TimedOut } else { NotReady::Ended });
                }
                Err(RecvTimeoutError::Timeout) => return Err(NotReady::TimedOut),
            }
        }
        let mut ids = if track { self.job.process_ids().unwrap_or_else(|_| vec![self.child.id()]) } else { Vec::new() };
        ids.sort_unstable();
        self.baseline = Some(ids);
        Ok(())
    }

    /// Whether the job holds a process that was not there at the start. An
    /// unreadable list counts as yes: a needless new worker is cheaper than
    /// reusing one with something left running.
    fn has_new_processes(&self) -> bool {
        let (Ok(ids), Some(baseline)) = (self.job.process_ids(), &self.baseline) else { return true };
        ids.iter().any(|id| baseline.binary_search(id).is_err())
    }

    /// Lets this worker go without stopping it: only when it is alone in
    /// its job, so nothing it started is left running. Closes the request
    /// stream, so the worker leaves by itself once its requests end, and
    /// disarms the job so dropping it does not end the worker. Otherwise
    /// stops the worker and everything it started, as before.
    ///
    /// The child is not waited for: the caller is `lajush run`, which
    /// exits right after, so no zombie is left behind in a long-lived
    /// process. Only use where the caller exits at once (see
    /// [`Session::release_clean`]).
    /// @param orphan_guard: caller armed the subreaper guard before the worker started.
    fn release(mut self, orphan_guard: bool) {
        crate::startup_trace::mark("session-release-begin");
        // Alone means the job holds only the worker itself (and, on
        // Windows, the console host of its hidden console: the worker is
        // a console program started CREATE_NO_WINDOW, so conhost.exe
        // sits in its job and leaves when the worker does — counting it
        // as leftover work made every Windows release fall back to
        // stop+wait, the 1.4-2.0 ms teardown segment of #26). An
        // unreadable list, or an extra process that is not conhost,
        // counts as not alone: stopping a worker needlessly is cheaper
        // than letting work it started outlive the call. On Linux with
        // the orphan guard armed, the bounded children proof answers
        // instead of the full `/proc` session scan, and extras it names
        // (orphaned or daemonized leftovers included) are ended before
        // the worker stops; any doubt falls back to the scan.
        let mut ids = None;
        let mut bounded = false;
        let alone = match if orphan_guard { crate::job::bounded_extras(self.child.id(), &[]) } else { None } {
            Some(extras) => {
                bounded = true;
                if extras.is_empty() {
                    crate::job::resume_process(self.child.id());
                    true
                } else {
                    crate::job::kill_processes(&extras);
                    false
                }
            }
            None => {
                let listed = self.job.process_ids();
                let alone = listed.as_ref().is_ok_and(|ids| releasable(ids, self.child.id(), crate::job::is_console_host));
                ids = Some(listed);
                alone
            }
        };
        crate::startup_trace::mark("session-release-alone-checked");
        crate::startup_trace::mark(if bounded { "session-release-bounded" } else { "session-release-scan" });
        if !alone {
            crate::startup_trace::mark("session-release-not-alone");
            if crate::startup_trace::is_enabled()
                && let Some(Ok(ids)) = &ids
            {
                for &id in ids.iter().filter(|&&id| id != self.child.id()) {
                    let name = crate::job::image_basename(id).unwrap_or_else(|| "unknown".to_string());
                    let name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '-' }).collect();
                    crate::startup_trace::mark(&format!("session-release-extra-{name}"));
                }
            }
            self.stop();
            crate::startup_trace::mark("session-release-stopped");
            return;
        }
        if self.job.disarm().is_err() {
            crate::startup_trace::mark("session-release-disarm-failed");
            self.stop();
            crate::startup_trace::mark("session-release-stopped");
            return;
        }
        crate::startup_trace::mark("session-release-disarmed");
        self.requests = None;
        crate::startup_trace::mark("session-release-done");
    }

    /// Stops the worker and everything it started, and waits for it, so
    /// no zombie is left. If ending the job fails, the worker itself is
    /// killed; if waiting fails, it is killed and waited for again — a
    /// failed stop must still settle the child's lifecycle.
    fn stop(mut self) {
        if self.job.terminate(1).is_err() {
            let _ = self.child.kill();
        }
        if self.child.wait().is_err() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A pipe as two files (read, write), both close-on-exec: the parent's
/// ends stay its own, and a child that keeps one by mistake cannot hold
/// the frames open past the other end's close.
#[cfg(target_os = "linux")]
fn pipe() -> std::io::Result<(File, File)> {
    let mut fds = [0; 2];
    // SAFETY: plain arguments; both descriptors are checked.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both descriptors are newly owned.
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

/// A standard stream as a plain file, taking its descriptor over.
#[cfg(unix)]
fn into_file(stream: impl IntoRawFd) -> File {
    // SAFETY: the descriptor is owned by the stream, which is consumed.
    unsafe { File::from_raw_fd(stream.into_raw_fd()) }
}

/// A standard stream as a plain file, taking its handle over.
#[cfg(windows)]
fn into_file(stream: impl IntoRawHandle) -> File {
    // SAFETY: the handle is owned by the stream, which is consumed.
    unsafe { File::from_raw_handle(stream.into_raw_handle()) }
}

/// The forked worker's half: never returns. Sets the child up as the
/// worker — its own session, the frame pipes as its standard streams,
/// the passed-on input in its environment — and runs it. Every failure
/// here ends the child at once: it must never return to the parent's code,
/// and must never run the parent's destructors (hence `_exit`, not a
/// return or an exit through the runtime).
///
/// `envs` are the variables set for the worker on top of this process's
/// environment, exactly as an executed worker gets them: the child sets
/// every one of them (the input passed on among them), so the fork start
/// and the exec start see the same environment.
#[cfg(target_os = "linux")]
fn forked_child(requests: File, replies: File, sync: File, envs: &[(OsString, OsString)]) -> ! {
    use std::os::unix::io::AsRawFd;
    let fail = |message: String| -> ! {
        eprintln!("lajush worker: {message}");
        // SAFETY: ends the child without running the parent's destructors.
        unsafe { libc::_exit(1) };
    };
    // The input the worker passes on to its commands, if any: the number
    // is set in the child's environment, and its descriptor is the one
    // descriptor the close below keeps.
    let stdin_fd =
        envs.iter().find(|(k, _)| k == crate::worker::STDIN_VAR).and_then(|(_, v)| v.to_str()).and_then(|v| v.parse::<i32>().ok());
    // The frame pipes become the standard streams.
    // SAFETY: plain arguments on open descriptors.
    if unsafe { libc::dup2(requests.as_raw_fd(), 0) } == -1 {
        fail(format!("cannot take the requests pipe: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: plain arguments on open descriptors.
    if unsafe { libc::dup2(replies.as_raw_fd(), 1) } == -1 {
        fail(format!("cannot take the replies pipe: {}", std::io::Error::last_os_error()));
    }
    // Its own session, as `job::prepare` gives an executed worker.
    // SAFETY: no preconditions; a fresh fork is never a group leader.
    if unsafe { libc::setsid() } == -1 {
        fail(format!("cannot start a session of its own: {}", std::io::Error::last_os_error()));
    }
    // Tell the parent the session is started, so its assignment reads
    // this process's session, not the parent's. The byte is written
    // before the descriptors are closed (the sync pipe is one of them).
    // A write cut short by a signal is tried again; anything else fails
    // the child, which the parent then ends and reaps before falling back
    // to executing the worker.
    // SAFETY: plain arguments on an open descriptor.
    let byte = [1u8];
    loop {
        let written = unsafe { libc::write(sync.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if written == 1 {
            break;
        }
        if written != -1 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            fail(format!("cannot signal the parent that the session is started: {}", std::io::Error::last_os_error()));
        }
    }
    // Nothing of the parent's stays open: a pipe end it kept would hold
    // the frames open past the other end's close, and the worker would
    // never see the request stream end.
    if let Err(e) = crate::job::close_fds_except(3, stdin_fd) {
        fail(format!("cannot close the parent's descriptors: {e}"));
    }
    // Standard error is the null device, as for an executed worker —
    // unless tracing, when it stays inherited so the marks are seen.
    if !crate::startup_trace::is_enabled() {
        match std::fs::OpenOptions::new().read(true).write(true).open("/dev/null") {
            Ok(null) => {
                // SAFETY: plain arguments on open descriptors.
                if unsafe { libc::dup2(null.as_raw_fd(), 2) } == -1 {
                    fail(format!("cannot take the null device: {}", std::io::Error::last_os_error()));
                }
            }
            Err(e) => fail(format!("cannot open the null device: {e}")),
        }
    }
    // The worker's variables, on top of the environment it inherits.
    // SAFETY: the child is single-threaded (just forked), so no other
    // thread reads the environment.
    for (k, v) in envs {
        unsafe { std::env::set_var(k, v) };
    }
    // SAFETY: ends the child without running the parent's destructors.
    unsafe { libc::_exit(crate::worker::main() as i32) };
}

#[cfg(test)]
mod tests {
    use super::{Status, death_status_at, releasable};
    use std::time::{Duration, Instant};

    #[test]
    fn a_death_received_after_the_deadline_is_a_timeout() {
        let deadline = Instant::now();
        assert_eq!(death_status_at(deadline, deadline, false), Status::Timeout);
        assert_eq!(death_status_at(deadline + Duration::from_millis(1), deadline, false), Status::Timeout);
        assert_eq!(death_status_at(deadline + Duration::from_millis(1), deadline, true), Status::Timeout);
    }

    #[test]
    fn a_death_received_before_the_deadline_keeps_its_cause() {
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(death_status_at(Instant::now(), deadline, false), Status::WorkerDied);
        assert_eq!(death_status_at(Instant::now(), deadline, true), Status::Cancelled);
    }

    // Worker 1; verified console host 2; anything else is leftover work
    // or unidentifiable, and fails closed.
    fn is_console_host(pid: u32) -> bool {
        pid == 2
    }

    #[test]
    fn a_worker_alone_or_with_its_console_host_is_releasable() {
        assert!(releasable(&[1], 1, is_console_host));
        assert!(releasable(&[1, 2], 1, is_console_host));
        assert!(releasable(&[2, 1], 1, is_console_host));
    }

    #[test]
    fn leftover_ambiguous_or_workerless_membership_is_not_releasable() {
        assert!(!releasable(&[], 1, is_console_host));
        assert!(!releasable(&[2], 1, is_console_host));
        assert!(!releasable(&[3], 1, is_console_host));
        assert!(!releasable(&[1, 3], 1, is_console_host));
        assert!(!releasable(&[1, 9], 1, is_console_host));
        assert!(!releasable(&[1, 2, 3], 1, is_console_host));
        // Two console hosts is ambiguous membership, even verified ones.
        assert!(!releasable(&[1, 2, 2], 1, is_console_host));
    }
}
