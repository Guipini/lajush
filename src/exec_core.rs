//! The shared execution core: one command in a fresh shell, its output
//! streamed through pipes to a sink, and how it ended.
//!
//! Three adapters run commands through here. The MCP core's shell
//! ([`crate::core_shell`]) runs in the core process: its sink sends
//! chunks to the session over a channel, request after request in
//! clones of one prepared shell. The worker ([`crate::worker`]) serves
//! `run_batch` and the fallback `run`: its sink sends [`crate::proto`]
//! frames to the CLI, likewise request after request. The single-process adapter
//! ([`crate::single_process`], #26 C2) runs one `lajush run` command in
//! the CLI process itself on Windows: its sink hands chunks to the CLI's
//! output cap. Everything observable about the command — streams, stdin,
//! cwd, exit status, the drain wait for background work holding the
//! pipes, the error note — is decided here, once, so the adapters cannot
//! drift apart. What differs is only the transport and who owns the
//! process the shell lives in.

use std::fs::File;
use std::io::{PipeReader, PipeWriter, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use brush_core::openfiles::{OpenFile, OpenFiles};

use crate::config::Config;
use crate::engine::Shell;
use crate::session::Stream;

/// Where a command's output bytes go, as they come: the request id (the
/// call's tag; the single-process adapter passes 0 and ignores
/// it), the stream, and the bytes. Called from reader threads, so it must
/// be safe to call from several threads at once, and it must not block
/// for long: a blocked sink fills the output pipe and stalls the command,
/// which is the backpressure both adapters want.
pub type Sink = Arc<dyn Fn(u64, Stream, &[u8]) + Send + Sync>;

/// How one command ended, as the adapters report it onward.
pub struct CoreOutcome {
    /// The command's exit status (1 when it could not be set up, 2 when
    /// the shell itself failed; see [`run_one`]).
    pub exit: u8,
    /// Both output pipes closed within the drain wait.
    pub pipes_closed: bool,
    /// In-process tasks still running when the command ended.
    pub background: u32,
    /// A `lajush: …` line for standard error, sent after the command's
    /// own output: why it could not run, or the shell's failure.
    pub note: Option<String>,
}

/// How the core tells whether something besides this process's own idle
/// state is still running that could hold a command's output pipes.
pub enum Others<'a> {
    /// The processes in this process's job before any command ran;
    /// `None` when unknown. Background work is told from them by
    /// exclusion: the worker (its job holds only itself) and the
    /// single-process run (its job holds only itself).
    OwnJob(Option<&'a [u32]>),
    /// A check of the programs this shell started outside itself: the
    /// MCP core's in-process shell, whose process's job holds other
    /// cores and calls beside this one, so exclusion there would blame
    /// this command for their work.
    Check(&'a (dyn Fn() -> bool + Sync)),
}

/// One command to run.
pub struct Call<'a> {
    pub id: u64,
    pub cwd: Option<&'a str>,
    pub command: &'a str,
    pub others: Others<'a>,
}

/// How long a pipe reader that has finished reading gets to deliver its
/// close signal after the drain wait has passed, before the core decides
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

/// A shell and its standard streams, made before the command runs.
pub struct Prepared {
    shell: Shell,
    out: (PipeReader, PipeWriter),
    err: (PipeReader, PipeWriter),
    /// The null device, or the input passed on to the command.
    input: OpenFile,
}

impl Prepared {
    /// A fresh copy of `template`, with `stdin` as its input when given.
    /// The worker makes the next request's copy while it waits.
    pub fn from_template(template: &Shell, stdin: Option<&File>) -> Result<Self, String> {
        let input = match stdin {
            Some(file) => OpenFile::from(file.try_clone().map_err(|e| format!("lajush: cannot use the input passed on: {e}\n"))?),
            None => brush_core::openfiles::null().map_err(|e| format!("lajush: cannot open the null device: {e}\n"))?,
        };
        Self::with_input(template.clone(), input)
    }

    /// `shell` itself (the single-process adapter builds one shell for its
    /// one command, so there is no template to copy), with `stdin` as its
    /// input when given.
    pub fn with_shell(shell: Shell, stdin: Option<File>) -> Result<Self, String> {
        let input = match stdin {
            Some(file) => OpenFile::from(file),
            None => brush_core::openfiles::null().map_err(|e| format!("lajush: cannot open the null device: {e}\n"))?,
        };
        Self::with_input(shell, input)
    }

    fn with_input(shell: Shell, input: OpenFile) -> Result<Self, String> {
        let pipe = || std::io::pipe().map_err(|e| format!("lajush: cannot create output pipes: {e}\n"));
        Ok(Self { out: pipe()?, err: pipe()?, input, shell })
    }
}

/// In-process work still running anywhere in this process: async tasks
/// plus admitted shell tasks on the blocking pool, which the runtime's
/// async count does not see. The shell's job table is not enough: a job
/// started inside a subshell is in the subshell's table, which is gone
/// by the time this is read. A snapshot of two counters, read as late as
/// possible; work just finishing may still be counted.
pub fn background_work(async_tasks: usize, spawner: &crate::spawner::ShellTaskSpawner) -> usize {
    async_tasks.saturating_add(spawner.active_count())
}

/// Whether anything besides this process's own idle state is running: an
/// in-process task, or a process in its job that was not there before any
/// command ran. Unknown counts as yes.
fn others_running(others: &Others<'_>, spawner: &crate::spawner::ShellTaskSpawner) -> bool {
    if background_work(tokio::runtime::Handle::current().metrics().num_alive_tasks(), spawner) > 0 {
        return true;
    }
    match others {
        Others::Check(check) => check(),
        Others::OwnJob(baseline) => {
            let (Some(baseline), Ok(ids)) = (baseline, crate::job::own_job_process_ids()) else { return true };
            ids.iter().any(|id| baseline.binary_search(id).is_err())
        }
    }
}

/// Runs one command and returns how it ended. The output goes to the
/// readers' sink as it comes; the note in the outcome goes after it.
///
/// A command that cannot be set up (its pipes or input, or its working
/// directory) ends with status 1 and the reason as the note, as it always
/// has in the worker. A shell failure ends with status 2 and the failure
/// as the note, after the drain wait, so the command's own output is
/// never overtaken by it.
pub async fn run_one(
    prepared: Result<Prepared, String>,
    config: &Config,
    readers: &Readers,
    spawner: &crate::spawner::ShellTaskSpawner,
    call: Call<'_>,
) -> CoreOutcome {
    let Call { id, cwd, command, others } = call;
    let fail = |message: String| CoreOutcome { exit: 1, pipes_closed: true, background: 0, note: Some(message) };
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
    // Drop this command's ends of the pipes so the readers can see them close.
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
    // held outside this process's job is not seen here; the caller's call
    // deadline ends that wait.
    if pipes_closed < 2 && !others_running(&others, spawner) {
        while pipes_closed < 2 && closed.recv().is_ok() {
            pipes_closed += 1;
        }
    }
    let background =
        u32::try_from(background_work(tokio::runtime::Handle::current().metrics().num_alive_tasks(), spawner)).unwrap_or(u32::MAX);
    CoreOutcome { exit, pipes_closed: pipes_closed == 2, background, note }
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
/// thread, never the next command's output.
pub struct Readers {
    jobs: Sender<Option<Job>>,
    queue: Arc<Mutex<Receiver<Option<Job>>>>,
    idle: Arc<AtomicUsize>,
    /// Jobs handed out and not yet read to their end.
    busy: Arc<AtomicUsize>,
    /// Reader threads started so far; the second one is the startup
    /// trace's readers-ready boundary (#26 P0).
    spawned: AtomicUsize,
    sink: Sink,
    chunk: usize,
    /// The trace stage the second reader thread marks.
    ready_mark: &'static str,
}

impl Readers {
    /// Readers sending to `sink` in chunks of at most `chunk` bytes. The
    /// first command always needs both pipes read, so two reader threads
    /// start here, ahead of it: in the worker that overlaps their spawn
    /// with the server's own preparation instead of paying it inside the
    /// first command (#26 P1-C), and in the single-process adapter it
    /// overlaps the shell build. Later pipes still start a thread only
    /// when none is idle.
    pub fn new(sink: Sink, chunk: usize, ready_mark: &'static str) -> Self {
        let (jobs, queue) = channel();
        let (idle, busy) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let readers = Self { jobs, queue: Arc::new(Mutex::new(queue)), idle, busy, spawned: AtomicUsize::new(0), sink, chunk, ready_mark };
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
        let (sink, chunk) = (self.sink.clone(), self.chunk);
        std::thread::Builder::new()
            .name("lajush-reader".into())
            .spawn(move || {
                let mut buf = vec![0; chunk];
                loop {
                    let job = match queue.lock() {
                        Ok(q) => q.recv(),
                        Err(_) => return,
                    };
                    let Ok(Some(job)) = job else { return };
                    let closed = read_to_end(job, &sink, &mut buf);
                    // Account before reporting the pipe closed: the
                    // next command starts on that report, and if this
                    // thread is not counted idle yet its `read` spawns
                    // another reader instead of reserving this one —
                    // a slow thread leak per command, invisible while
                    // readers lived in a worker process, counted by
                    // the soak now the shell is in the core.
                    busy.fetch_sub(1, Ordering::AcqRel);
                    idle.fetch_add(1, Ordering::AcqRel);
                    let _ = closed.send(());
                }
            })
            .expect("reader thread");
        if self.spawned.fetch_add(1, Ordering::AcqRel) == 1 {
            crate::startup_trace::mark(self.ready_mark);
        }
    }

    /// Pipes still being read: some process still holds them open.
    pub fn busy(&self) -> usize {
        self.busy.load(Ordering::Acquire)
    }

    fn read(&self, job: Job) {
        self.busy.fetch_add(1, Ordering::AcqRel);
        let reserved = self.idle.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1)).is_ok();
        if !reserved {
            self.spawn_thread(false);
        }
        let _ = self.jobs.send(Some(job));
    }
}

impl Drop for Readers {
    fn drop(&mut self) {
        // Reader threads hold the receiving side, so dropping the
        // sender alone never wakes them: in a worker process they died
        // with the process, but an in-process engine's readers must end
        // with the engine or every retired engine leaks its threads
        // (the soak's thread growth). One poison job per thread
        // started; a thread busy on a pipe a background process holds
        // takes its poison once that pipe closes.
        for _ in 0..self.spawned.load(Ordering::Acquire) {
            let _ = self.jobs.send(None);
        }
    }
}

/// Sends what arrives on the job's pipe as chunks, then reports the pipe
/// closed. A chunk is sent before the close is reported, so every chunk is
/// ahead of the outcome the command returns after seeing the close.
fn read_to_end(mut job: Job, sink: &Sink, buf: &mut [u8]) -> Sender<()> {
    loop {
        let n = match job.pipe.read(buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        sink(job.id, if job.stdout { Stream::Stdout } else { Stream::Stderr }, &buf[..n]);
    }
    drop(job.pipe);
    job.closed
}
