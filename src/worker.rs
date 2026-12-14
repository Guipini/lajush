//! `lajush worker`: runs commands for the MCP server and for `lajush run`.
//!
//! The server starts the worker inside a kill-on-close job (on Unix, a session
//! of its own, which the worker ends when the server goes) and talks to it
//! over its standard input (requests) and output (replies), as
//! [`crate::frame`] frames carrying [`crate::proto`] messages. The worker
//! moves both streams to private handles first ([`crate::job::take_std_streams`]),
//! so no command can read the requests or write into the replies. Its
//! standard error is whatever the server gave it (the null device).
//!
//! Each request runs in a fresh copy of one prepared shell: `cd`, variables,
//! functions and aliases do not carry over to the next request. Standard
//! input is the null device, or the input the server passed on ([`STDIN_VAR`],
//! as `lajush run` does). Output goes through two pipes whose bytes are
//! sent as they come, tagged with the request id; `Done` follows once both
//! pipes have closed, or once the drain wait has passed while something
//! that could hold them (a task or a new process in the job) still runs.
//!
//! Speed: the next request's shell copy, pipes and input file are made while
//! the worker waits ([`Prepared`]), and the pipes are read by long-lived
//! threads ([`Readers`]); starting two threads per request cost more than
//! the rest of a short request.

use std::fs::File;
use std::io::{PipeReader, PipeWriter, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use brush_core::openfiles::{OpenFile, OpenFiles};

use crate::config::Config;
use crate::engine::Shell;
use crate::frame::{read_frame, write_frame};
use crate::proto::{Reply, Request, chunk_capacity};

/// The reply stream. Each frame is written whole under the lock, so the
/// stream has one writer at a time; a command that writes faster than the
/// server reads waits on the pipe instead of filling memory.
#[derive(Clone)]
struct Replies {
    frames: Arc<Mutex<File>>,
    limit: u32,
}

impl Replies {
    fn send(&self, reply: Reply) {
        let sent = match self.frames.lock() {
            Ok(mut frames) => write_frame(&mut *frames, &reply.encode(), self.limit).is_ok(),
            Err(_) => false,
        };
        if !sent {
            // The server is gone; nobody is left to report to.
            std::process::exit(1);
        }
    }
}

/// Serves requests until the request stream ends; returns the exit status.
pub fn main() -> u8 {
    crate::startup_trace::mark("worker-main");
    // Taken first, while this is the only thread: the variable is not for
    // the commands to see.
    let stdin = passed_stdin();
    // SAFETY: no other thread runs yet, so none reads the environment.
    unsafe { std::env::remove_var(STDIN_VAR) };
    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("lajush worker: {e}");
            return 2;
        }
    };
    crate::startup_trace::mark("worker-config");
    // Unix has no kill-on-close job: the worker ends its own tree once the
    // server that owned it is gone.
    #[cfg(unix)]
    crate::job::watch_parent(PARENT_POLL);
    let (mut requests, frames) = match crate::job::take_std_streams() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("lajush worker: {e}");
            return 2;
        }
    };
    crate::startup_trace::mark("worker-streams");
    // Two async worker threads, for every worker (MCP, `run_batch` and
    // `run` alike), not the default one per processor: a thread spawn
    // costs tens of microseconds at startup, and a short run never uses
    // a pool sized by processors. Shell tasks do not run on these
    // threads: the spawner (crate::spawner, D-2 #24) puts every task
    // brush starts on the blocking pool, where a busy loop is preempted
    // by the operating system instead of holding an async thread and
    // starving timers and later jobs. The two async threads drive the
    // timer and I/O and run the request itself. The blocking pool is
    // capped, and shell-task admission sits below the cap
    // (config::MAX_SHELL_TASKS) so other blocking work keeps headroom.
    // (A current-thread runtime was tried for F20 and reverted: the same
    // never-yielding job inside a substitution would freeze the only
    // thread and the worker could never answer again — see
    // `a_substitution_does_not_wait_for_a_job_that_redirected_its_output`.)
    // Guarded by `busy_jobs_do_not_starve_the_timeout_timer_or_a_candidate`.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .max_blocking_threads(crate::config::MAX_BLOCKING_THREADS)
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("lajush worker: cannot start runtime: {e}");
            return 2;
        }
    };
    crate::startup_trace::mark("worker-runtime");
    let spawner = crate::spawner::ShellTaskSpawner::new(config.max_shell_tasks);
    let template = match runtime.block_on(crate::engine::new_shell_with_spawner(spawner.clone())) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("lajush worker: cannot create shell: {e}");
            crate::spawner::shutdown_runtime(runtime);
            return 2;
        }
    };
    crate::startup_trace::mark("worker-shell");
    let limit = config.frame_limit;
    let replies = Replies { frames: Arc::new(Mutex::new(frames)), limit };
    let readers = Readers::new(replies.clone(), chunk_capacity(limit).min(64 * 1024));
    let mut next = Prepared::new(&template, stdin.as_ref()).ok();
    crate::startup_trace::mark("worker-prepared");
    // The processes of this worker's job before any command ran. The worker
    // is a fresh session leader and has started nothing yet, so the only
    // process in its job is itself: no /proc scan is needed to know that.
    // (A scan here cost a full walk of /proc on every worker start.)
    let baseline: Vec<u32> = vec![std::process::id()];
    replies.send(Reply::Ready);
    crate::startup_trace::mark("worker-ready");
    let mut first = true;
    loop {
        let request = match read_frame(&mut requests, limit) {
            Ok(Some(frame)) => Request::decode(&frame),
            // The server closed the stream (it retired this worker or is
            // done): leave once background work has ended.
            Ok(None) => {
                wait_until_idle(&runtime, &readers, &spawner);
                crate::spawner::shutdown_runtime(runtime);
                return 0;
            }
            // Out of step with the server: nothing more can be trusted.
            Err(_) => {
                crate::spawner::shutdown_runtime(runtime);
                return 1;
            }
        };
        let Ok(Request::Run { id, cwd, command }) = request else {
            crate::spawner::shutdown_runtime(runtime);
            return 1;
        };
        crate::startup_trace::mark("worker-request-received");
        let prepared = next.take().map_or_else(|| Prepared::new(&template, stdin.as_ref()), Ok);
        let call = Call { id, cwd: cwd.as_deref(), command: &command, baseline: Some(baseline.as_slice()) };
        runtime.block_on(run_one(prepared, &config, &replies, &readers, &spawner, call));
        if first {
            crate::startup_trace::mark("worker-first-done");
            first = false;
        }
        next = Prepared::new(&template, stdin.as_ref()).ok();
    }
}

/// How often a worker on Unix checks that its server still runs.
#[cfg(unix)]
const PARENT_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// How often a worker whose requests have ended checks for remaining work.
const IDLE_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// How long a pipe reader that has finished reading gets to deliver its
/// close signal after the drain wait has passed, before the worker decides
/// whether anything is still running. The grace applies whenever the pipes
/// are still unclosed after the drain wait, at any drain value, not only
/// when the drain is zero. A reader that only needs scheduling is not
/// background work; real background work holds the pipe far longer than
/// this, so the bound keeps the drain's design intent. The 50 ms bound is
/// sized against Windows scheduling (timer granularity ~15.6 ms, thread
/// quantum ~20 ms), so it covers a missed quantum. This mitigates the
/// transient-sample race: the exact firing gate in the original failure
/// was never proven from the log, so this is mitigation, not a proven
/// root-cause fix.
const READER_GRACE: std::time::Duration = std::time::Duration::from_millis(50);

/// Waits until no in-process task is running and no output pipe is still
/// held open: a process started outside the shell's jobs may hold one, and
/// would lose its output (or fail) if the worker left first.
fn wait_until_idle(runtime: &tokio::runtime::Runtime, readers: &Readers, spawner: &crate::spawner::ShellTaskSpawner) {
    while background_work(runtime.metrics().num_alive_tasks(), spawner) > 0 || readers.busy() > 0 {
        std::thread::sleep(IDLE_POLL);
    }
}

/// A shell copy and its standard streams, made before the request arrives.
struct Prepared {
    shell: Shell,
    out: (PipeReader, PipeWriter),
    err: (PipeReader, PipeWriter),
    /// The null device, or the input the server passed on ([`STDIN_VAR`]).
    input: OpenFile,
}

impl Prepared {
    fn new(template: &Shell, stdin: Option<&File>) -> Result<Self, String> {
        let pipe = || std::io::pipe().map_err(|e| format!("lajush: cannot create output pipes: {e}\n"));
        let input = match stdin {
            Some(file) => OpenFile::from(file.try_clone().map_err(|e| format!("lajush: cannot use the input passed on: {e}\n"))?),
            None => brush_core::openfiles::null().map_err(|e| format!("lajush: cannot open the null device: {e}\n"))?,
        };
        Ok(Self { out: pipe()?, err: pipe()?, input, shell: template.clone() })
    }
}

/// The variable that names input a server passes on to its worker's
/// commands, instead of the null device: an inherited file descriptor (Unix)
/// or handle (Windows), by number. `lajush run` passes its own stdin so.
pub const STDIN_VAR: &str = "LAJUSH_WORKER_STDIN";

/// The input [`STDIN_VAR`] names, kept from programs the commands start
/// later (they get it as their stdin when they read it).
fn passed_stdin() -> Option<File> {
    let raw: i64 = std::env::var(STDIN_VAR).ok()?.parse().ok()?;
    // SAFETY: the server made the descriptor or handle inheritable for this
    // worker alone and names it nowhere else; it is owned from here on.
    #[cfg(unix)]
    let file = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(i32::try_from(raw).ok()?) };
    // SAFETY: as above.
    #[cfg(windows)]
    let file = unsafe { <File as std::os::windows::io::FromRawHandle>::from_raw_handle(raw as usize as std::os::windows::io::RawHandle) };
    let _ = crate::job::make_uninheritable(&file);
    Some(file)
}

/// Whether anything besides this worker's own idle state is running: an
/// in-process task, or a process in its job that was not there before any
/// command ran. Unknown counts as yes.
/// In-process work still running anywhere in the worker: async tasks
/// plus admitted shell tasks on the blocking pool, which the runtime's
/// async count does not see. The shell's job table is not enough: a job
/// started inside a subshell is in the subshell's table, which is gone
/// by the time this is read. A snapshot of two counters, read as late as
/// possible; work just finishing may still be counted.
fn background_work(async_tasks: usize, spawner: &crate::spawner::ShellTaskSpawner) -> usize {
    async_tasks.saturating_add(spawner.active_count())
}

fn others_running(baseline: Option<&[u32]>, spawner: &crate::spawner::ShellTaskSpawner) -> bool {
    if background_work(tokio::runtime::Handle::current().metrics().num_alive_tasks(), spawner) > 0 {
        return true;
    }
    let (Some(baseline), Ok(ids)) = (baseline, crate::job::own_job_process_ids()) else { return true };
    ids.iter().any(|id| baseline.binary_search(id).is_err())
}

/// One request to run.
struct Call<'a> {
    id: u64,
    cwd: Option<&'a str>,
    command: &'a str,
    /// This worker's job before any command ran; `None` when unknown.
    baseline: Option<&'a [u32]>,
}

/// Runs one request and sends its output and `Done`.
async fn run_one(
    prepared: Result<Prepared, String>,
    config: &Config,
    replies: &Replies,
    readers: &Readers,
    spawner: &crate::spawner::ShellTaskSpawner,
    call: Call<'_>,
) {
    let Call { id, cwd, command, baseline } = call;
    let fail = |message: String| {
        replies.send(Reply::Stderr { id, bytes: message.into_bytes() });
        replies.send(Reply::Done { id, exit: 1, pipes_closed: true, background: 0 });
    };
    let Prepared { mut shell, out: (out_r, out_w), err: (err_r, err_w), input } = match prepared {
        Ok(p) => p,
        Err(message) => return fail(message),
    };
    if let Some(dir) = cwd
        && let Err(e) = shell.set_working_dir(dir)
    {
        return fail(format!("lajush: cannot use {dir} as the working directory: {e}\n"));
    }
    shell.replace_open_files(
        [(OpenFiles::STDIN_FD, input), (OpenFiles::STDOUT_FD, OpenFile::from(out_w)), (OpenFiles::STDERR_FD, OpenFile::from(err_w))]
            .into_iter(),
    );
    let (closed_tx, closed) = channel();
    readers.read(Job { pipe: out_r, id, stdout: true, closed: closed_tx.clone() });
    readers.read(Job { pipe: err_r, id, stdout: false, closed: closed_tx });

    let params = shell.default_exec_params();
    let command = crate::winpath::normalize(command);
    let (exit, note) = match shell.run_string(command.as_ref(), &brush_core::SourceInfo::default(), &params).await {
        Ok(result) => (u8::from(result.exit_code), None),
        Err(e) => (2, Some(format!("lajush: {e}\n"))),
    };
    // Drop this request's ends of the pipes so the readers can see them close.
    drop(params);
    drop(shell);

    let deadline = Instant::now() + config.drain;
    let mut pipes_closed = 0;
    while pipes_closed < 2 && closed.recv_timeout(deadline.saturating_duration_since(Instant::now())).is_ok() {
        pipes_closed += 1;
    }
    // The drain wait collects only close signals already delivered. A
    // reader that has finished reading but has not yet been scheduled to
    // send its signal looks, at this instant, like a pipe still held open —
    // and a single instantaneous `others_running` sample taken in that same
    // instant can then skip the late-reader wait for good, so a finished
    // command is reported as background work. Give the readers a short
    // bounded grace to deliver their signals, then re-sample: a reader that
    // only needs scheduling is not background work, and real background
    // work holds the pipe far longer than this grace.
    if pipes_closed < 2 {
        let grace = Instant::now() + READER_GRACE;
        while pipes_closed < 2 && closed.recv_timeout(grace.saturating_duration_since(Instant::now())).is_ok() {
            pipes_closed += 1;
        }
    }
    // A pipe still open after the drain time with nothing else running that
    // could hold it only has a late reader: wait for that reader. A handle
    // held outside this worker's job is not seen here; the server's call
    // deadline ends that wait.
    if pipes_closed < 2 && !others_running(baseline, spawner) {
        while pipes_closed < 2 && closed.recv().is_ok() {
            pipes_closed += 1;
        }
    }
    if let Some(note) = note {
        replies.send(Reply::Stderr { id, bytes: note.into_bytes() });
    }
    let background =
        u32::try_from(background_work(tokio::runtime::Handle::current().metrics().num_alive_tasks(), spawner)).unwrap_or(u32::MAX);
    replies.send(Reply::Done { id, exit, pipes_closed: pipes_closed == 2, background });
    crate::startup_trace::mark("worker-done-sent");
}

/// One pipe to read to its end for request `id`.
struct Job {
    pipe: PipeReader,
    id: u64,
    stdout: bool,
    closed: Sender<()>,
}

/// Long-lived threads that read output pipes.
///
/// Every queued job has a thread reserved for it: an idle one, or a new one
/// when none is idle. A pipe that a background process keeps open holds its
/// thread, never the next request's output.
struct Readers {
    jobs: Sender<Job>,
    queue: Arc<Mutex<Receiver<Job>>>,
    idle: Arc<AtomicUsize>,
    /// Jobs handed out and not yet read to their end.
    busy: Arc<AtomicUsize>,
    /// Reader threads started so far; the second one is the startup
    /// trace's `worker-readers-ready` boundary (#26 P0).
    spawned: AtomicUsize,
    replies: Replies,
    chunk: usize,
}

impl Readers {
    fn new(replies: Replies, chunk: usize) -> Self {
        let (jobs, queue) = channel();
        let (idle, busy) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let readers = Self { jobs, queue: Arc::new(Mutex::new(queue)), idle, busy, spawned: AtomicUsize::new(0), replies, chunk };
        // The first request always needs both pipes read. Starting the
        // two reader threads here, before the worker says it is ready,
        // overlaps their spawn with the parent's own preparation instead
        // of paying it inside the first command (#26 P1-C); later pipes
        // still start a thread only when none is idle. A worker that
        // never gets a request pays two idle threads, as it would after
        // its first request anyway.
        readers.spawn_thread(true);
        readers.spawn_thread(true);
        readers
    }

    /// Starts one reader thread. `count_idle` is for a thread started
    /// ahead of any job: it joins the idle count a `read` reserves from.
    /// A thread started by `read` itself is already reserved by that job.
    fn spawn_thread(&self, count_idle: bool) {
        if count_idle {
            self.idle.fetch_add(1, Ordering::AcqRel);
        }
        let (queue, idle, busy) = (self.queue.clone(), self.idle.clone(), self.busy.clone());
        let (replies, chunk) = (self.replies.clone(), self.chunk);
        std::thread::spawn(move || {
            let mut buf = vec![0; chunk];
            loop {
                let job = match queue.lock() {
                    Ok(q) => q.recv(),
                    Err(_) => return,
                };
                let Ok(job) = job else { return };
                read_to_end(job, &replies, &mut buf);
                busy.fetch_sub(1, Ordering::AcqRel);
                idle.fetch_add(1, Ordering::AcqRel);
            }
        });
        if self.spawned.fetch_add(1, Ordering::AcqRel) == 1 {
            crate::startup_trace::mark("worker-readers-ready");
        }
    }

    /// Pipes still being read: some process still holds them open.
    fn busy(&self) -> usize {
        self.busy.load(Ordering::Acquire)
    }

    fn read(&self, job: Job) {
        self.busy.fetch_add(1, Ordering::AcqRel);
        let reserved = self.idle.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1)).is_ok();
        if !reserved {
            self.spawn_thread(false);
        }
        // The receiving side lives as long as any reader thread does.
        let _ = self.jobs.send(job);
    }
}

/// Sends what arrives on the job's pipe as chunks, then reports the pipe
/// closed. A chunk is written before the close is reported, so every chunk
/// is ahead of the `Done` the request sends after seeing the close.
fn read_to_end(mut job: Job, replies: &Replies, buf: &mut [u8]) {
    loop {
        let n = match job.pipe.read(buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let bytes = buf[..n].to_vec();
        let id = job.id;
        let reply = if job.stdout { Reply::Stdout { id, bytes } } else { Reply::Stderr { id, bytes } };
        replies.send(reply);
    }
    drop(job.pipe);
    let _ = job.closed.send(());
}
