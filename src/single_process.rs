//! `lajush run` in this process (#26 C2): the command's shell runs here
//! instead of in a worker process, on Windows by default.
//!
//! Starting a second copy of this program to run `true` cost more than the
//! command: the worker's image load, runtime and shell build sat on the
//! measured path while the parent waited. Here the parent builds the shell
//! itself, through the same execution core the worker uses
//! ([`crate::exec_core`]), so cap, shaping, streams, stdin, cwd, config
//! and exit-status semantics are the worker's by construction, not by
//! reimplementation. `run_batch` and the MCP tools keep their workers:
//! a process that serves more than one command must be able to retire a
//! shell, and this one is spent after its single command.
//!
//! Containment is not given up with the worker. Before anything runs,
//! this process joins a kill-on-close job of its own ([`Containment`]),
//! so every descendant is in the job from its first instruction — no
//! spawn/assign race — and nothing the command started outlives this
//! process: when the command ends, times out or is cancelled, this
//! process ends, the operating system closes the job handle it leaked
//! on purpose, and the tree ends in that same instant — a background
//! task in this process gets no window to run on after a descendant's
//! death, as it got none when the worker died.
//! If the job cannot be made or joined, nothing has run yet and the
//! caller falls back to the worker; once joined there is no fallback,
//! because a command must never run twice.
//!
//! What a supervisor process used to normalize, this process now reports
//! itself: a timeout is enforced by the waiting thread exactly as the
//! session enforced it (124), a closed output pipe cancels (130, then
//! the host-write status), and a recoverable panic in the shell is the
//! worker-died status (137) the session reported when its worker died.
//! `kill -9 $$` through lajush's own `kill` builtin is intercepted the
//! same way (see [`note_self_kill`]). What cannot be normalized is a
//! hard crash, an abort, or another program ending this process: the
//! native termination status stands, final output may be lost, and no
//! `died` line is printed — where the worker's parent reported 137.
//! That divergence is inherent to one process and is recorded on #26;
//! it needs the owner's explicit acceptance before this merges.
//!
//! Ctrl-C and Ctrl-Break keep the worker's contract by having no handler
//! at all: the console ends this process as it ended the parent (and the
//! job ends the tree), with the console's own status. A handler turning
//! it into 130 would be a new contract, not parity.
//!
//! Overrides: `LAJUSH_FORCE_WORKER=1` runs the command in a worker even
//! on Windows (the emergency rollback, and the differential tests'
//! oracle); `LAJUSH_FORCE_SINGLE_PROCESS=1` runs it here even off
//! Windows, where the default stays the worker — that path exists for
//! the shared-core differential tests and has no job containment, only
//! a descendant scan, so it is not a production backend there.

use std::fs::File;
#[cfg(not(windows))]
use std::sync::atomic::AtomicI32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, sync_channel};
use std::sync::{Arc, Once};

/// Processes recorded while a command ran: pid and start time.
#[cfg(not(windows))]
type SeenProcesses = Arc<std::sync::Mutex<Vec<(u32, Option<u64>)>>>;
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

/// How often the waiting thread looks at the cancel and self-kill flags:
/// the session's cancel poll, so a closed pipe stops the command as
/// promptly here as it stopped the worker.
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

/// Whether this process is running a command single-process: the `kill`
/// builtin asks before ending its own shell.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// The command ended its own shell through the `kill` builtin.
static SELF_KILLED: AtomicBool = AtomicBool::new(false);

/// The panic payload the `kill` builtin unwinds with when the command
/// kills its own shell: caught at the execution boundary and reported as
/// the worker-died status, never printed.
pub struct SelfKill;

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
    #[allow(dead_code)]
    job: crate::job::Job,
    /// Processes that were already here before the command: its
    /// descendants (normally none) off Windows.
    #[cfg(not(windows))]
    baseline: Vec<u32>,
    /// Whether this process leads a session of its own off Windows, so
    /// the command's tree is found by session — including a descendant
    /// reparented out of the parent chain, which the descendant scan
    /// alone misses — as the worker's tree is found by its session.
    /// False when this process already led its process group and could
    /// not start a session; the descendant scan is the fallback.
    #[cfg(not(windows))]
    own_session: bool,
    /// Every process seen in the tree while the command ran, by pid and
    /// start time: a descendant that daemonizes — reparents to init and
    /// starts its own session — leaves both scans before teardown, but
    /// it was in the tree when it started, and the tracker that records
    /// these saw it then (the `echo late` at 4ef4fea: the one extra
    /// found at teardown was killed and confirmed gone, and the late
    /// file was written anyway by something no longer in the tree).
    #[cfg(not(windows))]
    seen: SeenProcesses,
    /// Whether the tracker thread is still recording.
    #[cfg(not(windows))]
    tracking: Arc<AtomicBool>,
    /// A cgroup v2 group this process moved itself into before the
    /// command ran, when the system let it: every descendant inherits
    /// it, daemonized or not, so teardown names the whole tree from
    /// `cgroup.procs` instead of racing a tracker against a double
    /// fork (the `echo late` at e893f22: busy tracker recorded only
    /// the one extra, it was killed and confirmed gone, and the late
    /// file was written anyway). The parent group is kept so this
    /// process can move back out and remove the group at teardown.
    /// `None` when no group could be made; the scans and tracker are
    /// the fallback then.
    #[cfg(not(windows))]
    cgroup: Option<(std::path::PathBuf, std::path::PathBuf)>,
    /// The waiting thread's id, spared by the freeze the execution
    /// thread runs before it reports the outcome: every other thread
    /// parks then, so no background task can run its next command in
    /// the window between the foreground ending and this process
    /// ending (the `echo late` at 39e395e, written before the run
    /// returned although every thread left at teardown was parked).
    #[cfg(not(windows))]
    waiting_tid: AtomicI32,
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
            Ok(Self { job })
        }
        #[cfg(not(windows))]
        {
            let baseline = descendants();
            let cgroup = make_cgroup();
            crate::startup_trace::mark(if cgroup.is_some() { "c2-cgroup-ok" } else { "c2-cgroup-none" });
            let subreaper = crate::job::set_child_subreaper();
            crate::startup_trace::mark(if subreaper { "c2-subreaper-ok" } else { "c2-subreaper-none" });
            let own_session = crate::job::start_own_session();
            let seen: SeenProcesses = Arc::new(std::sync::Mutex::new(Vec::new()));
            let tracking = Arc::new(AtomicBool::new(true));
            // Record the tree while the command runs, so a descendant
            // that daemonizes out of both scans is still named at
            // teardown (see `seen`). One scan a millisecond: this is
            // the forced test path off Windows, and a daemon can leave
            // the tree within a millisecond of starting.
            {
                let (seen, tracking) = (Arc::clone(&seen), Arc::clone(&tracking));
                let me = std::process::id();
                let _ = std::thread::Builder::new().name("lajush-c2-track".into()).spawn(move || {
                    // Walk the children files of every process known
                    // so far: a handful of small reads, fast enough to
                    // name a descendant in the moment before it
                    // daemonizes out of the tree, where a full session
                    // scan of /proc was too slow to catch it (the
                    // `echo late` at 20196f9, tracker recording only
                    // the one extra teardown already found).
                    let mut known = vec![me];
                    while tracking.load(Ordering::Acquire) {
                        let mut fresh = Vec::new();
                        for parent in &known {
                            for pid in child_pids(*parent) {
                                if pid != me && !known.contains(&pid) && !fresh.contains(&pid) {
                                    fresh.push(pid);
                                }
                            }
                        }
                        for pid in fresh {
                            known.push(pid);
                            let start = crate::job::process_start_time(pid);
                            let mut seen = seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            if !seen.iter().any(|(seen_pid, seen_start)| *seen_pid == pid && *seen_start == start) {
                                seen.push((pid, start));
                            }
                        }
                        // No sleep: a descendant can fork, daemonize
                        // and reparent inside a millisecond, leaving
                        // its parent's children file before a sleeping
                        // tracker looks again (the `echo late` at
                        // 4838afc, seen-1 the extra itself and nothing
                        // it started). This is the forced test path
                        // off Windows; yielding keeps the walk from
                        // starving the command it watches.
                        std::thread::yield_now();
                    }
                });
            }
            Ok(Self { baseline, own_session, seen, tracking, cgroup, waiting_tid: AtomicI32::new(0) })
        }
    }

    /// Records the waiting thread, so the outcome freeze spares it.
    fn set_waiting_thread(&self) {
        #[cfg(not(windows))]
        self.waiting_tid.store(crate::job::current_tid(), Ordering::Release);
    }

    /// Parks every thread but this one and the waiting thread: called
    /// by the execution thread just before it reports the outcome, so
    /// a background task cannot run its next command while the caller
    /// finishes the output and ends the process. On Windows the job
    /// close ends the tree with the process and no freeze is needed.
    fn freeze(&self) {
        #[cfg(not(windows))]
        {
            let waiting = self.waiting_tid.load(Ordering::Acquire);
            crate::job::stop_other_threads((waiting != 0).then_some(waiting));
        }
    }

    /// Ends this process with `code`, and everything the command left
    /// running with it. Never returns: this process is spent, and
    /// returning would give background tasks a window the worker's
    /// death never gave them. The caller has already finished and
    /// flushed the output.
    fn end_process(&self, code: i32) -> ! {
        #[cfg(windows)]
        {
            // Nothing to kill by name: process exit closes the job's
            // last handle and the tree ends with this process (see the
            // field docs), console host included.
            std::process::exit(code)
        }
        #[cfg(not(windows))]
        {
            self.end_tree();
            crate::job::exit_now(code)
        }
    }

    /// The processes the command left running: in this process's own
    /// session when it has one (which catches a descendant reparented
    /// out of the parent chain), otherwise descended from this process
    /// and not in the baseline.
    #[cfg(not(windows))]
    fn extras(&self) -> Vec<u32> {
        let me = std::process::id();
        let mut extras = scan_extras(me, &self.baseline, self.own_session);
        // Plus everything the tracker saw while the command ran and
        // that is still the same process (pid and start time): a
        // daemonized descendant is in neither scan now, but it was
        // recorded before it left.
        // Try-lock only: the outcome freeze may have parked the
        // tracker while it held this mutex, and a parked thread never
        // releases it, so waiting here would deadlock teardown
        // (Brian HOLD at 5148a79). The scans and cgroup still name
        // the tree when the recorded list cannot be read.
        if let Ok(seen) = self.seen.try_lock() {
            for (pid, start) in seen.iter() {
                if !extras.contains(pid) && crate::job::process_start_time(*pid) == *start && start.is_some() {
                    extras.push(*pid);
                }
            }
        }
        // Plus everything still in the cgroup: a daemonized descendant
        // is in neither scan and may have beaten the tracker, but it
        // inherited the group and stays in it.
        if let Some((group, _)) = &self.cgroup {
            for pid in cgroup_pids(group) {
                if pid != me && !extras.contains(&pid) {
                    extras.push(pid);
                }
            }
        }
        extras
    }

    /// Ends everything the command left running, in an order that gives
    /// no background task a window to run on: descendants are stopped
    /// where they stand (they start nothing more, and a task waiting on
    /// one does not wake), this process's other threads are stopped (a
    /// background task cannot run its next command), and only then are
    /// the descendants killed. The scan repeats while new descendants
    /// appear — one spawning before its stop landed is caught by the
    /// next look — bounded, as the worker's teardown was.
    #[cfg(not(windows))]
    fn end_tree(&self) {
        self.tracking.store(false, Ordering::Release);
        crate::startup_trace::mark("c2-end-tree");
        let until = Instant::now() + Duration::from_secs(2);
        let mut extras = self.extras();
        loop {
            for pid in &extras {
                crate::job::stop_process(*pid);
            }
            let now = self.extras();
            let grew = now.iter().any(|pid| !extras.contains(pid));
            extras = now;
            if !grew || Instant::now() >= until {
                break;
            }
        }
        crate::job::stop_other_threads(None);
        // Look once more with the threads parked: anything started
        // while they were parking is in this scan and ends too, and
        // nothing parked can start more after it.
        for pid in self.extras() {
            if !extras.contains(&pid) {
                extras.push(pid);
            }
        }
        if let Ok(seen) = self.seen.try_lock() {
            crate::startup_trace::mark(&format!("c2-seen-{}", seen.len()));
            for (pid, start) in seen.iter() {
                let (parent, session) = crate::job::process_parent_session(*pid).unwrap_or((0, 0));
                let image = crate::job::image_basename(*pid).unwrap_or_default().replace(char::is_whitespace, "-");
                let same = crate::job::process_start_time(*pid) == *start && start.is_some();
                crate::startup_trace::mark(&format!("c2-seen-{pid}-parent-{parent}-session-{session}-{image}-same-{same}"));
            }
        } else {
            crate::startup_trace::mark("c2-seen-locked");
        }
        crate::startup_trace::mark(&format!("c2-tree-kill-{}", extras.len()));
        for pid in &extras {
            let (parent, session) = crate::job::process_parent_session(*pid).unwrap_or((0, 0));
            let image = crate::job::image_basename(*pid).unwrap_or_default().replace(char::is_whitespace, "-");
            let cmdline = crate::job::process_cmdline(*pid);
            crate::startup_trace::mark(&format!("c2-extra-{pid}-parent-{parent}-session-{session}-{image}-{cmdline}"));
            crate::job::kill_process(*pid);
        }
        // Return at once so the caller ends this process in the same
        // instant: waiting here for the tree to be gone gave the
        // background task the window it needed — its `sleep` child
        // died, the task woke despite the freeze, and `echo late`
        // wrote its file before this process exited (existed_at_return
        // at 1da8dd7, parked 4 of 4, extra `lajush sleep 2` killed and
        // confirmed gone, late file already written). A SIGKILL
        // signalled to a stopped descendant is delivered by the kernel
        // whether or not this process stays to watch it die, and the
        // background task dies with this process before it can run
        // its next command, as it died with the worker.
    }
}

/// Makes a cgroup v2 group under this process's current group and
/// moves this process into it, so every descendant the command starts
/// inherits it however it daemonizes. Returns the group and its
/// parent, or `None` when the system does not let this process make
/// or join a group (no cgroup v2, no delegation): containment then
/// falls back to the scans and tracker, as before.
#[cfg(not(windows))]
fn make_cgroup() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let current = text.lines().find_map(|line| line.strip_prefix("0::"))?;
    let parent = std::path::Path::new("/sys/fs/cgroup").join(current.trim_start_matches('/'));
    let group = parent.join(format!("lajush-c2-{}", std::process::id()));
    std::fs::create_dir(&group).ok()?;
    if std::fs::write(group.join("cgroup.procs"), std::process::id().to_string()).is_err() {
        let _ = std::fs::remove_dir(&group);
        return None;
    }
    Some((group, parent))
}

/// The processes in cgroup `group` right now.
#[cfg(not(windows))]
fn cgroup_pids(group: &std::path::Path) -> Vec<u32> {
    let Ok(text) = std::fs::read_to_string(group.join("cgroup.procs")) else { return Vec::new() };
    text.split_whitespace().filter_map(|n| n.parse().ok()).collect()
}

/// The command's tree right now, off Windows: this process's session
/// when it leads its own (a reparented descendant is still in it),
/// otherwise its descendants past the baseline.
#[cfg(not(windows))]
fn scan_extras(me: u32, baseline: &[u32], own_session: bool) -> Vec<u32> {
    if own_session {
        return crate::job::own_job_process_ids().unwrap_or_default().into_iter().filter(|id| *id != me).collect();
    }
    descendants().into_iter().filter(|id| *id != me && !baseline.contains(id)).collect()
}

/// Process `pid`'s children right now, from every thread's children
/// file: a child is listed under the thread that spawned it, and the
/// command's children are spawned by the execution and background
/// threads, not the main one — reading only the main thread's file
/// recorded nothing at 5b7f86e (`c2-seen-0` with the extra child
/// standing in the tree). Still one small read per thread of a known
/// process, the tracker's walk.
#[cfg(not(windows))]
fn child_pids(pid: u32) -> Vec<u32> {
    let mut children = Vec::new();
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        for task in tasks.flatten() {
            if let Ok(text) = std::fs::read_to_string(task.path().join("children")) {
                children.extend(text.split_whitespace().filter_map(|n| n.parse::<u32>().ok()));
            }
        }
    }
    children
}

/// This process's descendants, by parent chain in `/proc` (off Windows;
/// the forced test path's containment scan).
#[cfg(not(windows))]
fn descendants() -> Vec<u32> {
    let me = std::process::id();
    let mut parents: Vec<(u32, u32)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
            // The name in parentheses may hold spaces; the fields after it
            // are state, then parent.
            let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) else { continue };
            let mut fields = rest.split_whitespace();
            let _state = fields.next();
            if let Some(parent) = fields.next().and_then(|p| p.parse::<u32>().ok()) {
                parents.push((pid, parent));
            }
        }
    }
    let mut found = vec![me];
    loop {
        let before = found.len();
        for (pid, parent) in &parents {
            if found.contains(parent) && !found.contains(pid) {
                found.push(*pid);
            }
        }
        if found.len() == before {
            break;
        }
    }
    found.retain(|pid| *pid != me);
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

/// Starts the command in this process when the dispatch wants it and
/// containment can be made; otherwise hands the stdin back for the
/// worker. The caller must be single-threaded, as the CLI's one-shot
/// `run` is: the worker's stdin variable is removed from the environment
/// here, before any thread starts, so the shell never sees it — the same
/// removal the worker does in its own process.
///
/// Nothing has run when this returns `Worker`: no command, no side
/// effect to repeat. Once it returns `Single`, there is no fallback.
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
    ACTIVE.store(true, Ordering::Release);
    let (events_tx, events) = sync_channel(EVENT_QUEUE);
    let (config_tx, config_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let exec = Exec {
        containment: Arc::clone(&containment),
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

/// The `kill` builtin asks here before ending a process: when the
/// command kills its own shell in this process, the kill is recorded
/// and the builtin unwinds instead of terminating the process, so the
/// run ends with the worker-died status (137) and the `died` line, its
/// output flushed and its tree ended, as the worker's parent reported.
/// Returns whether the kill was taken over. Only lajush's own builtin
/// can be intercepted this way; another program ending this process is
/// the recorded divergence in the module docs.
#[cfg(windows)]
pub fn note_self_kill(pid: u32) -> bool {
    if ACTIVE.load(Ordering::Acquire) && pid == std::process::id() {
        SELF_KILLED.store(true, Ordering::Release);
        true
    } else {
        false
    }
}

/// What the execution thread owns.
struct Exec {
    containment: Arc<Containment>,
    command: String,
    cwd: Option<String>,
    stdin: Option<File>,
    frame_limit: u32,
    events: std::sync::mpsc::SyncSender<Event>,
    config: Receiver<Config>,
    go: Receiver<()>,
}

/// The execution thread: builds the runtime and shell while the caller
/// loads the config, then runs the one command through the shared core.
/// It never returns an outcome the waiting thread has not been told
/// about: every path sends `Ready`, `Done`, `Died` or `Ended`, or the
/// channel disconnects when the caller has already given up.
fn exec_main(exec: Exec) {
    crate::startup_trace::mark("c2-exec-started");
    let Exec { containment, command, cwd, stdin, frame_limit, events, config, go } = exec;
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
            crate::spawner::shutdown_runtime(runtime);
            return;
        }
    };
    crate::startup_trace::mark("c2-shell");
    // The config the caller loaded: without it the command does not run
    // (a broken config ends the run before this point, and dropping the
    // sender is what says so here).
    let Ok(config) = config.recv() else {
        crate::spawner::shutdown_runtime(runtime);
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
        crate::spawner::shutdown_runtime(runtime);
        return;
    }
    // The waiting thread checks the command's size and the ready
    // deadline before saying go, as the session did before sending the
    // request: the command must not run before those checks pass.
    if go.recv().is_err() {
        crate::spawner::shutdown_runtime(runtime);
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
        runtime.block_on(crate::exec_core::run_one(prepared, &config, &readers, &spawner, call))
    }));
    match outcome {
        Ok(outcome) if !SELF_KILLED.load(Ordering::Acquire) => {
            if let Some(note) = &outcome.note {
                let _ = events.send(Event::Chunk(Stream::Stderr, note.clone().into_bytes()));
            }
            containment.freeze();
            crate::startup_trace::mark("c2-done-sent");
            let _ = events.send(Event::Done(CoreOutcome { note: None, ..outcome }));
        }
        // The shell killed itself, or panicked mid-command: the
        // worker-died status, with no note the worker's parent would
        // not have printed. Output written before the death is kept:
        // the readers get a bounded moment to deliver it ahead of the
        // Died event, so `echo before; kill -9 $$` cannot lose the
        // chunk to a reader that had not been scheduled yet (observed
        // on Windows CI at b2e9fd8, single stdout empty). A pipe a
        // background descendant still holds bounds the wait, as the
        // drain bounded the worker's.
        _ => {
            let until = Instant::now() + Duration::from_millis(500);
            while readers.busy() > 0 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            containment.freeze();
            crate::startup_trace::mark("c2-died-sent");
            let _ = events.send(Event::Died);
        }
    }
    // Leak the runtime instead of shutting it down: this process ends
    // in `finish`, and shutting the runtime down here first woke the
    // background task waiting on its `sleep` child — the child wait
    // ended with the runtime, the shell ran its next command, and
    // `echo late` wrote its file before teardown froze any thread
    // (the Linux `background_work_ends_with_the_run` failure through
    // f380a42: extra `lajush sleep 2` killed and confirmed gone, only
    // the watchdog thread left to park, late file written anyway).
    // Leaked, the background task stays parked on its child until
    // teardown freezes its thread and ends the tree with the process,
    // as the worker's death ended it.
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

    /// Runs the command, handing each piece of its output to `sink` as it
    /// comes, and returns how it ended and when the call started: the
    /// session's `run_raw` contract, deadline, cancel and statuses
    /// included, so the CLI's cap and exit-status code is shared.
    pub fn run_raw(
        &mut self,
        timeout: Option<CallTimeout>,
        cancel: Option<&AtomicBool>,
        sink: &mut dyn FnMut(Stream, &[u8]),
    ) -> (Status, Instant) {
        self.containment.set_waiting_thread();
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
            if SELF_KILLED.load(Ordering::Acquire) {
                // The flag is set in the kill builtin, before the shell
                // unwinds and before output written ahead of the kill
                // has necessarily been delivered: drain events until
                // the Died the execution thread sends after the
                // readers, bounded, so that output is kept.
                let until = Instant::now() + Duration::from_millis(500);
                loop {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    match self.events.recv_timeout(left) {
                        Ok(Event::Chunk(stream, bytes)) => sink(stream, &bytes),
                        Ok(Event::Ready) => {}
                        Ok(Event::Done(_)) | Ok(Event::Died) | Ok(Event::Ended) | Err(_) => break,
                    }
                }
                break Status::WorkerDied;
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
