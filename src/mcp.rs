//! `lajush mcp`: an MCP server on stdin and stdout with two tools, `run` and
//! `run_batch`, backed by shell engines in this process
//! ([`crate::core_shell`], no worker process). Messages are JSON-RPC 2.0,
//! one per line.
//!
//! Calls run side by side, each in its own session, up to
//! [`Config::max_calls`] commands at once; a call read past that waits in a
//! queue of at most four times `max_calls` calls, and a call past that is
//! refused with an error at once. A batch holds one place for itself and
//! takes more while they are free, so it never waits on itself.
//!
//! Speed: threads take turns as the reader of stdin (the Leader/Followers
//! pattern). The thread that reads a call gives the reader's turn to a
//! waiting thread and then runs the call itself, so no hand-off between
//! threads sits between a request arriving and its command starting. When no
//! thread is left waiting, a new one starts, so stdin is always read and a
//! cancellation takes effect at once.
//!
//! A cancelled call gets no reply. When stdin ends, every running call is
//! stopped, queued calls are dropped, and the server exits once those calls
//! have ended, ending the programs they started. A hard crash, abort or
//! self-kill in a command ends this process and the whole session with it:
//! the accepted divergence of running the shell here (see
//! [`crate::core_shell`]).
//!
//! Sessions not in use are kept for the next calls, at most four of them
//! (a further one is shut down, ending any background work it still held),
//! each keeping its shell engine warm: rebuilding an engine per call
//! churned runtimes and shell templates through the allocator, which
//! the soak measured as steady RSS growth on Windows.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::cache::Cache;
use crate::config::{CallTimeout, Config, MAX_TIMEOUT};
use crate::core_shell::CoreSession;
use crate::output;
use crate::same::{Note, Same};
use crate::session::{Outcome, Status};

/// The `run` tool's description, naming the system the commands run on.
macro_rules! description {
    ($system:literal) => {
        concat!(
            "Run a bash command line on ",
            $system,
            "; returns stdout, stderr after `[stderr]`, then a status line. Fresh shell each call: `cd`, variables and \
functions do not carry over; stdin empty. Output is whole unless very long: then both ends and a command for \
the next part; routine lines counted. Parallel calls run side by side. Background work keeps running until the server exits; later output \
is dropped."
        )
    };
}
#[cfg(windows)]
const DESCRIPTION: &str = description!("Windows");
#[cfg(target_os = "linux")]
const DESCRIPTION: &str = description!("Linux");
#[cfg(all(unix, not(target_os = "linux")))]
const DESCRIPTION: &str = description!("Unix");

const BATCH_DESCRIPTION: &str = "Run several bash command lines side by side, each in a fresh shell; returns each part \
in the order given, then a `[batch: ...]` summary. With `after`, a command waits for the earlier ones it names and is \
skipped if one did not exit 0. Concurrency is capped; the rest wait. An error only when no command exited 0.";

/// `lajush mcp --help`.
pub const MCP_HELP: &str = "usage: lajush mcp
       lajush mcp --http 127.0.0.1:<port>
Serves an MCP server with two tools, `run` and `run_batch`, that run bash
command lines in fresh shells. Without --http it speaks JSON-RPC 2.0 on
standard input and output, one message per line, until stdin ends; with
--http it serves Streamable HTTP at /mcp instead.

  --http <address>  serve HTTP at <address>, for example 127.0.0.1:8808;
                    the address must be a loopback one

The HTTP server takes only requests from this computer: an Origin other
than localhost or a loopback address is refused, and every request needs
`Authorization: Bearer <token>`, the token from LAJUSH_HTTP_TOKEN or, when
that is unset, one printed on stderr at start. A session begun by
`initialize` is named in the Mcp-Session-Id header, which every later
message must carry; DELETE /mcp ends it. The server runs until stdin ends
(or, over HTTP, until it is stopped).

Examples:
  lajush mcp
  LAJUSH_HTTP_TOKEN=my-token lajush mcp --http 127.0.0.1:8808";

/// Protocol versions with an `initialize` handshake that this server speaks,
/// oldest first; a client asking for another one gets the newest.
const PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

/// JSON-RPC error codes.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const SERVER_ERROR: i64 = -32000;

/// Calls that may wait for a place, per place (`max_calls`): past this a
/// call is refused instead of queued.
const QUEUE_PER_PLACE: usize = 4;

/// Idle sessions kept for the next calls; extras are shut down.
const IDLE_CAP: usize = 4;

/// Least output shown of a long stream of a batch, whatever the batch's size.
const MIN_BATCH_SHARE: usize = 2048;

/// Most bytes of output in one reply, unless `LAJUSH_OUTPUT_CAP` asks for more: under the 50,000 characters past which
/// Claude Code puts a tool's answer in a file.
const REPLY: usize = 48_000;

/// What the tools tell Claude Code of their longest answer (`anthropic/maxResultSizeChars`), so that it takes every answer
/// as it is, also of a batch of many commands.
const LONGEST_ANSWER: usize = 200_000;

/// Most bytes of output in one reply. @param cap: most bytes of one stream shown whole.
const fn reply_room(cap: usize) -> usize {
    let room = cap.saturating_mul(8) / 5;
    if room > REPLY { room } else { REPLY }
}

/// How much of each stream one of `count` commands in a reply shows. @param room: how much one alone shows. @param count: how many commands there are.
pub(crate) fn room_for(room: output::Room, count: usize) -> output::Room {
    output::Room { cut: (reply_room(room.whole) / count.max(1)).clamp(MIN_BATCH_SHARE, output::CUT).min(room.whole), ..room }
}

/// Holds the outcomes of one reply together to the room it has; the longest streams are cut first.
/// @param outcomes: what the commands gave. @param notes: the note standing for each one's output, if any. @param room: how much of each stream is shown. @param files: where cut output is kept.
pub(crate) fn fit_reply(outcomes: &mut [Option<Outcome>], notes: &[Option<Note>], room: output::Room, files: &output::OutputFiles) {
    let mut streams = Vec::with_capacity(outcomes.len() * 2);
    for (i, outcome) in outcomes.iter_mut().enumerate() {
        let Some(outcome) = outcome else { continue };
        let note = notes.get(i).and_then(Option::as_ref);
        if note.is_none_or(|n| n.prepend) {
            streams.push((&mut outcome.stdout, &mut outcome.stdout_file));
        }
        if note.is_none_or(|n| !n.covers_stderr) {
            streams.push((&mut outcome.stderr, &mut outcome.stderr_file));
        }
    }
    output::fit(&mut streams, reply_room(room.whole), room, files);
    for (text, _) in streams.iter_mut().filter(|_| room.fold) {
        if let Some(short) = crate::group::grouped(text) {
            **text = short;
        }
    }
}

/// Serves MCP on this process's stdin and stdout until stdin ends, itself
/// or through a relay (`LAJUSH_SHARED`, `LAJUSH_RELAY`).
mod http;

/// Bounds the kept output files a little after start, off the cold
/// path: the sweep walks a directory, and nothing in `initialize` or
/// the first call depends on it. A server that ends before the delay
/// leaves the bounding to the next server's sweep, as a server that
/// ends at any point leaves its kept files to a later sweep (#54).
pub(crate) fn sweep_later(files: &output::OutputFiles) {
    let files = files.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        output::sweep(&files);
    });
}

/// `lajush mcp --http <address>`: serves MCP over Streamable HTTP at
/// `address`, every session over one core (see [`http`]).
pub fn http_main(address: &str) -> i32 {
    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("lajush: {}", e.0);
            return 2;
        }
    };
    crate::job::keep_std_handles_private();
    sweep_later(&config.output_files);
    i32::from(http::main(config, address))
}

pub fn main() -> i32 {
    main_as(true)
}

/// A relay's core (`lajush core`): serves MCP on stdin and stdout itself,
/// whatever `LAJUSH_SHARED` and `LAJUSH_RELAY` say.
pub fn relayed() -> i32 {
    main_as(false)
}

/// Serves MCP on stdin and stdout; through a relay if `relaying` and the
/// settings ask for one.
fn main_as(relaying: bool) -> i32 {
    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("lajush: {}", e.0);
            return 2;
        }
    };
    // Programs a command starts get their own pipes; none of them may
    // also hold the client's.
    crate::job::keep_std_handles_private();
    if relaying && config.shared {
        return i32::from(proxy(&config));
    }
    if relaying && config.relay {
        return crate::relay::main(&config);
    }
    sweep_later(&config.output_files);
    let input: ReadLine = Box::new(|line: &mut Vec<u8>| io::stdin().lock().read_until(b'\n', line));
    #[cfg(windows)]
    crate::git_ready::warm();
    let core = Arc::new(Core::new(config));
    let server = Arc::new(Server::new(core.clone(), input, Box::new(io::stdout())));
    server.spawn_follower(&mut server.state());
    server.serve();
    server.join_threads();
    // Files replies named stay (#54): a later session may still read a
    // pointer from this one. A later sweep bounds them.
    // Nobody may be reading stderr any more.
    let _ = writeln!(io::stderr(), "lajush: {}", core.stats.line());
    // Dropping the last handle drops every session, which stops
    // every engine and ends the programs they started.
    0
}

/// Relays this client to the shared core, starting the core when none
/// serves the pipe: stdin to the core, the core's replies to stdout. When
/// stdin ends, so does the connection, as stdin's end ends a server.
fn proxy(config: &Config) -> u8 {
    let name = match config.pipe.clone().map_or_else(crate::pipe::default_name, Ok) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("lajush: cannot name the shared core's pipe: {e}");
            return 1;
        }
    };
    let connection = match connect_or_start(&name, config.ready) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("lajush: cannot reach the shared core at {name}: {e}");
            return 1;
        }
    };
    let (mut from_core, mut to_core) = match connection.split() {
        Ok(halves) => halves,
        Err(e) => {
            eprintln!("lajush: {e}");
            return 1;
        }
    };
    let cwd = std::env::current_dir().ok().map(|d| d.to_string_lossy().into_owned());
    if writeln!(to_core, "{}", json!({"lajush": "hello", "cwd": cwd, "max_calls": config.max_calls})).is_err() {
        eprintln!("lajush: the shared core at {name} closed the connection");
        return 1;
    }
    std::thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut to_core);
        // Ending the process closes the pipe: the core cancels this client's calls.
        std::process::exit(0);
    });
    match io::copy(&mut from_core, &mut io::stdout()) {
        Ok(_) => eprintln!("lajush: the shared core at {name} ended"),
        Err(e) => eprintln!("lajush: the shared core at {name}: {e}"),
    }
    1
}

/// A connection to the core at `name`, started if none serves it.
fn connect_or_start(name: &str, ready: Duration) -> io::Result<crate::pipe::Connection> {
    match crate::pipe::connect(name, ready) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        other => return other,
    }
    let (mut core, log) = start_core(name)?;
    let until = Instant::now() + ready;
    let result = loop {
        match crate::pipe::connect(name, until.saturating_duration_since(Instant::now())) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && Instant::now() < until && matches!(core.try_wait(), Ok(None)) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            other => break other,
        }
    };
    // What the core wrote before it served, or before it ended: only kept
    // to explain a failure. Removed while the core still writes to it.
    let said = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    result.map_err(|e| match core.try_wait() {
        Ok(Some(status)) => io::Error::new(e.kind(), format!("{e}; the core ended ({status}): {}", said.trim())),
        _ => e,
    })
}

/// Starts `lajush core <name>`, detached: no stdin or stdout, its program's
/// folder (so no client's folder is held open), and out of this client's
/// process tree (Windows: a hidden console and out of the client's job where
/// the job allows it; Unix: a session of its own), so it outlives the
/// client. Its stderr goes to the file returned.
fn start_core(name: &str) -> io::Result<(std::process::Child, std::path::PathBuf)> {
    use std::process::{Command, Stdio};
    let exe = crate::self_exe::path()?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let log = std::env::temp_dir().join(format!("lajush-core-{}-{nanos}.txt", std::process::id()));
    let mut command = Command::new(&exe);
    if let Some(folder) = exe.parent() {
        command.current_dir(folder);
    }
    command.arg("core").arg(name).stdin(Stdio::null()).stdout(Stdio::null()).stderr(std::fs::File::create(&log)?);
    #[cfg(windows)]
    let child = {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
        let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
        // A job that does not allow breaking away refuses the flag.
        match command.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB).spawn() {
            Ok(child) => child,
            Err(_) => command.creation_flags(flags).spawn()?,
        }
    };
    #[cfg(unix)]
    let child = {
        crate::job::prepare(&mut command);
        command.spawn()?
    };
    Ok((child, log))
}

/// The shared core: serves every client that connects to `name` until none
/// has been connected for `LAJUSH_CORE_IDLE_MS`.
pub fn core_main(name: &str) -> u8 {
    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("lajush: {}", e.0);
            return 2;
        }
    };
    crate::job::keep_std_handles_private();
    let mut listener = match crate::pipe::Listener::bind(name) {
        Ok(l) => l,
        Err(e) => {
            // Also when another core claimed the name first: it serves the clients.
            let _ = writeln!(io::stderr(), "lajush: cannot serve {name}: {e}");
            return 1;
        }
    };
    sweep_later(&config.output_files);
    let idle = config.core_idle;
    let core = Arc::new(Core::new(config));
    let clients = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut last_seen = Instant::now();
    let mut ending = false;
    // Once the name is closed, the core ends as soon as its last client goes.
    let mut closed = false;
    loop {
        // Once idle long enough, the name goes first and what connected
        // meanwhile is taken at once: a client that connected just as the core
        // ended would otherwise get a connection that closes before a reply.
        let wait = if ending { Duration::ZERO } else { Duration::from_millis(200) };
        match listener.accept(wait) {
            Ok(Some(connection)) => {
                ending = false;
                clients.fetch_add(1, Ordering::AcqRel);
                let (core, clients) = (core.clone(), clients.clone());
                std::thread::spawn(move || {
                    serve_client(core, connection);
                    clients.fetch_sub(1, Ordering::AcqRel);
                });
            }
            Ok(None) if ending => break,
            Ok(None) => {}
            Err(e) => {
                eprintln!("lajush: {name}: {e}");
                break;
            }
        }
        if clients.load(Ordering::Acquire) > 0 {
            last_seen = Instant::now();
        } else if closed || last_seen.elapsed() >= idle {
            listener.close_name();
            closed = true;
            ending = true;
        }
    }
    drop(listener);
    // Kept files stay for later readers (#54); a later sweep bounds them.
    0
}

/// Serves one client of the shared core until it goes: its hello line
/// first, naming the folder it was started in.
fn serve_client(core: Arc<Core>, connection: crate::pipe::Connection) {
    let Ok((reader, writer)) = connection.split() else { return };
    let mut reader = io::BufReader::new(reader);
    let mut hello = Vec::new();
    if !matches!(reader.read_until(b'\n', &mut hello), Ok(n) if n > 0) {
        return;
    }
    let hello: Value = serde_json::from_slice(&hello).unwrap_or(Value::Null);
    let input: ReadLine = Box::new(move |line: &mut Vec<u8>| reader.read_until(b'\n', line));
    let mut server = Server::new(core, input, Box::new(writer));
    server.cwd = hello.get("cwd").and_then(Value::as_str).map(str::to_owned);
    // A client of an earlier release says nothing: the core's own then.
    if let Some(n) = hello.get("max_calls").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()) {
        server.max_calls = n.clamp(1, crate::config::MAX_CALLS);
    }
    let server = Arc::new(server);
    server.spawn_follower(&mut server.state());
    server.serve();
    server.join_threads();
}

/// What the server did, summed up on stderr when it ends.
#[derive(Default)]
struct Stats {
    calls: AtomicU64,
    cached: AtomicU64,
    notes: AtomicU64,
    deltas: AtomicU64,
    /// Guesses at the next command, how many were right, and how many of
    /// those the cache could have answered ahead.
    guesses: AtomicU64,
    right: AtomicU64,
    ahead: AtomicU64,
    /// Bytes the commands wrote, cleaned, before cuts and notes.
    made: AtomicU64,
    /// Bytes of reply text sent.
    sent: AtomicU64,
}

impl Stats {
    /// Counts one command's answer, and `sent` bytes of reply.
    fn count(&self, outcome: Option<&Outcome>, note: Option<&Note>, sent: usize) {
        let Some(outcome) = outcome else { return };
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.cached.fetch_add(u64::from(outcome.cached), Ordering::Relaxed);
        self.notes.fetch_add(u64::from(note.is_some_and(|n| !n.delta)), Ordering::Relaxed);
        self.deltas.fetch_add(u64::from(note.is_some_and(|n| n.delta)), Ordering::Relaxed);
        self.made.fetch_add(outcome.made, Ordering::Relaxed);
        self.sent.fetch_add(sent as u64, Ordering::Relaxed);
    }

    /// Counts a guess at a call: whether it was right, and whether the cache
    /// could have answered it ahead.
    fn guessed(&self, right: bool, ahead: bool) {
        self.guesses.fetch_add(1, Ordering::Relaxed);
        self.right.fetch_add(u64::from(right), Ordering::Relaxed);
        self.ahead.fetch_add(u64::from(ahead), Ordering::Relaxed);
    }

    /// As in `2 calls, 1 answered from the cache, 1 same-output note, 0 changed-output deltas,
    /// 1 guess at the next command, 1 right (0 could be answered ahead), output 8000 bytes, sent 4100`.
    fn line(&self) -> String {
        let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
        let plural = |n: u64, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
        format!(
            "{}, {} answered from the cache, {}, {}, {} at the next command, {} right ({} could be answered ahead), output {} bytes, sent {} bytes",
            plural(get(&self.calls), "call"),
            get(&self.cached),
            plural(get(&self.notes), "same-output note"),
            plural(get(&self.deltas), "changed-output delta"),
            if get(&self.guesses) == 1 { "1 guess".to_owned() } else { format!("{} guesses", get(&self.guesses)) },
            get(&self.right),
            get(&self.ahead),
            get(&self.made),
            get(&self.sent),
        )
    }
}

/// What every client of this process shares: settings, kept answers,
/// counts and the sessions that run commands.
pub(crate) struct Core {
    config: Config,
    /// Answers kept for read-only commands.
    cache: Cache,
    /// Counts for the line written to stderr at the end.
    stats: Stats,
    /// Sessions not in use.
    idle: Mutex<Vec<CoreSession>>,
}

impl Core {
    pub(crate) fn new(config: Config) -> Self {
        // The first session's shell engine builds now, on its own
        // thread, so it is warm by the first call.
        let first = CoreSession::new(config.clone());
        Self { cache: Cache::new(config.cache), stats: Stats::default(), config, idle: Mutex::new(vec![first]) }
    }

    /// A core whose first session builds its shell only when a call
    /// needs it ([`CoreSession::cold`]): for an HTTP session, whose
    /// `initialize` must not wait on a shell build. A call that builds
    /// the shell instead waits at most `LAJUSH_READY_MS` and gets a
    /// proper error when the shell will not start.
    fn cold(config: Config) -> Self {
        Self { cache: Cache::new(config.cache), stats: Stats::default(), config, idle: Mutex::new(Vec::new()) }
    }

    /// A session for one command: a warm one if there is one.
    fn take_session(&self) -> CoreSession {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        // Sweep every idle session, not only the one taken: a retired
        // engine whose background work ended in a session nobody
        // reuses would otherwise sit in the pool for the core's life.
        for session in idle.iter_mut() {
            session.reap_retired();
        }
        match idle.iter().rposition(CoreSession::is_warm) {
            Some(i) => idle.swap_remove(i),
            None => idle.pop().unwrap_or_else(|| CoreSession::cold(self.config.clone())),
        }
    }

    /// Keeps a session for later, its engine warm. At most [`IDLE_CAP`]
    /// sessions are kept: a further one is shut down (background work
    /// it still held included) instead of pooled, so the pool cannot grow
    /// to peak concurrency and stay there. The cap decision is made under
    /// the lock; the shutdown itself waits with no lock held.
    fn give_session(&self, mut session: CoreSession) {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        if idle.len() >= IDLE_CAP {
            drop(idle);
            session.shutdown();
            return;
        }
        idle.push(session);
    }

    /// Stops every idle session, background work included: how a
    /// relay ends a core it ran in this process,
    /// as ending a core process ends its sessions by dropping them.
    /// Call only once no call is running (the server thread joined).
    pub(crate) fn shutdown_idle(&self) {
        let idle = std::mem::take(&mut *self.idle.lock().unwrap_or_else(PoisonError::into_inner));
        for mut session in idle {
            session.shutdown();
        }
    }

    /// The counts line a core process writes to stderr when it ends.
    pub(crate) fn stats_line(&self) -> String {
        self.stats.line()
    }

    /// Runs one command in a session of its own, or answers it from the cache.
    /// @param command: the command line. @param cwd: its folder. @param timeout: its limit. @param cancel: set when the call is cancelled. @param room: how much of its output is shown.
    fn run_command(
        &self,
        command: &str,
        cwd: Option<&str>,
        timeout: Option<CallTimeout>,
        cancel: &Arc<AtomicBool>,
        room: output::Room,
    ) -> Outcome {
        let wait = timeout.unwrap_or(self.config.timeout).get();
        self.cache.answer(command, cwd, room, wait, cancel, || {
            let mut session = self.take_session();
            let outcome = session.run_capped(command, cwd, timeout, cancel, room);
            self.give_session(session);
            outcome
        })
    }
}

/// One client: its turn to read, its calls and their notes, shared by the
/// threads serving it.
pub(crate) struct Server {
    core: Arc<Core>,
    /// What each command gave last time, for notes in place of output sent before.
    same: Same,
    state: Mutex<State>,
    /// Signalled when the reader's turn is free or the client is gone.
    turn: Condvar,
    /// Every thread started after the first.
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// Reads the client's next line; only the thread whose turn it is reads.
    input: Mutex<ReadLine>,
    /// Where replies go, one whole line at a time.
    output: Mutex<Box<dyn Write + Send>>,
    /// Guesses at this client's next command, counted and never run.
    guesser: Mutex<Guesser>,
    /// The folder a command without `cwd` runs in: where this client was
    /// started, for a client of a shared core; else the server's own.
    cwd: Option<String>,
    /// How many of this client's commands run at once: its own
    /// `LAJUSH_MAX_CALLS`, for a client of a shared core; else the core's.
    max_calls: usize,
}

/// A command and the folder it was given for.
type Call = (Option<String>, String);

/// Most commands a [`Guesser`] remembers the next one of; past this it
/// starts again.
const GUESSES_KEPT: usize = 4096;

/// Guesses at the next `run` call (speculation in shadow mode): the call
/// that followed this one last time. Nothing is run; the guesses are only
/// counted, to show whether running them ahead would pay.
#[derive(Default)]
struct Guesser {
    /// For each call, the one that came next last time.
    next: HashMap<Call, Call>,
    /// The call before this one.
    last: Option<Call>,
}

impl Guesser {
    /// Takes in the call now made: whether it was the one guessed, when
    /// there was a guess.
    fn see(&mut self, cwd: Option<&str>, command: &str) -> Option<bool> {
        let call = (cwd.map(str::to_owned), command.to_owned());
        let hit = self.last.as_ref().and_then(|last| self.next.get(last)).map(|guess| *guess == call);
        if let Some(last) = self.last.take() {
            if self.next.len() >= GUESSES_KEPT && !self.next.contains_key(&last) {
                self.next.clear();
            }
            self.next.insert(last, call.clone());
        }
        self.last = Some(call);
        hit
    }
}

/// Reads one line, with its `\n`, onto the end of the buffer; `Ok(0)` at the end.
pub(crate) type ReadLine = Box<dyn FnMut(&mut Vec<u8>) -> io::Result<usize> + Send>;

#[derive(Default)]
struct State {
    /// A thread is reading stdin.
    reading: bool,
    /// Threads not running a call: the reader and those waiting to read.
    free_threads: usize,
    /// Commands running or about to: one per call, more for a batch.
    places: usize,
    /// Calls read while every place was taken.
    queue: VecDeque<(Value, Value)>,
    /// Calls that have ended and are about to give their place to the first of `queue`. A client hears of the end before that happens,
    /// and the calls it then sends may be as many as the places and the queue hold: the queue takes one more for each of these.
    ending: usize,
    /// Calls given a place by a batch giving its places back, waiting for
    /// a free thread to run them: a waiting thread is woken for one
    /// instead of a new permanent thread being spawned per call.
    work: VecDeque<(Value, Value, Arc<AtomicBool>)>,
    /// The id and cancel flag of every running call.
    running: Vec<(Value, Arc<AtomicBool>)>,
    /// Stdin has ended.
    gone: bool,
}

thread_local! {
    static REPLIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What a message asks for.
enum Message {
    /// `tools/call`, with its id and params.
    Call(Value, Value),
    /// `notifications/cancelled` for this request id.
    Cancel(Value),
    /// Any other request, with its id, method and params.
    Request(Value, String, Value),
    /// A notification or response this server does not act on.
    Ignored,
    /// Not a JSON-RPC message: the error to send, with a null id.
    Invalid(i64, String),
}

impl Server {
    pub(crate) fn new(core: Arc<Core>, input: ReadLine, output: Box<dyn Write + Send>) -> Self {
        let max_calls = core.config.max_calls;
        Self {
            same: Same::new(core.config.same_min, core.config.delta, core.config.output_files.clone()),
            core,
            state: Mutex::new(State { free_threads: 1, ..State::default() }),
            turn: Condvar::new(),
            threads: Mutex::new(Vec::new()),
            input: Mutex::new(input),
            output: Mutex::new(output),
            guesser: Mutex::new(Guesser::default()),
            cwd: None,
            max_calls,
        }
    }

    /// A call's folder against this client's: none means the client's own,
    /// and a relative one is taken from it.
    fn default_cwd(&self, cwd: &mut Option<String>) {
        let Some(own) = &self.cwd else { return };
        *cwd = Some(match cwd.take() {
            None => own.clone(),
            // `/d/x` and `C:x` are left as given: only a plain relative folder is joined.
            Some(dir) if std::path::Path::new(&dir).has_root() || dir.get(1..2) == Some(":") => dir,
            Some(dir) => std::path::Path::new(own).join(dir).to_string_lossy().into_owned(),
        });
    }

    /// Sends one message, as a line of its own, marking this thread as having begun the reply before the write so a panic inside `send` is not answered again over a possibly partial line. @param message: the JSON-RPC message to write.
    fn send(&self, message: &Value) {
        REPLIED.set(true);
        let mut line = message.to_string();
        line.push('\n');
        let mut out = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        // A client that stopped reading also closes its input, which ends the server.
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts another thread that waits for the reader's turn; a failed
    /// spawn is logged and uncounted, never a panic under the state lock. @param state: the locked server state the new thread is counted in.
    fn spawn_follower(self: &Arc<Self>, state: &mut State) {
        state.free_threads += 1;
        let server = self.clone();
        match spawn_serve(move || server.serve()) {
            Ok(thread) => self.track(thread),
            Err(e) => {
                state.free_threads -= 1;
                trace(&format!("lajush: cannot start a serving thread: {e}"));
            }
        }
    }

    /// Keeps a thread's handle, pruning and joining the finished ones
    /// first (joined with the lock dropped), so the list cannot grow for
    /// the server's life.
    fn track(&self, thread: JoinHandle<()>) {
        let finished = {
            let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
            threads.push(thread);
            let mut finished = Vec::new();
            let mut i = 0;
            while i < threads.len() {
                if threads[i].is_finished() {
                    finished.push(threads.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            finished
        };
        for thread in finished {
            let _ = thread.join();
        }
    }

    /// Waits for every other thread; none starts once stdin has ended.
    fn join_threads(&self) {
        loop {
            let next = self.threads.lock().unwrap_or_else(PoisonError::into_inner).pop();
            match next {
                Some(thread) => {
                    let _ = thread.join();
                }
                None => return,
            }
        }
    }

    /// Serves on a thread of its own until the input ends, then waits
    /// for every serving thread: how a relay runs its first core in
    /// this process (see [`crate::relay`]). The input ending cancels
    /// running calls, exactly as stdin ending does for a core process.
    pub(crate) fn serve_in_thread(self: Arc<Self>) -> JoinHandle<()> {
        std::thread::spawn(move || {
            self.spawn_follower(&mut self.state());
            self.serve();
            self.join_threads();
        })
    }

    /// One serving thread: takes a call waiting for a thread if there is
    /// one, else waits for the reader's turn, reads one message, gives
    /// the turn away, and acts on the message itself.
    fn serve(self: &Arc<Self>) {
        let mut line = Vec::new();
        'serve: loop {
            let mut state = self.state();
            loop {
                if state.gone {
                    return;
                }
                if let Some((id, params, flag)) = state.work.pop_front() {
                    state.free_threads -= 1;
                    // Someone must go on reading while this thread runs the call.
                    if state.free_threads == 0 {
                        self.spawn_follower(&mut state);
                    }
                    drop(state);
                    self.run_calls(id, params, flag);
                    continue 'serve;
                }
                if !state.reading {
                    break;
                }
                state = self.turn.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            state.reading = true;
            drop(state);

            line.clear();
            let read = {
                let mut input = self.input.lock().unwrap_or_else(PoisonError::into_inner);
                (*input)(&mut line)
            };

            let mut state = self.state();
            state.reading = false;
            if matches!(read, Ok(0) | Err(_)) {
                state.gone = true;
                state.queue.clear();
                state.work.clear();
                for (_, flag) in &state.running {
                    flag.store(true, Ordering::Release);
                }
                self.turn.notify_all();
                return;
            }
            self.turn.notify_one();
            let message = classify_guarded(&line);
            match message {
                Message::Call(id, params) => {
                    if state.places >= self.max_calls {
                        if state.queue.len() >= self.max_calls.saturating_mul(QUEUE_PER_PLACE) + state.ending {
                            drop(state);
                            self.send(&error(&id, SERVER_ERROR, "too many calls waiting for a place; try again once some have finished"));
                            continue;
                        }
                        state.queue.push_back((id, params));
                        continue;
                    }
                    state.places += 1;
                    // Registered running under the lock, so a cancel read
                    // next cannot fall between the place and `begin`.
                    let flag = Arc::new(AtomicBool::new(false));
                    state.running.push((id.clone(), flag.clone()));
                    state.free_threads -= 1;
                    // Someone must go on reading while this thread runs the call.
                    if state.free_threads == 0 {
                        self.spawn_follower(&mut state);
                    }
                    drop(state);
                    self.run_calls(id, params, flag);
                }
                Message::Cancel(id) => {
                    if let Some(place) = state.work.iter().position(|(waiting, _, _)| *waiting == id) {
                        // Promoted but not started: drop it and its running
                        // entry, and give its place to a queued call.
                        let (_, _, flag) = state.work.remove(place).unwrap();
                        state.running.retain(|(_, running)| !Arc::ptr_eq(running, &flag));
                        state.places -= 1;
                        let spawns = self.promote(&mut state);
                        drop(state);
                        self.start_work_threads(spawns);
                    } else if let Some((_, flag)) = state.running.iter().find(|(running, _)| *running == id) {
                        flag.store(true, Ordering::Release);
                    } else {
                        state.queue.retain(|(queued, _)| *queued != id);
                    }
                }
                Message::Request(id, method, params) => {
                    drop(state);
                    REPLIED.set(false);
                    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.answer(id.clone(), &method, &params)));
                    if caught.is_err() && !REPLIED.get() {
                        self.send(&error(&id, SERVER_ERROR, "internal error: answering the request panicked"));
                    }
                }
                Message::Ignored => {}
                Message::Invalid(code, message) => {
                    drop(state);
                    self.send(&error(&Value::Null, code, &message));
                }
            }
        }
    }

    /// Runs a call, then calls queued meanwhile, in the place the first took; a panicking call is answered unless cancelled or already replied to. @param id: the first call's request id. @param params: the first call's `tools/call` params. @param flag: the first call's cancel flag.
    fn run_calls(self: &Arc<Self>, mut id: Value, mut params: Value, mut flag: Arc<AtomicBool>) {
        loop {
            REPLIED.set(false);
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.call(id.clone(), &params, &flag)));
            if caught.is_err() {
                self.end_present(&flag);
                if !REPLIED.get() && !flag.load(Ordering::Acquire) {
                    self.send(&error(&id, SERVER_ERROR, "internal error: the call panicked; the session continues"));
                }
            }
            let mut state = self.state();
            state.ending -= 1;
            match state.queue.pop_front() {
                Some((next_id, next_params)) => {
                    // Registered under the lock as it leaves the queue, so
                    // a cancel cannot fall between the two.
                    flag = Arc::new(AtomicBool::new(state.gone));
                    state.running.push((next_id.clone(), flag.clone()));
                    (id, params) = (next_id, next_params);
                }
                None => {
                    state.places -= 1;
                    state.free_threads += 1;
                    return;
                }
            }
        }
    }

    /// Takes up to `wanted` more places for a batch, as many as are free.
    fn take_places(&self, wanted: usize) -> usize {
        let mut state = self.state();
        let got = wanted.min(self.max_calls.saturating_sub(state.places));
        state.places += got;
        got
    }

    /// Gives back places a batch took; queued calls start in them at once,
    /// on a free thread woken for the work where one waits.
    fn give_places(self: &Arc<Self>, count: usize) {
        let spawns = {
            let mut state = self.state();
            state.places -= count;
            self.promote(&mut state)
        };
        self.start_work_threads(spawns);
    }

    /// Moves queued calls into free places as work for a free thread,
    /// deciding under the state lock how many new threads must start so
    /// no wakeup is lost: a thread is spawned only when no waiting free
    /// thread can take the work (the reader does not count, and work
    /// already waiting claims a thread each). Returns that count; the
    /// caller starts them with the lock dropped and wakes the waiters.
    fn promote(&self, state: &mut State) -> usize {
        let mut spawns = 0;
        while state.places < self.max_calls
            && let Some(call) = state.queue.pop_front()
        {
            state.places += 1;
            // Registered running as it is promoted, so a cancel cannot
            // fall between leaving the queue and starting.
            let flag = Arc::new(AtomicBool::new(false));
            state.running.push((call.0.clone(), flag.clone()));
            let waiting = state.free_threads.saturating_sub(usize::from(state.reading)).saturating_sub(state.work.len());
            if waiting == 0 {
                // Counted free now, so the next decision sees it coming;
                // it stops being free when it takes the work.
                state.free_threads += 1;
                spawns += 1;
            }
            state.work.push_back((call.0, call.1, flag));
        }
        if !state.work.is_empty() {
            self.turn.notify_all();
        }
        spawns
    }

    /// Starts the threads [`Server::promote`] decided on; each serves, so
    /// it takes waiting work first and then reads like any other thread; a failed spawn is logged and uncounted, and waiting work is taken by a serving thread when its call ends. @param spawns: how many serving threads to start.
    fn start_work_threads(self: &Arc<Self>, spawns: usize) {
        for _ in 0..spawns {
            let server = self.clone();
            match spawn_serve(move || server.serve()) {
                Ok(thread) => self.track(thread),
                Err(e) => {
                    self.state().free_threads -= 1;
                    trace(&format!("lajush: cannot start a serving thread: {e}"));
                }
            }
        }
    }

    /// Unregisters a call, answering whether it was cancelled: read under the state lock, where a cancel sets the flag, so that none can land in between.
    /// @param flag: the call's cancel flag, identifying its running entry.
    fn end(&self, flag: &Arc<AtomicBool>) -> bool {
        let mut state = self.state();
        state.running.retain(|(_, running)| !Arc::ptr_eq(running, flag));
        state.ending += 1;
        flag.load(Ordering::Acquire)
    }

    /// Like [`Server::end`], but `None` when the call is no longer registered (it already unregistered itself, whether or not its reply was then sent). @param flag: the call's cancel flag, identifying its running entry.
    fn end_present(&self, flag: &Arc<AtomicBool>) -> Option<bool> {
        let mut state = self.state();
        let mut place = None;
        for (i, (_, running)) in state.running.iter().enumerate() {
            if Arc::ptr_eq(running, flag) {
                place = Some(i);
                break;
            }
        }
        let place = place?;
        state.running.remove(place);
        state.ending += 1;
        Some(flag.load(Ordering::Acquire))
    }

    /// Runs one `tools/call` and sends its reply, unless it was cancelled. @param id: the request id the reply carries. @param params: the `tools/call` params naming the tool and its arguments. @param flag: the call's cancel flag.
    fn call(self: &Arc<Self>, id: Value, params: &Value, flag: &Arc<AtomicBool>) {
        let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
        #[cfg(test)]
        if name == "__panic" {
            panic!("test panic in a call");
        }
        if name != "run" && name != "run_batch" {
            if !self.end(flag) {
                self.send(&error(&id, INVALID_PARAMS, &format!("unknown tool: {name}")));
            }
            return;
        }
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(other) => {
                if !self.end(flag) {
                    self.send(&error(&id, INVALID_PARAMS, &format!("`arguments` must be an object, not {other}")));
                }
                return;
            }
        };
        if name == "run" { self.run(id, arguments, flag) } else { self.batch(id, arguments, flag) }
    }

    /// @param id: request id. @param arguments: tool arguments. @param flag: cancellation flag.
    fn run(&self, id: Value, arguments: Map<String, Value>, flag: &Arc<AtomicBool>) {
        let mut run = match RunArgs::parse(arguments) {
            Ok(run) => run,
            Err(message) => {
                if !self.end(flag) {
                    self.send(&reply(&id, tool_result(&message, true)));
                }
                return;
            }
        };
        self.default_cwd(&mut run.cwd);
        let hit = self.guesser.lock().unwrap_or_else(PoisonError::into_inner).see(run.cwd.as_deref(), &run.command);
        if let Some(hit) = hit {
            self.core.stats.guessed(hit, hit && self.core.cache.would_keep(&run.command, run.cwd.as_deref()));
        }
        let room = self.core.config.room();
        let outcome = self.core.run_command(&run.command, run.cwd.as_deref(), run.timeout, flag, room);
        let cancelled = self.end(flag);
        // A cancelled request gets no reply.
        if outcome.status != Status::Cancelled && !cancelled {
            let note = [self.same.note(&run.command, run.cwd.as_deref(), &outcome)];
            let mut outcome = [Some(outcome)];
            fit_reply(&mut outcome, &note, room, &self.core.config.output_files);
            let ([Some(outcome)], [note]) = (&outcome, &note) else { return };
            let (text, is_error) = render(outcome, note.as_ref(), false);
            self.core.stats.count(Some(outcome), note.as_ref(), text.len());
            self.send(&reply(&id, tool_result(&text, is_error)));
        }
    }

    /// Runs a `run_batch` call: its commands side by side in the places it can take, one reply for all. @param id: the request id the reply carries. @param arguments: the tool arguments naming the commands. @param flag: the call's cancel flag.
    fn batch(self: &Arc<Self>, id: Value, arguments: Map<String, Value>, flag: &Arc<AtomicBool>) {
        let mut batch = match BatchArgs::parse(arguments) {
            Ok(batch) => batch,
            Err(message) => {
                if !self.end(flag) {
                    self.send(&reply(&id, tool_result(&message, true)));
                }
                return;
            }
        };
        self.default_cwd(&mut batch.cwd);
        let start = Instant::now();
        let count = batch.commands.len();
        let room = room_for(self.core.config.room(), count);
        // This call's own place, and more while they are free.
        let extra = self.take_places(count.min(self.max_calls) - 1);
        let _places = PlacesGuard { server: self.clone(), count: extra };
        let slots = Mutex::new(vec![Slot::Waiting; count]);
        let changed = Condvar::new();
        let outcomes: Mutex<Vec<Option<Outcome>>> = Mutex::new((0..count).map(|_| None).collect());
        let run_slots = || {
            while let Some(i) = next_slot(&slots, &changed, &batch, flag) {
                let started = Instant::now();
                let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    #[cfg(test)]
                    if batch.commands[i] == "__panic" {
                        panic!("test panic in a batch slot");
                    }
                    self.core.run_command(&batch.commands[i], batch.cwd.as_deref(), batch.timeout, flag, room)
                })) {
                    Ok(outcome) => outcome,
                    Err(_) => Outcome {
                        stdout: String::new(),
                        stderr: String::new(),
                        stdout_file: None,
                        stderr_file: None,
                        status: Status::Error("the command panicked; the session continues".into()),
                        elapsed: started.elapsed(),
                        cached: false,
                        made: 0,
                    },
                };
                let done = if exited_zero(&outcome.status) { Slot::Ok } else { Slot::Failed };
                outcomes.lock().unwrap_or_else(PoisonError::into_inner)[i] = Some(outcome);
                slots.lock().unwrap_or_else(PoisonError::into_inner)[i] = done;
                changed.notify_all();
            }
        };
        /* @param scope: joins the workers for the extra places before those places are returned. */
        std::thread::scope(|scope| {
            for _ in 0..extra {
                scope.spawn(run_slots);
            }
            run_slots();
        });
        drop(_places);
        let cancelled = self.end(flag);
        let mut outcomes = outcomes.into_inner().unwrap_or_else(PoisonError::into_inner);
        let slots = slots.into_inner().unwrap_or_else(PoisonError::into_inner);
        // A cancelled request gets no reply.
        if cancelled {
            return;
        }
        let mut notes = Vec::with_capacity(count);
        for (command, outcome) in batch.commands.iter().zip(&outcomes) {
            notes.push(outcome.as_ref().and_then(|o| self.same.note(command, batch.cwd.as_deref(), o)));
        }
        fit_reply(&mut outcomes, &notes, room, &self.core.config.output_files);
        let (text, is_error) =
            render_batch(&batch.commands, &outcomes, &slots, &notes, start.elapsed().as_millis(), self.core.config.redact_secrets);
        for (outcome, note) in outcomes.iter().zip(&notes) {
            self.core.stats.count(outcome.as_ref(), note.as_ref(), 0);
        }
        self.core.stats.sent.fetch_add(text.len() as u64, Ordering::Relaxed);
        self.send(&reply(&id, tool_result(&text, is_error)));
    }

    /// Answers a request other than `tools/call`. @param id: the request id the reply carries. @param method: the JSON-RPC method name. @param params: the request params.
    fn answer(&self, id: Value, method: &str, params: &Value) {
        #[cfg(test)]
        if method == "__panic" {
            panic!("test panic in answer");
        }
        let meta = json!({"anthropic/alwaysLoad": true, "anthropic/maxResultSizeChars": LONGEST_ANSWER});
        let result = match method {
            "initialize" => {
                trace(&format!("lajush: [{}ms] answering initialize", stamp_ms()));
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
                let version = if PROTOCOL_VERSIONS.contains(&asked) { asked } else { PROTOCOL_VERSIONS[PROTOCOL_VERSIONS.len() - 1] };
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "lajush", "version": env!("CARGO_PKG_VERSION")}
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({"tools": [
                {"name": "run", "description": DESCRIPTION, "inputSchema": input_schema(), "_meta": meta},
                {"name": "run_batch", "description": BATCH_DESCRIPTION, "inputSchema": batch_schema(), "_meta": meta}
            ]}),
            _ => return self.send(&error(&id, METHOD_NOT_FOUND, &format!("method not found: {method}"))),
        };
        self.send(&reply(&id, result));
    }
}

/// Starts a serving thread, reporting failure instead of panicking. @param run: the serving loop the new thread runs.
fn spawn_serve(run: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    spawn_serve_stack(run, None)
}

/// [`spawn_serve`] with a chosen stack size, so tests can force failure. @param run: the serving loop the new thread runs. @param stack: stack size in bytes, or `None` for the default.
fn spawn_serve_stack(run: impl FnOnce() + Send + 'static, stack: Option<usize>) -> io::Result<JoinHandle<()>> {
    let mut builder = std::thread::Builder::new().name("lajush-serve".into());
    if let Some(stack) = stack {
        builder = builder.stack_size(stack);
    }
    builder.spawn(run)
}

/// Extra batch places held until dropped, so a panic in the batch returns them on the unwind path as well as the normal one.
struct PlacesGuard {
    server: Arc<Server>,
    count: usize,
}

impl Drop for PlacesGuard {
    fn drop(&mut self) {
        self.server.give_places(self.count);
    }
}

/// Reads one line as a JSON-RPC message, a panic becoming an error message instead of a dead reader. @param line: the raw line read from the client.
fn classify_guarded(line: &[u8]) -> Message {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| classify(line))) {
        Ok(message) => message,
        Err(_) => Message::Invalid(SERVER_ERROR, "internal error: reading the message panicked".into()),
    }
}

/// Reads one line as a JSON-RPC message. @param line: the raw line read from the client.
fn classify(line: &[u8]) -> Message {
    #[cfg(test)]
    if line.trim_ascii() == b"__panic" {
        panic!("test panic in classify");
    }
    let text = line.trim_ascii();
    if text.is_empty() {
        return Message::Ignored;
    }
    let message: Value = match serde_json::from_slice(text) {
        Ok(m) => m,
        Err(e) => return Message::Invalid(PARSE_ERROR, format!("not JSON: {e}")),
    };
    let Value::Object(fields) = message else {
        return Message::Invalid(INVALID_REQUEST, "a message must be a JSON object".into());
    };
    let Some(method) = fields.get("method").and_then(Value::as_str) else {
        // A response to a request of ours; this server sends none.
        return Message::Ignored;
    };
    let params = fields.get("params").cloned().unwrap_or(Value::Null);
    match (fields.get("id"), method) {
        (None, "notifications/cancelled") => match params.get("requestId") {
            Some(id) => Message::Cancel(id.clone()),
            None => Message::Ignored,
        },
        (None, _) => Message::Ignored,
        (Some(id), "tools/call") => Message::Call(id.clone(), params),
        (Some(id), _) => Message::Request(id.clone(), method.to_owned(), params),
    }
}

fn reply(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Milliseconds since the Unix epoch, for the stderr tracing that names
/// where a request stalls: wall-clock time, so it lines up with the CI
/// log around it.
pub(crate) fn stamp_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

/// One tracing line on stderr that never panics: `eprintln!` panics when
/// the write fails (std `print_to`, `library/std/src/io/stdio.rs`), and a
/// client may close the server's stderr — see
/// `a_closed_stderr_does_not_stop_the_server_cleaning_up` in tests/mcp.rs.
/// A failed trace is dropped, never turned into a dead serving thread.
pub(crate) fn trace(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{line}");
}

fn tool_result(text: &str, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

/// Writes one message as one line.
fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": {"type": "string", "description": "Bash command line."},
            "cwd": {"type": "string", "description": "Working directory (default: server's)."},
            "timeout_ms": timeout_schema("the command")
        },
        "required": ["command"],
        "additionalProperties": false
    })
}

fn batch_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "commands": {
                "type": "array",
                "items": {"type": "string"},
                "minItems": 1,
                "description": "Bash command lines, run side by side in fresh shells."
            },
            "cwd": {"type": "string", "description": "Working directory for every command (default: server's)."},
            "timeout_ms": timeout_schema("each command"),
            "fail_fast": {
                "type": "boolean",
                "description": "Do not start waiting commands once one fails. Default: false."
            },
            "after": {
                "type": "array",
                "items": {"type": "array", "items": {"type": "integer", "minimum": 1}},
                "description": "For each command, numbers of earlier commands it waits for; skipped if one did not exit 0."
            }
        },
        "required": ["commands"],
        "additionalProperties": false
    })
}

/// The `timeout_ms` argument of a tool that stops `what`.
/// @param what: the work the timeout stops.
fn timeout_schema(what: &str) -> Value {
    let default_ms = Config::default().timeout.get().as_millis();
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": MAX_TIMEOUT.as_millis() as u64,
        "description": format!(
            "Stop {what} and its children after this many ms (default: LAJUSH_TIMEOUT_MS, else {default_ms})."
        )
    })
}

/// The arguments of one `run` call, checked.
#[derive(Debug, PartialEq)]
struct RunArgs {
    command: String,
    cwd: Option<String>,
    timeout: Option<CallTimeout>,
}

impl RunArgs {
    /// Checks the arguments; the error names the argument at fault. A null
    /// value counts as absent, as some clients send one for an unset field.
    fn parse(arguments: Map<String, Value>) -> Result<Self, String> {
        known(&arguments, &["command", "cwd", "timeout_ms"], "command, cwd and timeout_ms")?;
        let command = text(&arguments, "command")?.ok_or("missing argument `command`")?;
        Ok(Self { command, cwd: text(&arguments, "cwd")?, timeout: timeout(&arguments)? })
    }
}

/// The arguments of one `run_batch` call, checked. Shared with the
/// `run_batch` command line ([`crate::cli`]), so both check the same way
/// and schedule the same way.
#[derive(Debug, PartialEq)]
pub(crate) struct BatchArgs {
    pub(crate) commands: Vec<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) timeout: Option<CallTimeout>,
    pub(crate) fail_fast: bool,
    /// For each command, the earlier ones (0-based) it waits for; may be
    /// shorter than `commands`.
    pub(crate) after: Vec<Vec<usize>>,
}

impl BatchArgs {
    /// Checks the arguments as [`RunArgs::parse`] does.
    fn parse(arguments: Map<String, Value>) -> Result<Self, String> {
        known(&arguments, &["commands", "cwd", "timeout_ms", "fail_fast", "after"], "commands, cwd, timeout_ms, fail_fast and after")?;
        let commands: Vec<String> = match arguments.get("commands") {
            None | Some(Value::Null) => return Err("missing argument `commands`".into()),
            Some(Value::Array(items)) if items.is_empty() => return Err("`commands` must hold at least one command".into()),
            Some(Value::Array(items)) => items
                .iter()
                .enumerate()
                .map(|(i, item)| match item {
                    Value::String(s) => Ok(s.clone()),
                    other => Err(format!("`commands` must be a list of strings; item {} is {other}", i + 1)),
                })
                .collect::<Result<_, _>>()?,
            Some(other) => return Err(format!("`commands` must be a list of strings, not {other}")),
        };
        let fail_fast = match arguments.get("fail_fast") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => return Err(format!("`fail_fast` must be true or false, not {other}")),
        };
        let after = after(arguments.get("after"), commands.len())?;
        Ok(Self { commands, cwd: text(&arguments, "cwd")?, timeout: timeout(&arguments)?, fail_fast, after })
    }
}

/// `after` checked: for each command, the earlier commands it waits for,
/// as 0-based indexes. The numbers in `lists` are 1-based, one list per
/// command in turn; `lists` may be shorter than `commands`. Shared by the
/// MCP tool and the `run_batch` command line, so both check the same way.
pub(crate) fn check_after(lists: Vec<Vec<usize>>, count: usize) -> Result<Vec<Vec<usize>>, String> {
    if lists.len() > count {
        return Err(format!("`after` has {} entries for {count} commands", lists.len()));
    }
    let mut all = Vec::with_capacity(lists.len());
    for (i, waits) in lists.into_iter().enumerate() {
        let mut checked = Vec::with_capacity(waits.len());
        for n in waits {
            if (1..=i).contains(&n) {
                checked.push(n - 1);
            } else {
                return Err(format!("`after` entry {} may name only earlier commands (1 to {i}), not {n}", i + 1));
            }
        }
        all.push(checked);
    }
    Ok(all)
}

/// The `after` argument of a `run_batch` call, checked.
fn after(value: Option<&Value>, count: usize) -> Result<Vec<Vec<usize>>, String> {
    let lists = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(lists)) if lists.len() <= count => lists,
        Some(Value::Array(lists)) => return Err(format!("`after` has {} entries for {count} commands", lists.len())),
        Some(other) => return Err(format!("`after` must be a list of lists of command numbers, not {other}")),
    };
    let mut all = Vec::with_capacity(lists.len());
    for (i, list) in lists.iter().enumerate() {
        let Value::Array(numbers) = list else {
            return Err(format!("`after` entry {} must be a list of command numbers, not {list}", i + 1));
        };
        let mut waits = Vec::with_capacity(numbers.len());
        for n in numbers {
            match n.as_u64().and_then(|n| usize::try_from(n).ok()) {
                Some(n) => waits.push(n),
                _ => return Err(format!("`after` entry {} may name only earlier commands (1 to {i}), not {n}", i + 1)),
            }
        }
        all.push(waits);
    }
    check_after(all, count)
}

/// Arguments of a client's own shell tool that agents send out of habit:
/// taken and ignored, as refusing them only costs the agent another call.
/// `run_in_background` needs nothing: a client moves a long call to the
/// background itself.
const IGNORED: &[&str] = &["run_in_background", "description"];

/// An error naming the first argument not in `names` (or [`IGNORED`]).
fn known(arguments: &Map<String, Value>, names: &[&str], listed: &str) -> Result<(), String> {
    match arguments.keys().find(|k| !names.contains(&k.as_str()) && !IGNORED.contains(&k.as_str())) {
        Some(key) => Err(format!("unknown argument `{key}`; the arguments are {listed}")),
        None => Ok(()),
    }
}

/// The string argument `key`, if given.
fn text(arguments: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(format!("`{key}` must be a string, not {other}")),
    }
}

/// The `timeout_ms` argument, if given.
fn timeout(arguments: &Map<String, Value>) -> Result<Option<CallTimeout>, String> {
    match arguments.get("timeout_ms") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let ms = value.as_u64().ok_or_else(|| format!("`timeout_ms` must be a whole number of milliseconds, not {value}"))?;
            Ok(Some(CallTimeout::from_millis("timeout_ms", ms).map_err(|e| e.0)?))
        }
    }
}

/// @param outcome: the call's outcome; @param note: a same-output note.
/// @param batch: batch parts omit exit elapsed time; returns (text, error).
pub(crate) fn render(outcome: &Outcome, note: Option<&Note>, batch: bool) -> (String, bool) {
    // A prepend note (#54) stands above the cut output; any other note
    // stands in its place.
    let mut text = match note {
        Some(n) if n.prepend => format!("{}\n{}", n.text, outcome.stdout),
        Some(n) => n.text.clone(),
        None => outcome.stdout.clone(),
    };
    if note.is_none_or(|n| !n.covers_stderr) && !outcome.stderr.is_empty() {
        end_line(&mut text);
        text.push_str("[stderr]\n");
        text.push_str(&outcome.stderr);
    }
    end_line(&mut text);
    let ms = outcome.elapsed.as_millis();
    let (status, error) = match &outcome.status {
        Status::Done { exit } if batch => (format!("[exit {exit}{}]", if outcome.cached { " · cached" } else { "" }), false),
        Status::Done { exit } => (format!("[exit {exit} · {ms} ms{}]", if outcome.cached { " · cached" } else { "" }), false),
        Status::Background { exit } if batch => (format!("[exit {exit} · background work still running]"), false),
        Status::Background { exit } => (format!("[exit {exit} · {ms} ms · background work still running]"), false),
        Status::Timeout => (format!("[timed out after {ms} ms]"), true),
        Status::Cancelled => (format!("[cancelled after {ms} ms]"), true),
        Status::WorkerDied => (format!("[the shell process died after {ms} ms]"), true),
        Status::Error(message) => (format!("[error: {message}]"), true),
    };
    text.push_str(&status);
    (text, error)
}

/// Whether a command ran to the end with status 0.
pub(crate) fn exited_zero(status: &Status) -> bool {
    matches!(status, Status::Done { exit: 0 } | Status::Background { exit: 0 })
}

/// Where one command of a batch is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slot {
    Waiting,
    Running,
    /// Exited 0.
    Ok,
    /// Ran and did not exit 0.
    Failed,
    /// Not run: after the command at this index (0-based) did not exit 0,
    /// or with none, once an earlier command failed under `fail_fast`.
    NotRun(Option<usize>),
}

/// The next command of `batch` to run: the first waiting one whose `after`
/// commands all exited 0. Commands that can no longer run are marked so on
/// the way. Waits while those ready are still running; `None` once none is
/// left or the batch is cancelled. Shared with the `run_batch` command
/// line ([`crate::cli`]), so both schedule the same way.
pub(crate) fn next_slot(slots: &Mutex<Vec<Slot>>, changed: &Condvar, batch: &BatchArgs, cancel: &AtomicBool) -> Option<usize> {
    let mut slots = slots.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let failed = slots.contains(&Slot::Failed);
        let mut chosen = None;
        let mut marked = false;
        for i in 0..slots.len() {
            if slots[i] != Slot::Waiting {
                continue;
            }
            if batch.fail_fast && failed {
                slots[i] = Slot::NotRun(None);
                marked = true;
                continue;
            }
            let after = batch.after.get(i).map_or(&[][..], Vec::as_slice);
            // `after` names only earlier commands, so a chain resolves in one pass.
            if let Some(&d) = after.iter().find(|&&d| matches!(slots[d], Slot::Failed | Slot::NotRun(_))) {
                slots[i] = Slot::NotRun(Some(d));
                marked = true;
                continue;
            }
            if chosen.is_none() && after.iter().all(|&d| slots[d] == Slot::Ok) {
                chosen = Some(i);
            }
        }
        if marked {
            changed.notify_all();
        }
        if let Some(i) = chosen {
            slots[i] = Slot::Running;
            return Some(i);
        }
        if !slots.contains(&Slot::Waiting) {
            return None;
        }
        // Woken when a command ends; the timeout lets a cancel be seen.
        slots = changed.wait_timeout(slots, Duration::from_millis(50)).unwrap_or_else(PoisonError::into_inner).0;
    }
}

/// @param commands: batch commands. @param outcomes: per-command outcomes. @param slots: per-command slots.
/// @param notes: per-command notes. @param ms: batch elapsed milliseconds. @param redact: redact command headers.
pub(crate) fn render_batch(
    commands: &[String],
    outcomes: &[Option<Outcome>],
    slots: &[Slot],
    notes: &[Option<Note>],
    ms: u128,
    redact: bool,
) -> (String, bool) {
    let mut text = String::new();
    let mut zero = 0;
    for (i, ((command, outcome), note)) in commands.iter().zip(outcomes).zip(notes).enumerate() {
        text.push_str(&format!("[{}] {}\n", i + 1, output::redact_text(&heading(command), redact)));
        match (outcome, slots.get(i)) {
            (Some(outcome), _) => {
                zero += usize::from(exited_zero(&outcome.status));
                text.push_str(&render(outcome, note.as_ref(), true).0);
            }
            (None, Some(Slot::NotRun(Some(d)))) => text.push_str(&format!("[not run: command {} did not exit 0]", d + 1)),
            (None, _) => text.push_str("[not run: an earlier command failed]"),
        }
        text.push('\n');
    }
    text.push_str(&format!("[batch: {} commands, {zero} exited 0 · {ms} ms]", commands.len()));
    (text, zero == 0)
}

/// What names a command in a batch's reply: its first line, up to a length that tells it from the others. @param command: the command.
fn heading(command: &str) -> String {
    let line = command.trim().lines().next().unwrap_or_default();
    let short: String = line.chars().take(HEADING).collect();
    if short.len() < command.trim().len() { format!("{short}…") } else { short }
}

/// Most characters of a command in a batch's reply: the caller has the command.
const HEADING: usize = 100;

fn end_line(text: &mut String) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_guess_is_the_call_that_followed_last_time() {
        let mut g = Guesser::default();
        let seen: Vec<Option<bool>> = ["a", "b", "a", "b", "a", "c"].iter().map(|c| g.see(None, c)).collect();
        assert_eq!(seen, [None, None, None, Some(true), Some(true), Some(false)]);
        // The same command in another folder is another call.
        assert_eq!(g.see(Some("d"), "a"), None);
        assert_eq!(g.see(None, "c"), None);
    }

    fn outcome(stdout: &str, stderr: &str, status: Status) -> Outcome {
        Outcome {
            stdout: stdout.into(),
            stderr: stderr.into(),
            stdout_file: None,
            stderr_file: None,
            status,
            elapsed: Duration::from_millis(7),
            cached: false,
            made: (stdout.len() + stderr.len()) as u64,
        }
    }

    #[test]
    fn every_status_renders() {
        for (o, expected) in [
            (outcome("a\n", "", Status::Done { exit: 0 }), ("a\n[exit 0 · 7 ms]", false)),
            (outcome("a", "b", Status::Done { exit: 1 }), ("a\n[stderr]\nb\n[exit 1 · 7 ms]", false)),
            (outcome("", "b\n", Status::Done { exit: 2 }), ("[stderr]\nb\n[exit 2 · 7 ms]", false)),
            (outcome("", "", Status::Background { exit: 0 }), ("[exit 0 · 7 ms · background work still running]", false)),
            (outcome("a\n", "", Status::Timeout), ("a\n[timed out after 7 ms]", true)),
            (outcome("", "", Status::Cancelled), ("[cancelled after 7 ms]", true)),
            (outcome("", "", Status::WorkerDied), ("[the shell process died after 7 ms]", true)),
            (outcome("", "", Status::Error("no".into())), ("[error: no]", true)),
        ] {
            let (text, error) = render(&o, None, false);
            assert_eq!((text.as_str(), error), expected, "{o:?}");
        }
    }

    #[test]
    fn a_batch_keeps_every_part_and_status() {
        let outcomes = [Some(outcome("x\n", "", Status::Done { exit: 0 })), None];
        let notes = [None, None];
        let (text, error) = render_batch(&["a".into(), "b".into()], &outcomes, &[Slot::Ok, Slot::Ok], &notes, 9, true);
        assert!(!error);
        let want = "[1] a\nx\n[exit 0]\n[2] b\n[not run: an earlier command failed]\n\
                    [batch: 2 commands, 1 exited 0 · 9 ms]";
        assert_eq!(text, want);
        let outcomes = [Some(outcome("x\n", "", Status::Done { exit: 0 }))];
        let notes = [None];
        let (text, _) = render_batch(&["API_KEY=Abc123456789xyz env".into()], &outcomes, &[Slot::Ok], &notes, 9, true);
        assert!(text.starts_with("[1] API_KEY=[redacted] env\n"), "{text}");
        let (text, _) = render_batch(&["API_KEY=Abc123456789xyz env".into()], &outcomes, &[Slot::Ok], &notes, 9, false);
        assert!(text.starts_with("[1] API_KEY=Abc123456789xyz env\n"), "{text}");
    }

    fn args(value: Value) -> Result<RunArgs, String> {
        let Value::Object(map) = value else { panic!("not an object") };
        RunArgs::parse(map)
    }

    #[test]
    fn arguments_are_checked() {
        assert_eq!(
            args(json!({"command": "ls", "cwd": "C:/", "timeout_ms": 5})),
            Ok(RunArgs {
                command: "ls".into(),
                cwd: Some("C:/".into()),
                timeout: Some(CallTimeout::from_millis("timeout_ms", 5).unwrap())
            })
        );
        assert_eq!(
            args(json!({"command": "ls", "cwd": null, "timeout_ms": null})),
            Ok(RunArgs { command: "ls".into(), cwd: None, timeout: None })
        );
        for (bad, field) in [
            (json!({}), "command"),
            (json!({"command": null}), "command"),
            (json!({"command": 1}), "command"),
            (json!({"command": "ls", "cwd": 1}), "cwd"),
            (json!({"command": "ls", "timeout_ms": -1}), "timeout_ms"),
            (json!({"command": "ls", "timeout_ms": 1.5}), "timeout_ms"),
            (json!({"command": "ls", "timeout_ms": 0}), "timeout_ms"),
            (json!({"command": "ls", "extra": 0}), "extra"),
        ] {
            let err = args(bad.clone()).unwrap_err();
            assert!(err.contains(field), "{bad}: {err}");
        }
    }

    #[test]
    fn the_schema_maximum_is_the_timeout_limit() {
        assert_eq!(input_schema()["properties"]["timeout_ms"]["maximum"], json!(MAX_TIMEOUT.as_millis() as u64));
    }

    #[test]
    fn after_entries_may_name_only_earlier_commands() {
        assert_eq!(check_after(vec![vec![], vec![1], vec![1, 2]], 3).unwrap(), vec![vec![], vec![0], vec![0, 1]]);
        assert_eq!(check_after(vec![Vec::<usize>::new()], 3).unwrap(), vec![Vec::<usize>::new()]);
        assert!(check_after(vec![vec![], vec![], vec![]], 2).unwrap_err().contains("has 3 entries for 2 commands"));
        assert!(check_after(vec![vec![1]], 2).unwrap_err().contains("entry 1 may name only earlier commands (1 to 0), not 1"));
        assert!(check_after(vec![vec![], vec![2]], 2).unwrap_err().contains("entry 2 may name only earlier commands (1 to 1), not 2"));
        assert!(check_after(vec![vec![], vec![0]], 2).unwrap_err().contains("not 0"));
    }

    #[test]
    /// Idle sessions are capped: extras are shut down instead of pooled, so the pool cannot grow to peak concurrency and stay there for the process's life.
    fn the_idle_session_pool_is_capped_at_four() {
        let core = Core::cold(Config::default());
        for _ in 0..7 {
            core.give_session(CoreSession::cold(Config::default()));
            assert!(core.idle.lock().unwrap().len() <= 4, "idle pool past the cap");
        }
        assert_eq!(core.idle.lock().unwrap().len(), 4);
    }

    /// Finished thread handles are pruned (and joined) when a new thread is tracked, instead of the list growing for the server's life.
    #[test]
    fn finished_thread_handles_are_pruned() {
        let core = Arc::new(Core::cold(Config::default()));
        let input: ReadLine = Box::new(empty_input);
        let server = Server::new(core, input, Box::new(Vec::new()));
        for _ in 0..20 {
            let thread = std::thread::spawn(|| {});
            while !thread.is_finished() {
                std::thread::yield_now();
            }
            server.track(thread);
            assert!(server.threads.lock().unwrap().len() <= 1, "finished handles kept: {}", server.threads.lock().unwrap().len());
        }
    }

    #[test]
    fn messages_are_classified() {
        assert!(matches!(classify(br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#), Message::Call(..)));
        assert!(matches!(
            classify(br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"a"}}"#),
            Message::Cancel(Value::String(_))
        ));
        assert!(matches!(classify(br#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#), Message::Request(..)));
        assert!(matches!(classify(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#), Message::Ignored));
        assert!(matches!(classify(b"  \r\n"), Message::Ignored));
        assert!(matches!(classify(b"{nope"), Message::Invalid(PARSE_ERROR, _)));
        assert!(matches!(classify(b"[1]"), Message::Invalid(INVALID_REQUEST, _)));
    }

    /// A writer the test can read back.
    #[derive(Clone, Default)]
    struct SharedOut(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedOut {
        /// Appends to the shared buffer. @param buf: the bytes written.
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Input already at its end. @param _line: buffer left untouched.
    fn empty_input(_line: &mut Vec<u8>) -> io::Result<usize> {
        Ok(0)
    }

    /// Server over shared output. @param out: writer replies go to.
    fn test_server(out: SharedOut) -> Arc<Server> {
        let core = Arc::new(Core::cold(Config::default()));
        Arc::new(Server::new(core, Box::new(empty_input), Box::new(out)))
    }

    #[test]
    fn a_panicking_call_is_answered_and_capacity_returns() {
        let out = SharedOut::default();
        let server = test_server(out.clone());
        let flag = Arc::new(AtomicBool::new(false));
        {
            let mut state = server.state();
            state.places = 1;
            state.free_threads = 0;
            state.running.push((json!(7), flag.clone()));
        }
        server.run_calls(json!(7), json!({"name": "__panic", "arguments": {}}), flag);
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        assert!(text.contains("the call panicked"), "{text}");
        let state = server.state();
        assert_eq!((state.places, state.free_threads, state.running.len()), (0, 1, 0));
    }

    #[test]
    fn a_panicking_batch_slot_fails_and_places_return() {
        let out = SharedOut::default();
        let server = test_server(out.clone());
        let flag = Arc::new(AtomicBool::new(false));
        {
            let mut state = server.state();
            state.places = 1;
            state.running.push((json!(8), flag.clone()));
        }
        let Value::Object(args) = json!({"commands": ["__panic", "__panic"]}) else { panic!("object") };
        server.batch(json!(8), args, &flag);
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        assert_eq!(text.matches("the command panicked").count(), 2, "{text}");
        assert_eq!(server.state().places, 1, "batch places leaked");
    }

    #[test]
    fn a_failed_spawn_is_an_error_not_a_panic() {
        assert!(spawn_serve_stack(|| {}, Some(usize::MAX / 2)).is_err(), "spawn unexpectedly succeeded");
        assert!(spawn_serve(|| {}).is_ok());
    }

    #[test]
    fn a_panicking_classify_becomes_an_error_message() {
        assert!(matches!(classify_guarded(b"__panic"), Message::Invalid(SERVER_ERROR, _)));
    }

    #[test]
    fn batch_places_return_when_the_guard_unwinds() {
        let server = test_server(SharedOut::default());
        server.state().places = 2;
        let guard = PlacesGuard { server: server.clone(), count: 1 };
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = guard;
            panic!("test panic holding batch places");
        }));
        assert!(caught.is_err());
        assert_eq!(server.state().places, 1, "places leaked on unwind");
    }

    /// The client of a server with one place, busy with a call whose reply is out, sends as many calls as the server takes: none is refused.
    #[test]
    fn a_call_that_has_ended_does_not_cost_the_next_ones_a_place() {
        let out = SharedOut::default();
        let core = Arc::new(Core::cold(Config::default()));
        let mut left = 1 + QUEUE_PER_PLACE;
        /// Feeds one call after another, then end of input. @param line: the buffer each line is appended to.
        #[allow(unused_doc_comments)]
        let input: ReadLine = Box::new(move |line: &mut Vec<u8>| {
            if left == 0 {
                return Ok(0);
            }
            line.extend_from_slice(format!("{{\"jsonrpc\":\"2.0\",\"id\":{left},\"method\":\"tools/call\",\"params\":{{}}}}\n").as_bytes());
            left -= 1;
            Ok(line.len())
        });
        let mut server = Server::new(core, input, Box::new(out.clone()));
        server.max_calls = 1;
        let server = Arc::new(server);
        let flag = Arc::new(AtomicBool::new(false));
        {
            let mut state = server.state();
            state.places = 1;
            state.free_threads = 1;
            state.running.push((json!(0), flag.clone()));
        }
        assert!(!server.end(&flag));
        server.serve();
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        assert_eq!(text, "", "every call has room to wait");
    }

    #[test]
    fn a_panicking_request_does_not_stop_the_reader() {
        let out = SharedOut::default();
        let core = Arc::new(Core::cold(Config::default()));
        let mut lines = VecDeque::from([
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"__panic\"}\n".to_vec(),
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n".to_vec(),
        ]);
        /// Feeds the queued lines, then end of input. @param line: the buffer each line is appended to.
        #[allow(unused_doc_comments)]
        let input: ReadLine = Box::new(move |line: &mut Vec<u8>| match lines.pop_front() {
            Some(next) => {
                line.extend_from_slice(&next);
                Ok(next.len())
            }
            None => Ok(0),
        });
        let server = Arc::new(Server::new(core, input, Box::new(out.clone())));
        server.spawn_follower(&mut server.state());
        server.serve();
        server.join_threads();
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        assert!(text.contains("answering the request panicked"), "{text}");
        assert!(text.contains("\"id\":2"), "{text}");
    }
}
