//! `lajush run` and `lajush run_batch` on the command line: the MCP tools' worker, output cap and summaries (see [`crate::mcp`]).
//! Windows runs in-process in its own job; elsewhere a forked worker runs it; `run_batch` pools warm workers, background work ends with the batch, output past the cap is cut with a file and summary.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use crate::builtin_io::{BROKEN_PIPE_STATUS, describe};
use crate::config::{CallTimeout, Config};
use crate::mcp::{BatchArgs, Slot, check_after, exited_zero, fit_reply, next_slot, render_batch, room_for};
use crate::output;
use crate::output::{OutputFiles, Redactor, Room, Summary};
use crate::session::{Outcome, Session, Status, Stream, WorkerProgram};

/// `lajush run --help`.
pub const RUN_HELP: &str = "usage: lajush run [option]... [--] <command>
       lajush run [option]... --file <path>
Runs a bash command line in a fresh shell and exits with its status.

  --cwd <dir>         run the command in <dir>
  --cap <bytes>       write stdout and stderr byte for byte, up to this much
                      each; of a longer stream only the first and last parts
                      (8000 bytes at most), with a line naming the file that
                      holds all of it and a [summary:] of what was cut
                      (default: LAJUSH_OUTPUT_CAP, 30000).
                      0 keeps everything, uncut and unredacted; otherwise
                      secret-shaped output is redacted unless
                      LAJUSH_REDACT_SECRETS=off
  --timeout-ms <ms>   stop the command and everything it started after <ms>
                      milliseconds (default: one day)
  --file <path>       read the command line from <path> ('-': standard input),
                      for one longer than the system lets an argument be
  --help              show this text

The command gets this program's standard input. On Windows it runs in this
process, contained so nothing it starts outlives lajush;
LAJUSH_FORCE_WORKER=1 runs it in a worker process instead, as it does on
other systems. Exit status: the command's;
124 when it timed out; 125 when it could not run; 137 when its shell was killed;
141 when the reader of standard output or standard error closed the pipe;
2 when writing standard output or standard error failed otherwise.";

/// `lajush run_batch --help`.
pub const BATCH_HELP: &str = "usage: lajush run_batch [option]... [--] <command>...
       lajush run_batch [option]... --file <path>
Runs several bash command lines side by side, each in its own fresh shell,
and prints each one's part in the order given ([n] command, output, status),
then a [batch: ...] summary. Commands run in a pool of warm workers reused
across the batch; work left in the background ends when the batch ends. A
part's status omits that command's own elapsed time; the summary carries the
batch's. At most LAJUSH_MAX_CALLS run at once (one per logical processor by
default); the rest wait their turn.

  --cwd <dir>         run the commands in <dir>
  --cap <bytes>       show an output stream of up to this much whole, and of a
                      longer one its first and last lines (default:
                      LAJUSH_OUTPUT_CAP, 30000). When all the parts together
                      pass 48000 bytes, or 1.6 times this if that is more, the
                      longest streams are cut first
  --timeout-ms <ms>   stop each command after <ms> milliseconds (default: one day)
  --file <path>       read the commands from <path>, one per line ('-': standard
                      input); blank lines are skipped
  --fail-fast         once a command fails (exits non-zero, times out or cannot
                      run), do not start the ones still waiting; ones already
                      running finish
  --after <list>      repeatable, one list per command in turn: the numbers (as
                      in its [n] line) of earlier commands it waits for,
                      separated by commas (empty: none). When one of them did
                      not exit 0, the command is not run. May name only
                      earlier commands; fewer lists than commands is fine.
  --help              show this text

The commands get no standard input. Exit status: 0 when every command exited 0,
else 1; 2 for a usage error or a failed write to standard output;
141 when standard output's reader closed the pipe.";

/// What `run` or `run_batch` was asked to do.
#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    cwd: Option<String>,
    cap: Option<usize>,
    timeout: Option<CallTimeout>,
    file: Option<String>,
    commands: Vec<String>,
    /// One `--after` list per command in turn, the 1-based numbers as
    /// given; checked against the command count in [`run_batch`].
    after: Vec<Vec<usize>>,
    fail_fast: bool,
    help: bool,
}

/// Reads the options before the command; the rest are commands.
fn parse(args: &[&str]) -> Result<Args, String> {
    let mut out = Args::default();
    let mut i = 0;
    while let Some(&arg) = args.get(i) {
        i += 1;
        if arg == "--" {
            break;
        }
        if !arg.starts_with("--") {
            i -= 1;
            break;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg, None),
        };
        if name == "--help" && inline.is_none() {
            out.help = true;
            continue;
        }
        if name == "--fail-fast" && inline.is_none() {
            out.fail_fast = true;
            continue;
        }
        let value = match inline {
            Some(v) => v.to_owned(),
            None => {
                let v = args.get(i).ok_or_else(|| format!("{name} needs a value"))?;
                i += 1;
                (*v).to_owned()
            }
        };
        match name {
            "--cwd" => out.cwd = Some(value),
            "--cap" => out.cap = Some(value.parse().map_err(|_| format!("--cap must be a number of bytes, not {value:?}"))?),
            "--timeout-ms" => {
                let ms = value.parse().map_err(|_| format!("--timeout-ms must be a whole number of milliseconds, not {value:?}"))?;
                out.timeout = Some(CallTimeout::from_millis("--timeout-ms", ms).map_err(|e| e.0)?);
            }
            "--file" => out.file = Some(value),
            "--after" => {
                let mut waits = Vec::new();
                if !value.trim().is_empty() {
                    for part in value.split(',') {
                        waits.push(
                            part.trim()
                                .parse()
                                .map_err(|_| format!("--after must be command numbers separated by commas, not {value:?}"))?,
                        );
                    }
                }
                out.after.push(waits);
            }
            _ => return Err(format!("unknown option {name}")),
        }
    }
    out.commands = args[i..].iter().map(|s| (*s).to_owned()).collect();
    Ok(out)
}

/// The text `--file` names: a file, or standard input for `-`.
fn read_file(path: &str) -> Result<String, String> {
    let bytes = if path == "-" {
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut bytes).map(|_| bytes)
    } else {
        std::fs::read(path)
    };
    let bytes = bytes.map_err(|e| format!("cannot read {path}: {e}"))?;
    String::from_utf8(bytes).map_err(|_| format!("{path} is not UTF-8 text"))
}

/// The settings and the output folder swept, or the status to exit with.
fn load_config() -> Result<Config, u8> {
    let config = Config::from_env().map_err(|e| {
        eprintln!("lajush: {}", e.0);
        2
    })?;
    output::sweep(&config.output_files);
    Ok(config)
}

/// The worker program, or the status to exit with.
fn load_program() -> Result<WorkerProgram, u8> {
    WorkerProgram::this_exe().map_err(|e| {
        eprintln!("lajush: cannot find this program: {e}");
        125
    })
}

/// The settings, the worker program and the output folder swept, or the
/// status to exit with.
fn prepare() -> Result<(Config, WorkerProgram), u8> {
    let config = load_config()?;
    let program = load_program()?;
    Ok((config, program))
}

fn usage(message: &str, help: &str) -> u8 {
    eprintln!("lajush: {message}\n{help}");
    2
}

/// `lajush run`; returns the exit status.
/// @param args: command-line arguments after `run`.
pub fn run(args: &[&str]) -> u8 {
    let args = match parse(args) {
        Ok(a) => a,
        Err(e) => return usage(&e, RUN_HELP),
    };
    if args.help {
        return print_stdout_line("lajush", RUN_HELP);
    }
    if args.fail_fast || !args.after.is_empty() {
        return usage("--fail-fast and --after are run_batch options", RUN_HELP);
    }
    // The command is settled before the worker starts: a `--file` is read
    // first, as it was before the eager fork, so an unreadable file fails
    // before any worker starts (and before a config error is reported).
    // Only the config load below overlaps the worker's start.
    let command = match (&args.file, args.commands.as_slice()) {
        (Some(path), []) => match read_file(path) {
            Ok(text) => text,
            Err(e) => {
                eprintln!("lajush: {e}");
                return 125;
            }
        },
        (None, [command]) => command.clone(),
        _ => return usage("give one command, or --file", RUN_HELP),
    };
    crate::startup_trace::mark("cli-command-settled");
    let mut program = match load_program() {
        Ok(p) => p,
        Err(code) => return code,
    };
    // Standard input is passed on unless --file - has read it.
    let stdin = if args.file.as_deref() == Some("-") { None } else { crate::job::inheritable_stdin().ok() };
    let frame_limit = match Config::frame_limit_from_env() {
        Ok(limit) => limit,
        Err(e) => {
            eprintln!("lajush: {}", e.0);
            return 2;
        }
    };
    crate::startup_trace::mark("cli-program-loaded");
    // Start first: the worker (or, single-process, the shell build) starts
    // while the config below still loads, so the load overlaps the start
    // instead of preceding it. Dropping the backend ends the worker, so a
    // failure below leaves none behind; single-process, the command
    // simply never runs. Known change from before the eager fork: the
    // shell now builds even when the config then fails, and a
    // program/frame-limit failure is reported before the rest of the
    // config is checked — each single failure keeps its old exit status.
    // The program is still loaded (and can still fail) before dispatch,
    // as it was when every run needed it: the fallback needs it, and the
    // failure keeps its status and place either way.
    let (stdin_file, stdin_raw) = match stdin {
        Some((file, raw)) => (Some(file), Some(raw)),
        None => (None, None),
    };
    let orphan_guard = crate::job::arm_orphan_guard();
    crate::startup_trace::mark(if orphan_guard { "cli-orphan-guard" } else { "cli-orphan-guard-none" });
    let (mut backend, stdin) = match crate::single_process::try_start(&command, args.cwd.as_deref(), stdin_file, frame_limit) {
        crate::single_process::Start::Single(single) => (RunBackend::Single(single), None),
        crate::single_process::Start::Worker(stdin_file) => {
            if let Some(raw) = stdin_raw {
                program.envs.push((crate::worker::STDIN_VAR.into(), raw.to_string().into()));
            }
            (RunBackend::Worker(Box::new(Session::single_forked_early(frame_limit, program, orphan_guard))), stdin_file)
        }
    };
    crate::startup_trace::mark("cli-session");
    let config = match load_config() {
        Ok(c) => c,
        Err(code) => return code,
    };
    let cap = args.cap.unwrap_or(config.output_cap);
    let files = config.output_files.clone();
    let redact = config.redact_secrets;
    backend.set_config(config);
    crate::startup_trace::mark("cli-prepared");
    let timeout = Some(args.timeout.unwrap_or(MAX_TIMEOUT_CALL));
    if args.cap == Some(0) {
        // No cap: the bytes go out unchanged as they come, still
        // contained, so what the command left running ends with the run.
        let mut out = std::io::stdout().lock();
        let mut err = std::io::stderr().lock();
        // The first write failure per stream is kept and reported at the
        // end (#21): a failed stream is not written to again, and a closed
        // pipe stops the command early instead of letting it run on
        // behind a reader that is gone.
        let cancel = AtomicBool::new(false);
        let mut out_error: Option<io::Error> = None;
        let mut err_error: Option<io::Error> = None;
        let (status, start) = backend.run_raw(&command, args.cwd.as_deref(), timeout, Some(&cancel), &mut |stream, bytes| {
            let (w, slot): (&mut dyn Write, &mut Option<io::Error>) = match stream {
                Stream::Stdout => (&mut out, &mut out_error),
                Stream::Stderr => (&mut err, &mut err_error),
            };
            if slot.is_none()
                && let Err(e) = w.write_all(bytes).and_then(|()| w.flush())
            {
                if e.kind() == io::ErrorKind::BrokenPipe {
                    cancel.store(true, Ordering::Release);
                }
                *slot = Some(e);
            }
        });
        crate::startup_trace::mark("cli-run-raw-done");
        drop(stdin);
        crate::startup_trace::mark("cli-dropped");
        return backend.finish(&status, || {
            let code = exit_status(&status, start.elapsed().as_millis(), &mut err);
            host_write_status("lajush", out_error, err_error, &mut err).unwrap_or(code)
        });
    }
    let room = Room::new(cap);
    let mut out = RawCap::new(std::io::stdout().lock(), room, files.clone(), redact);
    let mut err = RawCap::new(std::io::stderr().lock(), room, files, redact);
    // As on the `--cap=0` path: a closed pipe stops the command early,
    // and the first write failure per stream decides the status at the end.
    let cancel = AtomicBool::new(false);
    let (status, start) = backend.run_raw(&command, args.cwd.as_deref(), timeout, Some(&cancel), &mut |stream, bytes| {
        match stream {
            Stream::Stdout => out.push(bytes),
            Stream::Stderr => err.push(bytes),
        }
        if out.broken_pipe() || err.broken_pipe() {
            cancel.store(true, Ordering::Release);
        }
    });
    crate::startup_trace::mark("cli-run-raw-done");
    drop(stdin);
    crate::startup_trace::mark("cli-dropped");
    backend.finish(&status, || {
        let (_out, out_error) = out.finish();
        let (mut err, err_error) = err.finish();
        let code = exit_status(&status, start.elapsed().as_millis(), &mut err);
        host_write_status("lajush", out_error, err_error, &mut err).unwrap_or(code)
    })
}

/// Where one `lajush run` command runs: in this process
/// ([`crate::single_process`], the Windows default) or in a worker
/// session. Both answer the same `run_raw` contract, so everything
/// around them — cap, streams, statuses — is shared.
enum RunBackend {
    Worker(Box<Session>),
    Single(Box<crate::single_process::SingleProcess>),
}

impl RunBackend {
    fn set_config(&mut self, config: Config) {
        match self {
            Self::Worker(session) => session.set_config(config),
            Self::Single(single) => single.set_config(config),
        }
    }

    fn run_raw(
        &mut self,
        command: &str,
        cwd: Option<&str>,
        timeout: Option<CallTimeout>,
        cancel: Option<&AtomicBool>,
        sink: &mut dyn FnMut(Stream, &[u8]),
    ) -> (Status, Instant) {
        match self {
            Self::Worker(session) => session.run_raw(command, cwd, timeout, cancel, sink),
            // The command and cwd were settled when the backend started,
            // before the config loaded, as the worker's were.
            Self::Single(single) => single.run_raw(timeout, cancel, sink),
        }
    }

    /// Ends the backend after the call, around `finish_output` (the cap
    /// finish and exit-status computation, which returns the code).
    /// A clean worker is let go instead of stopped, before the output
    /// finishes, as before: it exits by itself once its requests end,
    /// and anything else ends everything the command left running.
    /// Single-process finishes the output first, then ends its tree and
    /// the process back to back, so a background task woken by its
    /// descendant's death gets no window to run on.
    fn finish(self, status: &Status, finish_output: impl FnOnce() -> u8) -> u8 {
        match self {
            Self::Worker(session) => {
                if matches!(status, Status::Done { .. }) {
                    session.release_clean();
                } else {
                    drop(session);
                }
                finish_output()
            }
            Self::Single(single) => {
                let code = finish_output();
                single.finish(code)
            }
        }
    }
}

/// The exit status a failed write to this program's own standard output or
/// standard error earns, or `None` when both streams wrote cleanly (#21).
/// A closed pipe is 141 (128+SIGPIPE, as a GNU program ends) and quiet;
/// any other failure (a full disk, a closed descriptor) is 2, the 0.0.8
/// baseline, with the cause said on `err` when standard output failed.
/// Standard output's failure wins when both failed; a standard-error-only
/// failure has nowhere safe to be said, so it is the status alone.
fn host_write_status(program: &str, out_error: Option<io::Error>, err_error: Option<io::Error>, err: &mut impl Write) -> Option<u8> {
    if let Some(e) = out_error {
        if e.kind() == io::ErrorKind::BrokenPipe {
            return Some(BROKEN_PIPE_STATUS);
        }
        let _ = writeln!(err, "{program}: error writing standard output: {}", describe(&e));
        return Some(2);
    }
    err_error.map(|e| if e.kind() == io::ErrorKind::BrokenPipe { BROKEN_PIPE_STATUS } else { 2 })
}

/// Prints `text` and a newline to standard output; returns the exit
/// status, reporting a failed write as [`host_write_status`] does. The
/// help and version texts go through here so they cannot fail silently.
pub fn print_stdout_line(program: &str, text: &str) -> u8 {
    let mut out = std::io::stdout().lock();
    match writeln!(out, "{text}").and_then(|()| out.flush()) {
        Ok(()) => 0,
        Err(e) => host_write_status(program, Some(e), None, &mut std::io::stderr().lock()).unwrap_or(2),
    }
}

/// The longest a command runs on the command line unless told otherwise.
const MAX_TIMEOUT_CALL: CallTimeout = CallTimeout::MAX;

/// Says on `err` how a call ended when the command did not end by itself;
/// returns `lajush run`'s exit status. Work the command left running was
/// ended with the worker, as nothing of it may outlive lajush: that is not
/// said, as bash would not say it either.
fn exit_status(status: &Status, ms: u128, err: &mut impl Write) -> u8 {
    match status {
        Status::Done { exit } | Status::Background { exit } => *exit,
        Status::Timeout => {
            let _ = writeln!(err, "lajush: timed out after {ms} ms");
            124
        }
        Status::Cancelled => 130,
        Status::WorkerDied => {
            let _ = writeln!(err, "lajush: the shell process died after {ms} ms");
            137
        }
        Status::Error(message) => {
            let _ = writeln!(err, "lajush: {message}");
            125
        }
    }
}

/// Where a stream past its cap is kept whole.
enum Kept {
    File { path: std::path::PathBuf, file: std::fs::File, written: u64 },
    Failed(String),
}

/// One output stream of `lajush run`: the command's bytes, unchanged. The first half of what a cut stream shows goes out as it comes; the rest is held, and goes out at the end when the whole stream fits in its room.
/// Past it every byte goes to a file, and the stream ends with a line naming the file, a `[summary:]` of what was cut (the MCP tool's [`Summary`], fed the raw bytes), and the last lines that fit in the other half.
struct RawCap<W: Write> {
    out: W,
    room: Room,
    half: usize,
    /// What went out already (at most `half` bytes), for the file.
    head: Vec<u8>,
    held: VecDeque<u8>,
    total: u64,
    files: OutputFiles,
    kept: Option<Kept>,
    /// Started once the stream outgrows the cap, so the summary covers every
    /// byte, not only the part cut.
    summary: Option<Summary>,
    redact: Option<Redactor>,
    /// The first failure writing to `out`, kept for the exit status (#21).
    /// Once set, `out` is not written to again; the cap, kept file and
    /// summary accounting carry on so they stay whole.
    first_error: Option<io::Error>,
}

impl<W: Write> RawCap<W> {
    /// @param out: stream; @param room: how much of it is shown; @param files: kept files; @param redact: redact secrets.
    fn new(out: W, room: Room, files: OutputFiles, redact: bool) -> Self {
        let half = room.cut / 2;
        let redact = redact.then(Redactor::default);
        Self {
            out,
            room,
            half,
            head: Vec::new(),
            held: VecDeque::new(),
            total: 0,
            files,
            kept: None,
            summary: None,
            redact,
            first_error: None,
        }
    }

    /// @param bytes: the next output bytes.
    fn push(&mut self, bytes: &[u8]) {
        if let Some(mut redact) = self.redact.take() {
            let emitted = redact.feed(bytes);
            self.redact = Some(redact);
            self.push_inner(&emitted);
        } else {
            self.push_inner(bytes);
        }
    }

    /// Whether writing to the stream met a closed pipe, so the caller can
    /// stop the worker early.
    fn broken_pipe(&self) -> bool {
        self.first_error.as_ref().is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
    }

    /// Writes `bytes` unless an earlier write already failed, keeping the
    /// first failure.
    fn write(&mut self, bytes: &[u8]) {
        if self.first_error.is_none()
            && let Err(e) = self.out.write_all(bytes)
        {
            self.first_error = Some(e);
        }
    }

    /// @param bytes: the next output bytes.
    fn push_inner(&mut self, mut bytes: &[u8]) {
        self.total += bytes.len() as u64;
        if self.kept.is_none() && self.head.len() < self.half {
            let n = bytes.len().min(self.half - self.head.len());
            self.write(&bytes[..n]);
            if self.first_error.is_none()
                && let Err(e) = self.out.flush()
            {
                self.first_error = Some(e);
            }
            self.head.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
        }
        if bytes.is_empty() {
            return;
        }
        self.held.extend(bytes);
        if let Some(kept) = &mut self.kept {
            keep(kept, bytes, self.files.file_cap);
            if let Some(summary) = &mut self.summary {
                summary.feed(bytes);
            }
        } else if self.head.len() + self.held.len() > self.room.whole {
            let mut kept = match output::new_kept_file(&self.files) {
                Ok((path, file)) => Kept::File { path, file, written: 0 },
                Err(e) => Kept::Failed(e.to_string()),
            };
            let (a, b) = self.held.as_slices();
            for part in [self.head.as_slice(), a, b] {
                keep(&mut kept, part, self.files.file_cap);
            }
            output::keep_under_cap(&self.files);
            // The head and what is held are every byte so far: nothing was
            // cut yet, so the summary fed them covers the whole stream.
            let mut summary = Summary::new();
            summary.feed(&self.head);
            summary.feed(a);
            summary.feed(b);
            self.summary = Some(summary);
            self.kept = Some(kept);
        }
        if self.kept.is_some() {
            let tail = self.room.cut - self.half;
            let extra = self.held.len().saturating_sub(tail);
            self.held.drain(..extra);
        }
    }

    /// Writes what is held and, past the cap, the line naming the file, the
    /// summary of what was cut, and the tail; returns the stream and the
    /// first write failure it met, if any.
    fn finish(mut self) -> (W, Option<io::Error>) {
        if let Some(mut redact) = self.redact.take() {
            let emitted = redact.end();
            self.push_inner(&emitted);
        }
        self.finish_inner()
    }

    fn finish_inner(mut self) -> (W, Option<io::Error>) {
        let held: Vec<u8> = std::mem::take(&mut self.held).into();
        match self.kept.take() {
            None => {
                self.write(&held);
            }
            Some(kept) => {
                if self.head.last().is_some_and(|&b| b != b'\n') {
                    self.write(b"\n");
                }
                // The tail from its first whole line, if it has one.
                let from = held.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
                let from = if from < held.len() { from } else { 0 };
                let tail = &held[from..];
                let cut = self.total - (self.head.len() + tail.len()) as u64;
                let total = self.total;
                // As the MCP path does, the summary is rendered only when the
                // cut output was kept in a file.
                let summary = match &kept {
                    Kept::File { .. } => self.summary.take().map(|s| s.render(None)).unwrap_or_default(),
                    Kept::Failed(_) => String::new(),
                };
                let line = match kept {
                    Kept::File { path, mut file, written } => {
                        if let Err(e) = file.flush() {
                            let e = e.to_string();
                            format!("[... {cut} bytes cut; they could not be kept: {e} ...]\n")
                        } else {
                            let path = output::slashed(&path);
                            if written == total {
                                format!("[... {cut} bytes cut; all {total} are in \"{path}\" ...]\n")
                            } else {
                                format!("[... {cut} bytes cut; the first {written} of {total} are in \"{path}\" ...]\n")
                            }
                        }
                    }
                    Kept::Failed(e) => format!("[... {cut} bytes cut; they could not be kept: {e} ...]\n"),
                };
                self.write(line.as_bytes());
                self.write(summary.as_bytes());
                self.write(tail);
            }
        }
        if self.first_error.is_none()
            && let Err(e) = self.out.flush()
        {
            self.first_error = Some(e);
        }
        (self.out, self.first_error)
    }
}

/// Adds `bytes` to the kept file, up to `cap` bytes in all.
fn keep(kept: &mut Kept, bytes: &[u8], cap: u64) {
    if let Kept::File { file, written, .. } = kept {
        let room = usize::try_from(cap.saturating_sub(*written)).unwrap_or(usize::MAX).min(bytes.len());
        match file.write_all(&bytes[..room]) {
            Ok(()) => *written += room as u64,
            Err(e) => *kept = Kept::Failed(e.to_string()),
        }
    }
}

/// @param args: `run_batch` arguments; returns the exit status.
pub fn run_batch(args: &[&str]) -> u8 {
    let args = match parse(args) {
        Ok(a) => a,
        Err(e) => return usage(&e, BATCH_HELP),
    };
    if args.help {
        return print_stdout_line("lajush", BATCH_HELP);
    }
    let commands: Vec<String> = match (&args.file, args.commands.is_empty()) {
        (Some(path), true) => match read_file(path) {
            Ok(text) => text.lines().filter(|l| !l.trim().is_empty()).map(str::to_owned).collect(),
            Err(e) => {
                eprintln!("lajush: {e}");
                return 2;
            }
        },
        (None, false) => args.commands.clone(),
        _ => return usage("give the commands, or --file", BATCH_HELP),
    };
    if commands.is_empty() {
        return usage("the file names no command", BATCH_HELP);
    }
    let (config, program) = match prepare() {
        Ok(p) => p,
        Err(code) => return code,
    };
    let after = match check_after(args.after, commands.len()) {
        Ok(after) => after,
        Err(e) => return usage(&e, BATCH_HELP),
    };
    let alone = args.cap.map_or_else(|| config.room(), |cap| Room { fold: config.fold, ..Room::new(cap) });
    let room = room_for(alone, commands.len());
    let timeout = Some(args.timeout.unwrap_or(MAX_TIMEOUT_CALL));
    let batch = BatchArgs { commands: commands.clone(), cwd: args.cwd.clone(), timeout, fail_fast: args.fail_fast, after };
    let count = commands.len();
    let slots = Mutex::new(vec![Slot::Waiting; count]);
    let changed = Condvar::new();
    let outcomes: Mutex<Vec<Option<Outcome>>> = Mutex::new((0..count).map(|_| None).collect());
    let cancel = AtomicBool::new(false);
    let start = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..count.min(config.max_calls) {
            scope.spawn(|| {
                let mut session = Session::cold(config.clone(), program.clone());
                while let Some(i) = next_slot(&slots, &changed, &batch, &cancel) {
                    let outcome = session.run_capped(&commands[i], args.cwd.as_deref(), timeout, None, room);
                    let done = if exited_zero(&outcome.status) { Slot::Ok } else { Slot::Failed };
                    outcomes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[i] = Some(outcome);
                    slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[i] = done;
                    changed.notify_all();
                }
                session.shutdown();
            });
        }
    });
    let mut outcomes = outcomes.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    let slots = slots.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    let notes: Vec<_> = (0..count).map(|_| None).collect();
    fit_reply(&mut outcomes, &notes, room, &config.output_files);
    let (text, _) = render_batch(&commands, &outcomes, &slots, &notes, start.elapsed().as_millis(), config.redact_secrets);
    let written = print_stdout_line("lajush", &text);
    if written != 0 {
        return written;
    }
    u8::from(slots.iter().any(|s| *s != Slot::Ok))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MAX_TIMEOUT;

    #[test]
    fn options_come_before_the_command() {
        let a = parse(&["--cwd", "/tmp", "--cap=100", "--timeout-ms", "5", "echo --cap"]).unwrap();
        assert_eq!((a.cwd.as_deref(), a.cap, a.commands), (Some("/tmp"), Some(100), vec!["echo --cap".to_owned()]));
        assert_eq!(a.timeout.map(CallTimeout::get), Some(std::time::Duration::from_millis(5)));
        assert_eq!(parse(&["--", "--help"]).unwrap().commands, ["--help"]);
        assert!(parse(&["--help"]).unwrap().help);
        assert!(parse(&["--cap", "x", "true"]).unwrap_err().contains("--cap"));
        assert!(parse(&["--cwd"]).unwrap_err().contains("needs a value"));
        assert!(parse(&["--nope", "true"]).unwrap_err().contains("unknown option"));
        assert!(parse(&["--timeout-ms", "0", "true"]).is_err());
        assert_eq!(parse(&["a", "--cwd", "b"]).unwrap().commands, ["a", "--cwd", "b"]);
    }

    #[test]
    fn batch_options_parse() {
        let a = parse(&["--fail-fast", "--after", "", "--after", "1,2", "--after=3", "echo a", "echo b", "echo c"]).unwrap();
        assert!(a.fail_fast);
        assert_eq!(a.after, vec![Vec::<usize>::new(), vec![1, 2], vec![3]]);
        assert_eq!(a.commands, ["echo a", "echo b", "echo c"]);
        assert!(parse(&["--after", "x", "true"]).unwrap_err().contains("--after"));
        assert!(parse(&["--after", "1,,2", "true"]).unwrap_err().contains("--after"));
        assert!(parse(&["--after", "-1", "true"]).unwrap_err().contains("--after"));
        assert!(parse(&["--after"]).unwrap_err().contains("needs a value"));
        assert!(parse(&["--fail-fast=true", "true"]).unwrap_err().contains("unknown option"));
        assert!(!parse(&["true"]).unwrap().fail_fast);
        assert!(parse(&["true"]).unwrap().after.is_empty());
    }

    #[test]
    fn the_default_limit_is_the_longest_one() {
        assert_eq!(MAX_TIMEOUT_CALL.get(), MAX_TIMEOUT);
    }

    fn files_in(name: &str) -> OutputFiles {
        let dir = std::env::temp_dir().join(format!("lajush_cli_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        OutputFiles { dir, file_cap: 1 << 30, total_cap: 1 << 30 }
    }

    /// The `[summary: …]` and `[line N: …]` lines of an output.
    fn summaries(out: &str) -> Vec<&str> {
        out.lines().filter(|l| l.starts_with("[summary: ") || l.starts_with("[line ")).collect()
    }

    #[test]
    fn cut_file_naming_output_gets_a_summary() {
        let files = files_in("cli_summary_files");
        let mut text = String::new();
        for (file, n) in [("src/a.rs", 40), ("src/b.rs", 12), ("lib/c.go", 3)] {
            for i in 0..n {
                text.push_str(&format!("{file}:{}:    let x = {i};\n", i + 1));
            }
        }
        let mut cap = RawCap::new(Vec::new(), Room::new(200), files.clone(), true);
        cap.push(text.as_bytes());
        let (out, error) = cap.finish();
        assert!(error.is_none());
        let out = String::from_utf8(out).expect("output is UTF-8");
        assert_eq!(summaries(&out), ["[summary: 55 lines name 3 files: src/a.rs (40), src/b.rs (12), lib/c.go (3)]"], "{out}");
        // The head stays the command's bytes, and the summary follows the cut marker.
        assert!(out.starts_with(&text[..100]), "{out:?}");
        let lines: Vec<&str> = out.lines().collect();
        let marker = lines.iter().position(|l| l.starts_with("[... ")).expect("a cut marker: {out}");
        assert!(lines[marker + 1].starts_with("[summary: "), "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn cut_error_output_gets_a_summary() {
        let files = files_in("cli_summary_errors");
        let mut text = String::new();
        for i in 1..=300 {
            match i {
                120 => text.push_str("error[E0308]: mismatched types\n"),
                130 => text.push_str("warning: unused variable: `x`\n"),
                200 => text.push_str("test parse::tests::bad ... FAILED\n"),
                _ => text.push_str(&format!("   Compiling crate{i} v0.1.0\n")),
            }
        }
        // In pieces, so the summary starts on one push and is fed by later ones.
        let bytes = text.as_bytes();
        let mut cap = RawCap::new(Vec::new(), Room::new(200), files.clone(), true);
        cap.push(&bytes[..500]);
        cap.push(&bytes[500..1500]);
        cap.push(&bytes[1500..]);
        let (out, error) = cap.finish();
        assert!(error.is_none());
        let out = String::from_utf8(out).expect("output is UTF-8");
        assert_eq!(
            summaries(&out),
            [
                "[summary: 2 error lines, 1 warning line]",
                "[line 120: error[E0308]: mismatched types]",
                "[line 130: warning: unused variable: `x`]",
                "[line 200: test parse::tests::bad ... FAILED]",
            ],
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_secret_split_across_pushes_is_redacted_in_output_and_kept_file() {
        let files = files_in("cli_redact_cut");
        let github = format!("ghp_{}", "A1".repeat(18));
        let mut text = String::new();
        for i in 1..=300 {
            if i == 150 {
                text.push_str(&format!("error: leaked {github}\n"));
            } else {
                text.push_str(&format!("step {i}\n"));
            }
        }
        let bytes = text.as_bytes();
        let at = text.find(&github).unwrap() + 10;
        let mut cap = RawCap::new(Vec::new(), Room::new(200), files.clone(), true);
        cap.push(&bytes[..at]);
        cap.push(&bytes[at..]);
        let (out, error) = cap.finish();
        assert!(error.is_none());
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains(&github) && out.contains("[redacted]"), "{out}");
        let kept = std::fs::read_dir(&files.dir).unwrap().flatten().next().unwrap().path();
        let kept_text = std::fs::read_to_string(kept).unwrap();
        assert!(!kept_text.contains(&github) && kept_text.contains("[redacted]"), "{kept_text}");
        let mut cap = RawCap::new(Vec::new(), Room::new(200), files.clone(), false);
        cap.push(format!("{github}\n").as_bytes());
        assert_eq!(cap.finish().0, format!("{github}\n").into_bytes());
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn colored_secret_is_redacted_and_cap_counts_ansi_bytes() {
        let files = files_in("cli_color_redact");
        let text = "\x1b[1;34m\"password\"\x1b[0m\x1b[1;39m:\x1b[0m \x1b[0;32m\"hunter2secret\"\x1b[0m\n";
        let mut cap = RawCap::new(Vec::new(), Room::new(200), files.clone(), true);
        cap.push(text.as_bytes());
        let (out, error) = cap.finish();
        assert!(error.is_none());
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("hunter2secret") && out.contains("\"[redacted]\"") && out.contains("\x1b[1;34m"), "{out:?}");
        let colored = format!("\x1b[31m{}\x1b[0m\n", "x".repeat(190));
        let mut cap = RawCap::new(Vec::new(), Room::new(200), files.clone(), true);
        cap.push(colored.as_bytes());
        assert_eq!(cap.total, colored.len() as u64);
        assert_eq!(cap.finish().0, colored.into_bytes());
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn uncut_output_has_no_summary_and_is_unchanged() {
        let files = files_in("cli_summary_uncut");
        let mut cap = RawCap::new(Vec::new(), Room::new(200), files.clone(), true);
        cap.push(b"hello\n");
        let (out, error) = cap.finish();
        assert!(error.is_none());
        assert_eq!(out, b"hello\n");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    /// A writer that fails every write with `kind`, counting attempts.
    struct Failing {
        kind: io::ErrorKind,
        attempts: usize,
    }

    impl Write for Failing {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            self.attempts += 1;
            Err(io::Error::from(self.kind))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn raw_cap_keeps_the_first_write_error_and_stops_writing() {
        let files = files_in("cli_write_error");
        let mut cap = RawCap::new(Failing { kind: io::ErrorKind::BrokenPipe, attempts: 0 }, Room::new(200), files.clone(), true);
        cap.push(b"hello\n");
        assert!(cap.broken_pipe());
        cap.push(&[b'x'; 500]);
        let (out, error) = cap.finish();
        assert_eq!(out.attempts, 1, "a failed stream must not be written to again");
        assert_eq!(error.expect("the first error is kept").kind(), io::ErrorKind::BrokenPipe);
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    /// The status a write failure earns: 141 quiet for a closed pipe, 2
    /// with the cause said for anything else, standard output first.
    #[test]
    fn host_write_status_maps_broken_pipe_to_141_and_other_failures_to_2() {
        let mut err: Vec<u8> = Vec::new();
        assert_eq!(host_write_status("lajush", None, None, &mut err), None);
        assert_eq!(host_write_status("lajush", Some(io::Error::from(io::ErrorKind::BrokenPipe)), None, &mut err), Some(141));
        assert!(err.is_empty(), "a closed pipe is quiet: {}", String::from_utf8_lossy(&err));
        let full = io::Error::from_raw_os_error(28);
        assert_eq!(host_write_status("lajush", Some(full), None, &mut err), Some(2));
        assert!(String::from_utf8_lossy(&err).contains("error writing standard output"), "{}", String::from_utf8_lossy(&err));
        // Standard error alone: the status, with nothing said.
        let mut err: Vec<u8> = Vec::new();
        assert_eq!(host_write_status("lajush", None, Some(io::Error::from(io::ErrorKind::BrokenPipe)), &mut err), Some(141));
        assert_eq!(host_write_status("lajush", None, Some(io::Error::from_raw_os_error(9)), &mut err), Some(2));
        assert!(err.is_empty());
        // Both failed: standard output decides.
        let mut err: Vec<u8> = Vec::new();
        let both =
            host_write_status("lajush", Some(io::Error::from_raw_os_error(28)), Some(io::Error::from(io::ErrorKind::BrokenPipe)), &mut err);
        assert_eq!(both, Some(2));
    }
}
