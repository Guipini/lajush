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
//! Each request runs through the shared execution core
//! ([`crate::exec_core`]) in a fresh copy of one prepared shell: `cd`,
//! variables, functions and aliases do not carry over to the next request.
//! Standard input is the null device, or the input the server passed on
//! ([`STDIN_VAR`], as `lajush run` does when it falls back to a worker).
//! Output goes through two pipes whose bytes are sent as they come, tagged
//! with the request id; `Done` follows once both pipes have closed, or once
//! the drain wait has passed while something that could hold them (a task or
//! a new process in the job) still runs.
//!
//! Speed: the next request's shell copy, pipes and input file are made while
//! the worker waits ([`Prepared`]), and the pipes are read by long-lived
//! threads ([`Readers`]); starting two threads per request cost more than
//! the rest of a short request. A worker the session expects to serve one
//! request ([`SINGLE_VAR`]) spends its template shell on that request
//! instead of cloning it, and makes no copy for a next request; the hint
//! is never trusted for correctness, so a further request rebuilds the
//! template and the worker then serves requests as usual.

use std::fs::File;
use std::sync::{Arc, Mutex};

use crate::config::Config;
use crate::exec_core::{Call, Others, Prepared, Readers};
use crate::frame::{read_frame, write_frame};
use crate::proto::{Reply, Request, chunk_capacity};
use crate::session::Stream;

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
    let mut single = single_request_hint();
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
    let sink_replies = replies.clone();
    let sink: crate::exec_core::Sink = Arc::new(move |id, stream, bytes| {
        let reply = match stream {
            Stream::Stdout => Reply::Stdout { id, bytes: bytes.to_vec() },
            Stream::Stderr => Reply::Stderr { id, bytes: bytes.to_vec() },
        };
        sink_replies.send(reply);
    });
    let readers = Readers::new(sink, chunk_capacity(limit).min(64 * 1024), "worker-readers-ready");
    let mut template = Some(template);
    let mut next = prepare_next(&mut template, stdin.as_ref(), single);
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
        if next.is_none() && template.is_none() {
            // The hint was wrong, or preparing spent the template and
            // failed: rebuild it and serve further requests as usual.
            single = false;
            template = match runtime.block_on(crate::engine::new_shell_with_spawner(spawner.clone())) {
                Ok(shell) => Some(shell),
                Err(e) => {
                    eprintln!("lajush worker: cannot create shell: {e}");
                    crate::spawner::shutdown_runtime(runtime);
                    return 2;
                }
            };
            crate::startup_trace::mark("worker-template-rebuilt");
        }
        let prepared = match next.take() {
            Some(prepared) => Ok(prepared),
            None => Prepared::from_template(template.as_ref().expect("template rebuilt above"), stdin.as_ref()),
        };
        let call = Call { id, cwd: cwd.as_deref(), command: &command, others: Others::OwnJob(Some(baseline.as_slice())) };
        let outcome = runtime.block_on(crate::exec_core::run_one(prepared, &config, &readers, &spawner, call));
        if let Some(note) = outcome.note {
            replies.send(Reply::Stderr { id, bytes: note.into_bytes() });
        }
        replies.send(Reply::Done { id, exit: outcome.exit, pipes_closed: outcome.pipes_closed, background: outcome.background });
        crate::startup_trace::mark("worker-done-sent");
        if first {
            crate::startup_trace::mark("worker-first-done");
            first = false;
        }
        next = prepare_next(&mut template, stdin.as_ref(), single);
    }
}

/// How often a worker on Unix checks that its server still runs.
#[cfg(unix)]
const PARENT_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// How often a worker whose requests have ended checks for remaining work.
const IDLE_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// Waits until no in-process task is running and no output pipe is still
/// held open: a process started outside the shell's jobs may hold one, and
/// would lose its output (or fail) if the worker left first.
fn wait_until_idle(runtime: &tokio::runtime::Runtime, readers: &Readers, spawner: &crate::spawner::ShellTaskSpawner) {
    while crate::exec_core::background_work(runtime.metrics().num_alive_tasks(), spawner) > 0 || readers.busy() > 0 {
        std::thread::sleep(IDLE_POLL);
    }
}

/// The variable that names input a server passes on to its worker's
/// commands, instead of the null device: an inherited file descriptor (Unix)
/// or handle (Windows), by number. `lajush run` passes its own stdin so
/// when it runs the command in a worker.
pub const STDIN_VAR: &str = "LAJUSH_WORKER_STDIN";

/// Set by the session to `1` for one expected request, else `0`; the
/// worker removes it before any command can see it, as with [`STDIN_VAR`].
pub const SINGLE_VAR: &str = "LAJUSH_WORKER_SINGLE";

/// Whether the session expects one request; removes [`SINGLE_VAR`].
fn single_request_hint() -> bool {
    let hint = std::env::var(SINGLE_VAR).is_ok_and(|value| value == "1");
    // SAFETY: called before any other thread starts, as for STDIN_VAR.
    unsafe { std::env::remove_var(SINGLE_VAR) };
    hint
}

/// The next prepared shell; `None` when it cannot be made or is spent.
/// @param template: shell template, taken when spent. @param stdin: passed input. @param single: one request expected.
fn prepare_next(template: &mut Option<crate::engine::Shell>, stdin: Option<&File>, single: bool) -> Option<Prepared> {
    if !single {
        return Prepared::from_template(template.as_ref()?, stdin).ok();
    }
    let shell = template.take()?;
    let input = match stdin {
        Some(file) => match file.try_clone() {
            Ok(clone) => Some(clone),
            Err(_) => return None,
        },
        None => None,
    };
    Prepared::with_shell(shell, input).ok()
}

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
