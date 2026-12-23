//! `lajush run` in this process (#26 C2), on Windows by default: a second copy of this program cost more than the command. The shell runs through the core the worker uses ([`crate::exec_core`]), so cap, streams, stdin, cwd and exit status are the worker's. Before anything runs, this process joins a kill-on-close job of its own ([`Containment`]), whose handle it leaks on purpose: every descendant is in it from its first instruction and ends in the instant this process does. If the job cannot be made, nothing has run yet and the caller falls back to the worker; once joined there is no fallback, because a command must never run twice.
//! The waiting thread enforces a timeout (124), a closed output pipe cancels (130, then the host-write status), a panic in the shell is the worker-died status (137), and `kill -9 $$` through lajush's own `kill` ends the shell alone, with that status. A hard crash, an abort, or another program that ends this process keeps the system's own status, and final output may be lost. Ctrl-C is the shell's while it waits for a program or has a `trap` for it ([`crate::foreground`]); else the console ends the process, and the job its tree. `LAJUSH_FORCE_WORKER=1` runs the command in a worker even on Windows, `LAJUSH_FORCE_SINGLE_PROCESS=1` here even off it.

use std::fs::File;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, sync_channel};
use std::sync::{Arc, Once};

use std::time::{Duration, Instant};

use crate::config::{CallTimeout, Config};
use crate::exec_core::{Call, CoreOutcome, Others, Prepared, Readers};
use crate::proto::chunk_capacity;
use crate::session::{Status, Stream, death_status_at};

/// `LAJUSH_FORCE_WORKER=1`: run `lajush run` in a worker, even on Windows.
pub const FORCE_WORKER_VAR: &str = "LAJUSH_FORCE_WORKER";
/// `LAJUSH_FORCE_SINGLE_PROCESS=1`: run `lajush run` in this process,
/// even off Windows (tests; see the module docs).
pub const FORCE_SINGLE_VAR: &str = "LAJUSH_FORCE_SINGLE_PROCESS";

/// How often the waiting thread looks at the cancel flag: the session's cancel poll, so a closed pipe stops the command as promptly here as it stopped the worker.
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// How long past the deadline the watchdog waits before ending the
/// process itself. The waiting thread normally claims the timeout at the
/// deadline; the watchdog is only for when it cannot — blocked writing
/// to a full output pipe whose reader is gone or stalled, where the
/// worker path hung in the same write. The grace changes nothing
/// observable on the normal path.
const WATCHDOG_GRACE: Duration = Duration::from_millis(500);

/// Chunks queued between the reader threads and the waiting thread: the
/// session's event queue, so backpressure on a fast command matches.
const EVENT_QUEUE: usize = 64;

/// Which backend a `lajush run` uses, decided before anything runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Single,
    Worker,
}

/// The dispatch decision, pure for tests: the force-worker override wins
/// over everything (it is the rollback), then the force-single override,
/// then the platform default — single-process on Windows, worker
/// elsewhere.
fn decide(force_worker: bool, force_single: bool, windows: bool) -> Backend {
    if force_worker {
        Backend::Worker
    } else if force_single || windows {
        Backend::Single
    } else {
        Backend::Worker
    }
}

/// Whether the environment asks for this backend at all. Containment can
/// still refuse it in [`try_start`], before anything runs.
fn wanted() -> bool {
    let force_worker = std::env::var(FORCE_WORKER_VAR).ok().as_deref() == Some("1");
    let force_single = std::env::var(FORCE_SINGLE_VAR).ok().as_deref() == Some("1");
    decide(force_worker, force_single, cfg!(windows)) == Backend::Single
}

/// The command's tree, contained. On Windows this process is in the job;
/// off Windows (the forced test path) descendants are found by scanning
/// for them instead, against the baseline taken before the command ran.
struct Containment {
    /// The kill-on-close job this process joined. Held open, never read
    /// after the join: ending this process closes the last handle (the
    /// job is unnamed and its handle is not inheritable, so no descendant
    /// holds another), and that close ends the whole tree in the same
    /// instant the background tasks in this process die — there is no
    /// order in which a descendant's death can wake one to run on.
    /// Killing descendants by name first, then exiting, gave exactly
    /// that window: the poll between the kill and the exit let a
    /// background task run its next command (observed on Windows and
    /// Linux CI at f25b43c, `echo late` after a killed `sleep`).
    #[cfg(windows)]
    _job: crate::job::Job,
    /// Processes that were already here before the command: its
    /// descendants (normally none) off Windows.
    #[cfg(not(windows))]
    baseline: Vec<u32>,
}

impl Containment {
    /// Makes the containment, or fails before anything has run and
    /// changed: the caller then falls back to the worker.
    fn try_new() -> std::io::Result<Self> {
        #[cfg(windows)]
        {
            let job = crate::job::Job::new()?;
            job.assign_self()?;
            crate::startup_trace::mark("c2-job-assigned");
            Ok(Self { _job: job })
        }
        #[cfg(not(windows))]
        {
            let baseline = descendants();
            let subreaper = crate::job::set_child_subreaper();
            crate::startup_trace::mark(if subreaper { "c2-subreaper-ok" } else { "c2-subreaper-none" });
            crate::job::start_own_session();
            Ok(Self { baseline })
        }
    }

    /// Ends this process with `code`, and everything the command left running with it, once the caller has flushed its output: on Windows the exit closes the job's last handle, which ends the tree and the console host. The waiting thread and the watchdog can both come here; the first ends the process and the other waits for that.
    /// @param code: the exit status.
    fn end_process(&self, code: i32) -> ! {
        static ENDING: AtomicBool = AtomicBool::new(false);
        if ENDING.swap(true, Ordering::AcqRel) {
            loop {
                std::thread::park();
            }
        }
        crate::startup_trace::mark("c2-end-tree");
        #[cfg(windows)]
        std::process::exit(code);
        #[cfg(not(windows))]
        crate::job::end_with_tree(code, &self.baseline)
    }
}

/// This process's descendants, by the children files (off Windows;
/// the forced test path's containment scan).
#[cfg(not(windows))]
fn descendants() -> Vec<u32> {
    let me = std::process::id();
    let mut found = Vec::new();
    let mut queue = vec![me];
    while let Some(parent) = queue.pop() {
        for pid in crate::job::child_pids(parent) {
            if pid != me && !found.contains(&pid) {
                found.push(pid);
                queue.push(pid);
            }
        }
    }
    found
}

/// What the execution thread tells the waiting thread.
enum Event {
    /// The shell is built and the command is about to run, once the
    /// waiting thread says go: the worker's `Ready`.
    Ready,
    Chunk(Stream, Vec<u8>),
    Done(CoreOutcome),
    /// The shell died mid-command (panic, or it killed itself): the
    /// session's worker-died.
    Died,
    /// The shell never started (runtime or shell build failed): the
    /// session's worker-ended-while-starting.
    Ended,
}

/// One single-process run, started before the config loads so the shell
/// build overlaps it, as the worker's start did.
pub struct SingleProcess {
    command: String,
    cwd: Option<String>,
    frame_limit: u32,
    /// How long the shell may take to say it is ready, from the config
    /// once attached.
    ready: Duration,
    /// The configured call timeout, from the config once attached.
    timeout: CallTimeout,
    containment: Arc<Containment>,
    events: Receiver<Event>,
    config_tx: Option<Sender<Config>>,
    go_tx: Option<Sender<()>>,
    /// Set when a terminal outcome is claimed, so the watchdog stands
    /// down: only one outcome wins.
    claimed: Arc<AtomicBool>,
}

/// The outcome of trying to start single-process: it started, or the
/// caller runs the command in a worker with the stdin handed back.
pub enum Start {
    Single(Box<SingleProcess>),
    Worker(Option<File>),
}

/// Starts the command in this process when the dispatch wants it and containment can be made; otherwise hands the stdin back for the worker, and nothing has run. Once it returns `Single`, there is no fallback. The caller must be single-threaded, as the CLI's one-shot `run` is: the worker's stdin variable is removed from the environment here, before any thread starts, so the shell never sees it.
/// @param command: what to run. @param cwd: where, or here. @param stdin: the command's input. @param frame_limit: the worker's limit on a request, kept here.
pub fn try_start(command: &str, cwd: Option<&str>, stdin: Option<File>, frame_limit: u32) -> Start {
    if !wanted() {
        return Start::Worker(stdin);
    }
    let containment = match Containment::try_new() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            crate::startup_trace::mark("c2-fallback-worker");
            crate::mcp::trace(&format!("lajush: single-process containment could not be made ({e}); running in a worker instead"));
            return Start::Worker(stdin);
        }
    };
    // The job handle must outlive this process's own exit path: dropping
    // the last reference while this process is in the job would kill it
    // (kill-on-close) and change its exit status. Leak one reference;
    // the operating system closes the handle as the process ends, which
    // ends anything the command left. Off Windows there is no handle,
    // and the leak is one small allocation in a one-shot process.
    std::mem::forget(Arc::clone(&containment));
    // SAFETY: the caller is single-threaded and no thread has started
    // yet, so none reads the environment.
    unsafe { std::env::remove_var(crate::worker::STDIN_VAR) };
    install_panic_hook();
    let (events_tx, events) = sync_channel(EVENT_QUEUE);
    let (config_tx, config_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let exec = Exec {
        command: command.to_owned(),
        cwd: cwd.map(str::to_owned),
        stdin,
        frame_limit,
        events: events_tx,
        config: config_rx,
        go: go_rx,
    };
    let spawned = std::thread::Builder::new().name("lajush-c2-exec".into()).spawn(move || exec_main(exec));
    if let Err(e) = spawned {
        // Containment is joined, so there is no fallback: the run reports
        // the infrastructure failure as the session reported a worker
        // that ended while starting. The event channel is already
        // disconnected, which is what `run_raw` reads that from.
        crate::mcp::trace(&format!("lajush: the single-process execution thread did not start: {e}"));
    }
    Start::Single(Box::new(SingleProcess {
        command: command.to_owned(),
        cwd: cwd.map(str::to_owned),
        frame_limit,
        ready: Config::default().ready,
        timeout: Config::default().timeout,
        containment,
        events,
        config_tx: Some(config_tx),
        go_tx: Some(go_tx),
        claimed: Arc::new(AtomicBool::new(false)),
    }))
}

/// Panics in the shell must not print into the command's standard error:
/// in the worker they went to its null device. The hook stays silent
/// while single-process is active, except under startup tracing, where
/// the worker's stderr was inherited and its panics were visible too.
/// The traced panic goes out through the direct write, not the previous
/// hook: that hook takes the stderr lock the waiting thread holds for
/// the whole run, and a panic that waited on it would never reach the
/// execution boundary that reports it.
fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            if crate::startup_trace::is_enabled() {
                crate::startup_trace::write_direct(format!("{info}\n").as_bytes());
            }
        }));
    });
}

/// What the execution thread owns.
struct Exec {
    command: String,
    cwd: Option<String>,
    stdin: Option<File>,
    frame_limit: u32,
    events: std::sync::mpsc::SyncSender<Event>,
    config: Receiver<Config>,
    go: Receiver<()>,
}

/// Execution thread: builds runtime and shell while the caller loads config, then runs the command. It leaks the runtime at the end: shutting that down would wake a background task from its wait for a program, and the task would go on to its next step before [`Containment::end_process`].
/// @param exec: command, streams, config and event channels.
fn exec_main(exec: Exec) {
    crate::startup_trace::mark("c2-exec-started");
    let Exec { command, cwd, stdin, frame_limit, events, config, go } = exec;
    let sink_events = events.clone();
    let sink: crate::exec_core::Sink = Arc::new(move |_id, stream, bytes| {
        // A full queue is the backpressure; a disconnected one means the
        // waiting thread has its outcome and later output is dropped, as
        // the session dropped a retired worker's frames. Either way the
        // reader keeps draining the pipe, so the command never blocks on
        // output nobody is collecting.
        let _ = sink_events.send(Event::Chunk(stream, bytes.to_vec()));
    });
    // Reader threads first, so their spawn overlaps the shell build.
    let readers = Readers::new(sink, chunk_capacity(frame_limit).min(64 * 1024), "c2-readers-ready");
    // The worker's runtime shape, unchanged: two async threads, shell
    // tasks on the blocking pool (see `crate::worker`).
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .max_blocking_threads(crate::config::MAX_BLOCKING_THREADS)
        .build()
    {
        Ok(rt) => rt,
        Err(_) => {
            let _ = events.send(Event::Ended);
            return;
        }
    };
    crate::startup_trace::mark("c2-runtime");
    // The spawner cap is read from the environment directly, as the
    // standalone engine reads it: the whole config is still loading on
    // the waiting thread, and a bad cap fails that load before the
    // command runs, so the default here is never what a command runs
    // under when the variable is wrong.
    let cap = Config::max_shell_tasks_from_env().unwrap_or(crate::config::DEFAULT_SHELL_TASKS);
    let spawner = crate::spawner::ShellTaskSpawner::new(cap);
    let shell =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runtime.block_on(crate::engine::new_shell_with_spawner(spawner.clone()))));
    let shell = match shell {
        Ok(Ok(shell)) => shell,
        _ => {
            let _ = events.send(Event::Ended);
            crate::spawner::leave_runtime(runtime);
            return;
        }
    };
    crate::startup_trace::mark("c2-shell");
    // The config the caller loaded: without it the command does not run
    // (a broken config ends the run before this point, and dropping the
    // sender is what says so here).
    let Ok(config) = config.recv() else {
        crate::spawner::leave_runtime(runtime);
        return;
    };
    if let Some(file) = &stdin {
        let _ = crate::job::make_uninheritable(file);
    }
    let prepared = Prepared::with_shell(shell, stdin);
    crate::startup_trace::mark("c2-prepared");
    // Marks go out before the event they name: the waiting thread can
    // finish the run and end the process as soon as the event lands,
    // and a mark after the send was lost to that exit (c2-done-sent
    // missing on Windows CI at 0d32c80).
    crate::startup_trace::mark("c2-ready");
    if events.send(Event::Ready).is_err() {
        crate::spawner::leave_runtime(runtime);
        return;
    }
    // The waiting thread checks the command's size and the ready
    // deadline before saying go, as the session did before sending the
    // request: the command must not run before those checks pass.
    if go.recv().is_err() {
        crate::spawner::leave_runtime(runtime);
        return;
    }
    // The processes in the job before the command ran: this process
    // alone on Windows, where the job was made for it, and off Windows
    // when containment started a session of its own. When it could not,
    // everything already in the shared session is baseline and only
    // what the command starts counts as background work. Sorted: the
    // core binary-searches it.
    #[cfg(windows)]
    let baseline: Vec<u32> = vec![std::process::id()];
    #[cfg(not(windows))]
    let baseline: Vec<u32> = {
        let mut ids = crate::job::own_job_process_ids().unwrap_or_default();
        ids.sort_unstable();
        ids
    };
    let call = Call { id: 0, cwd: cwd.as_deref(), command: &command, others: Others::OwnJob(Some(baseline.as_slice())) };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(crate::exec_core::run_one(prepared, config.drain, &readers, &spawner, call))
    }));
    match outcome {
        Ok(outcome) => {
            if let Some(note) = &outcome.note {
                let _ = events.send(Event::Chunk(Stream::Stderr, note.clone().into_bytes()));
            }
            crate::startup_trace::mark("c2-done-sent");
            let _ = events.send(Event::Done(CoreOutcome { note: None, ..outcome }));
        }
        Err(_) => {
            let until = Instant::now() + Duration::from_millis(500);
            while readers.busy() > 0 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            crate::startup_trace::mark("c2-died-sent");
            let _ = events.send(Event::Died);
        }
    }
    std::mem::forget(runtime);
}

impl SingleProcess {
    /// Attaches the config the caller loaded, as the session's attach
    /// did: the execution thread runs nothing until it arrives.
    pub fn set_config(&mut self, config: Config) {
        self.ready = config.ready;
        self.timeout = config.timeout;
        if let Some(tx) = self.config_tx.take() {
            let _ = tx.send(config);
        }
    }

    /// Runs the command, handing each piece of its output to `sink` as it comes, and returns how it ended and when the call started: the session's `run_raw` contract, deadline, cancel and statuses included, so the CLI's cap and exit-status code is shared.
    /// @param timeout: for this call, or the configured one. @param cancel: set to stop it. @param sink: takes each piece of output.
    pub fn run_raw(
        &mut self,
        timeout: Option<CallTimeout>,
        cancel: Option<&AtomicBool>,
        sink: &mut dyn FnMut(Stream, &[u8]),
    ) -> (Status, Instant) {
        let start = Instant::now();
        let deadline = start + timeout.unwrap_or(self.timeout).get();
        // The frame limit still bounds the command, as it did when the
        // command travelled in a frame: the same check, the same
        // message, before the command runs.
        let request_len = request_len(self.cwd.as_deref(), &self.command);
        if request_len > self.frame_limit as usize {
            let message = format!("the command is {request_len} bytes; the most is {} (LAJUSH_FRAME_LIMIT)", self.frame_limit);
            return (Status::Error(message), start);
        }
        self.spawn_watchdog(deadline);
        // Wait for the shell to be ready, as the session waited for the
        // worker: the call's deadline first is a timeout, the ready
        // deadline first is an infrastructure error.
        let ready_by = Instant::now() + self.ready;
        loop {
            let now = Instant::now();
            let by = deadline.min(ready_by);
            if now >= by {
                self.claim();
                return if deadline < ready_by {
                    (Status::Timeout, start)
                } else {
                    (Status::Error(format!("the worker did not start within {} ms (LAJUSH_READY_MS)", self.ready.as_millis())), start)
                };
            }
            match self.events.recv_timeout(by - now) {
                Ok(Event::Ready) => break,
                // Output cannot precede the command; anything else here
                // is the shell failing to start.
                Ok(Event::Chunk(..)) => {}
                Ok(Event::Ended) | Ok(Event::Died) | Ok(Event::Done(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.claim();
                    return if Instant::now() >= deadline && deadline < ready_by {
                        (Status::Timeout, start)
                    } else {
                        (Status::Error("the worker ended while starting".into()), start)
                    };
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        crate::startup_trace::mark("c2-ready-received");
        if let Some(go) = self.go_tx.take() {
            let _ = go.send(());
        }
        let status = loop {
            // Checked on every pass, as the session checked: a command
            // that prints steadily never leaves the queue empty long
            // enough for a receive to time out.
            let now = Instant::now();
            if now >= deadline {
                break Status::Timeout;
            }
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                break Status::Cancelled;
            }
            let wait = (deadline - now).min(CANCEL_POLL);
            match self.events.recv_timeout(wait) {
                Ok(Event::Chunk(stream, bytes)) => sink(stream, &bytes),
                Ok(Event::Done(outcome)) => {
                    crate::startup_trace::mark("c2-done-received");
                    let clean = outcome.pipes_closed && outcome.background == 0;
                    break if clean { Status::Done { exit: outcome.exit } } else { Status::Background { exit: outcome.exit } };
                }
                Ok(Event::Died) | Ok(Event::Ended) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break death_status_at(Instant::now(), deadline, cancel.is_some_and(|c| c.load(Ordering::Acquire)));
                }
                Ok(Event::Ready) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        // One outcome, claimed so the watchdog cannot turn a finished
        // command into a timeout while the caller finishes its output.
        // The tree is ended in `finish`, at the last moment, together
        // with this process: ending a descendant earlier would wake the
        // in-process background task waiting on it, which could then
        // run its next command (the `echo late > file` after a killed
        // `sleep`) while the caller is still finishing the cap. In the
        // worker that task died with the worker process; here it dies
        // with this process, in the same instant as the tree.
        self.claim();
        (status, start)
    }

    /// Ends the run: this process with `code`, and the tree the command
    /// left with it, in the same instant (see [`Containment::end_process`]
    /// and the claim in `run_raw`). Clean or not, nothing the command
    /// started outlives the run, as nothing outlived the worker.
    /// Never returns.
    pub fn finish(self, code: u8) -> ! {
        self.containment.end_process(i32::from(code))
    }

    fn claim(&self) {
        self.claimed.store(true, Ordering::Release);
    }

    /// The hard-timeout backstop: if no outcome is claimed by the
    /// deadline plus [`WATCHDOG_GRACE`] — the waiting thread is blocked
    /// where it cannot enforce the deadline itself — end the tree and
    /// the process with the timeout status. Independent of the runtime
    /// and the shell, so a stuck shell cannot stall it.
    fn spawn_watchdog(&self, deadline: Instant) {
        let claimed = Arc::clone(&self.claimed);
        let containment = Arc::clone(&self.containment);
        let _ = std::thread::Builder::new().name("lajush-c2-watchdog".into()).spawn(move || {
            let fire_at = deadline + WATCHDOG_GRACE;
            loop {
                if claimed.load(Ordering::Acquire) {
                    return;
                }
                let now = Instant::now();
                if now >= fire_at {
                    break;
                }
                std::thread::sleep((fire_at - now).min(Duration::from_millis(100)));
            }
            if claimed.load(Ordering::Acquire) {
                return;
            }
            containment.end_process(124);
        });
    }
}

/// The encoded request's length, as the session measured it before
/// sending: tag, id, cwd length and text, command text. The command is
/// bounded by the frame limit even though no frame carries it now.
fn request_len(cwd: Option<&str>, command: &str) -> usize {
    1 + 8 + 4 + cwd.map_or(0, str::len) + command.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_defaults_to_single_on_windows_and_worker_elsewhere() {
        assert_eq!(decide(false, false, true), Backend::Single);
        assert_eq!(decide(false, false, false), Backend::Worker);
    }

    #[test]
    fn force_worker_wins_over_everything() {
        assert_eq!(decide(true, false, true), Backend::Worker);
        assert_eq!(decide(true, true, true), Backend::Worker);
        assert_eq!(decide(true, true, false), Backend::Worker);
    }

    #[test]
    fn force_single_runs_here_off_windows() {
        assert_eq!(decide(false, true, false), Backend::Single);
    }

    #[test]
    fn request_len_matches_the_encoded_frame() {
        for (cwd, command) in [(None, "true"), (Some(""), "true"), (Some("C:\\tmp ü"), "echo é"), (None, "")] {
            let encoded = crate::proto::Request::Run { id: 1, cwd: cwd.map(str::to_owned), command: command.to_owned() }.encode();
            assert_eq!(request_len(cwd, command), encoded.len(), "{cwd:?} {command:?}");
        }
    }
}
