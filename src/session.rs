//! The server's side of running commands: one warm worker at a time.
//!
//! A [`Session`] keeps one `lajush worker` process ([`crate::worker`]) ready,
//! each in its own kill-on-close [`Job`]. A session runs one call at a time;
//! the MCP server keeps one session per call running at once. A call's
//! deadline starts when the call starts running.
//!
//! After each call the worker is checked for work left behind: background
//! tasks it reports, output pipes still held, or processes in its job that
//! were not there when it started. A worker with any of these is retired:
//! its request stream is closed, so it exits once that work ends, and its
//! frames are still read (and dropped) so it never blocks on them. Its job
//! is closed once no process is left in it. A worker that times out, is
//! cancelled or dies is stopped with its whole process tree. In every case a
//! replacement starts at once, so it is usually ready for the next call.
//!
//! Dropping the session closes every job: all workers and everything they
//! started end with it.

use std::ffi::OsString;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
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

    /// The install's current version's `worker` mode, when the versioned
    /// layout is in place, else this executable's. A long-lived server
    /// (HTTP) calls this when a new session starts, so the session's
    /// workers come from the version the install points at now, not from
    /// the binary the server was started from.
    pub fn current() -> std::io::Result<Self> {
        Ok(Self { program: crate::self_exe::current_program()?, args: vec!["worker".into()], envs: Vec::new() })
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
    /// work goes on, and the next call runs in a new worker.
    Background { exit: u8 },
    /// The deadline passed; the command and everything it started were stopped.
    Timeout,
    /// The caller cancelled; the command and everything it started were stopped.
    Cancelled,
    /// The worker ended before the command finished.
    WorkerDied,
    /// The command could not be run.
    Error(String),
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
}

impl Session {
    /// Starts the first worker right away, so it is warm by the first call.
    pub fn new(config: Config, program: WorkerProgram) -> Self {
        let current = match Worker::spawn(&program, config.frame_limit) {
            Ok(worker) => Some(worker),
            // A worker that never starts used to vanish in `.ok()`: the
            // first call then silently paid for a cold start, and nothing
            // said why.
            Err(e) => {
                crate::mcp::trace(&format!("lajush: the first worker did not start: {e}"));
                None
            }
        };
        Self { config, program, current, retired: Vec::new(), next_id: 1, spare: true }
    }

    /// A session with no worker yet: one starts with the first call.
    pub fn cold(config: Config, program: WorkerProgram) -> Self {
        Self { config, program, current: None, retired: Vec::new(), next_id: 1, spare: true }
    }

    /// A session for one call: its worker starts with the call, and none
    /// waits after it (`lajush run`).
    pub fn single(config: Config, program: WorkerProgram) -> Self {
        Self { spare: false, ..Self::cold(config, program) }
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
            None => match Worker::spawn(&self.program, limit) {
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
        let sent = worker.requests.as_mut().is_some_and(|r| write_frame(r, &request, limit).is_ok());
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
                    // A single session drops its worker after the call: what it left
                    // running ends then, so its job need not be looked at.
                    let clean = pipes_closed && background == 0 && !(self.spare && worker.has_new_processes());
                    break if clean { Status::Done { exit } } else { Status::Background { exit } };
                }
                // Output of an earlier request, or a stray Ready.
                Ok(Event::Reply(_)) => {}
                Ok(Event::Ended) | Err(RecvTimeoutError::Disconnected) => break Status::WorkerDied,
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
            match Worker::spawn(&self.program, self.config.frame_limit) {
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
    /// job open until that work ends.
    fn retire(&mut self, mut worker: Worker) {
        worker.requests = None;
        // Dropping the receiver makes the frame reader drop what it reads.
        worker.events = None;
        self.retired.push(worker);
    }

    /// Lets go of retired workers whose jobs are empty.
    fn reap(&mut self) {
        self.retired.retain_mut(|w| {
            let done = matches!(w.job.active_processes(), Ok(0));
            if done {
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

/// One worker process and its job.
struct Worker {
    child: Child,
    job: Job,
    requests: Option<ChildStdin>,
    events: Option<Receiver<Event>>,
    /// Process ids in the job when the worker said it was ready.
    baseline: Option<Vec<u32>>,
}

impl Worker {
    /// Starts a worker and puts it in its job before it is sent anything.
    fn spawn(program: &WorkerProgram, frame_limit: u32) -> Result<Self, String> {
        let mut command = Command::new(&program.program);
        command
            .args(&program.args)
            .envs(program.envs.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        #[cfg(unix)]
        crate::job::prepare(&mut command);
        let mut child = command.spawn().map_err(|e| format!("cannot start a worker ({}): {e}", program.program.display()))?;
        let job = match Job::new().and_then(|job| job.assign(&child).map(|()| job)) {
            Ok(job) => job,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("cannot put the worker in a job: {e}"));
            }
        };
        let requests = child.stdin.take();
        let mut frames = child.stdout.take().expect("stdout is piped");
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
        Ok(Self { child, job, requests, events: Some(receiver), baseline: None })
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
                Ok(Event::Ended) | Err(RecvTimeoutError::Disconnected) => return Err(NotReady::Ended),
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

    /// Stops the worker and everything it started.
    fn stop(mut self) {
        let _ = self.job.terminate(1);
        let _ = self.child.wait();
    }
}
