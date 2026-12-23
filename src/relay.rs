//! `lajush mcp` with `LAJUSH_RELAY=on`: a relay between the client and a
//! core of its own that does the work. The first core runs in this
//! process when the program it would run is this process's own file
//! (a single-file install, a build from source, the pointer's binary
//! invoked directly): starting a second copy of the same program only
//! to answer `initialize` sat on every cold start. The shell a call
//! runs in is an engine in the core process itself, with no worker
//! process (see [`crate::core_shell`], including the accepted
//! hard-crash divergence). When
//! the first core would run a different file than this process (the
//! launcher relaying to the pointer's binary, a rollback), it stays
//! a child `lajush core`, so the version served is always the
//! pointer's, never the launcher's. A core moved to for an update is
//! always a child process of the new program, as before.
//!
//! The relay passes every line through unchanged. Once a later program waits
//! beside this one (where [`crate::update::staged`] leaves a checked
//! download), the next request that comes while no request waits for its
//! reply goes to a new core, run from a copy of that program: the copy is
//! never renamed, so it stays the new core's own program file and the
//! shell it runs is of its own release. In the versioned layout
//! the wait is for the pointer to move instead (see [`new_update`]), and the
//! new core runs from the versioned binary directly: it is never replaced
//! in place, so no copy is needed. The new core is first
//! told what the client said when it started (`initialize`, whose reply the
//! relay keeps, and `notifications/initialized`). Earlier cores stay, idle,
//! so the files their replies named stay readable and work they left
//! running goes on — at most two of them beside the current core: moving
//! to a further update ends and waits for the oldest (FIFO), and that
//! oldest core's background work ends with it, instead of every update
//! leaving one more core process alive until the relay ends. An old core
//! that dies on its own is reaped on the next request or move, not left a
//! zombie until the relay ends. A core that does not answer
//! `initialize` within `LAJUSH_READY_MS` is passed over and the running one
//! stays. An update that waits already when the relay starts (another
//! session's program kept it from its place) is moved to on `initialize`,
//! the new core's answer going to the client.
//!
//! Every core is in a job that ends it with the relay. When the client's
//! input ends, the relay ends the cores' input, waits for them, removes the
//! copies and ends with the status of the core it last used.
//!
//! Nothing that only housekeeping needs sits on the cold path: removing
//! stale copies, sweeping kept output files and hashing the current
//! program (the baseline an update candidate is compared against) run
//! on a delayed background thread, so `initialize` and the first call
//! never wait on a directory walk or on reading and hashing a ~26 MB
//! binary. A candidate update that appears before the baseline hash
//! lands is still decided correctly: its own bytes are hashed then,
//! and a move to identical bytes is at worst not skipped.

use crate::config::Config;
use crate::job::Job;
use serde_json::Value;
use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

/// What comes between a program's stem and the relay's process id in the
/// name of a copy a core runs from: `lajush.core-1234-1.exe` (no `.exe` on Unix).
const COPY: &str = ".core-";

/// Old cores kept beside the current one; past this the oldest is ended.
const OLD_CORES_CAP: usize = 2;

/// How long housekeeping (stale copies, the kept-output sweep, the
/// baseline hash) waits after start, so it cannot compete with
/// `initialize` and the first call for the machine.
const HOUSEKEEPING_DELAY: Duration = Duration::from_millis(250);

/// One core: a child `lajush core`.
struct Core {
    /// Its number, never reused: cores are named by this, not by their
    /// place in the list, so ending an old core moves no other core.
    id: usize,
    process: Child,
    input: ChildStdin,
    /// The copy of a program it runs from, removed once it has ended.
    copy: Option<PathBuf>,
    output: JoinHandle<()>,
    /// The detached programs that were here before it (see [`crate::orphans`]): what comes later is what it leaves.
    beside: Vec<u32>,
}

/// The first core in this process: the MCP server on threads of its
/// own, fed lines by the relay and answering through [`LocalOutput`].
/// Its shell engines run in this process; the programs they start
/// are contained per engine and end with this process.
struct LocalCore {
    input: Option<Sender<Vec<u8>>>,
    core: Arc<crate::mcp::Core>,
    /// Sent by the monitor thread once the serving threads have ended.
    done: Receiver<()>,
    /// Set when the relay ends this core on purpose, so the monitor
    /// does not read its ending as a death.
    ending: Arc<AtomicBool>,
}

impl LocalCore {
    /// Starts the first core on threads of this process. @param config: the settings. @param shared: what the relay's threads share.
    fn start(config: Config, shared: &Shared) -> Self {
        let (tx, rx) = channel::<Vec<u8>>();
        let input: crate::mcp::ReadLine = Box::new(move |line: &mut Vec<u8>| match rx.recv() {
            Ok(message) => {
                line.extend_from_slice(&message);
                Ok(message.len())
            }
            // The relay closed the input: the server's input has ended.
            Err(_) => Ok(0),
        });
        let core = Arc::new(crate::mcp::Core::new(config));
        let output = Box::new(LocalOutput { shared: shared.clone(), line: Vec::new() });
        let server = Arc::new(crate::mcp::Server::new(core.clone(), input, output));
        let serving = server.serve_in_thread();
        let ending = Arc::new(AtomicBool::new(false));
        let (done_tx, done) = channel();
        let (monitor_ending, monitor_shared) = (ending.clone(), shared.clone());
        std::thread::spawn(move || {
            let _ = serving.join();
            // A serving thread that ends while this core is current
            // and the relay is not ending is the in-process form of a
            // core process dying: the relay ends, as it does then,
            // instead of hanging with nobody answering. An old local
            // core ending on its own is left, as an old child core is.
            if !monitor_ending.load(Ordering::Acquire) {
                let state = lock(&monitor_shared);
                if state.current == Some(0) && !state.ending {
                    eprintln!("lajush: the core ended");
                    crate::orphans::end();
                    std::process::exit(1);
                }
            }
            let _ = done_tx.send(());
        });
        Self { input: Some(tx), core, done, ending }
    }

    /// Ends this core: its input closes (running calls are cancelled,
    /// as a core process's are when its input ends), the serving
    /// threads are waited for, idle sessions are shut down with their
    /// background work, and the counts line is written, as a core
    /// process writes it when it ends.
    fn end(mut self) {
        self.ending.store(true, Ordering::Release);
        drop(self.input.take());
        let _ = self.done.recv();
        self.core.shutdown_idle();
        let _ = writeln!(io::stderr(), "lajush: {}", self.core.stats_line());
    }
}

/// Where an in-process core's replies go: whole lines to the client,
/// each leaving `pending` in the same step, as a child core's output
/// thread passes its lines on.
struct LocalOutput {
    shared: Shared,
    line: Vec<u8>,
}

impl Write for LocalOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.line.extend_from_slice(bytes);
        while let Some(at) = self.line.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.line.drain(..=at).collect();
            let message: Value = serde_json::from_slice(&line).unwrap_or(Value::Null);
            let reply = message.get("id").filter(|_| message.get("method").is_none()).map(Value::to_string);
            let mut state = lock(&self.shared);
            if let Some(id) = reply {
                state.pending.remove(&id);
            }
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(&line).and_then(|()| stdout.flush());
            drop(state);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What the relay's threads share.
#[derive(Default)]
struct State {
    /// The ids of the client's requests that no core has answered yet.
    pending: HashSet<String>,
    /// The core the client's lines go to, by its number.
    current: Option<usize>,
    /// A new core's `initialize`: the core, the request's id and where its
    /// reply goes, instead of to the client.
    held: Option<(usize, String, Sender<Value>)>,
    /// Whether the client's input has ended, so the cores end too.
    ending: bool,
}

type Shared = Arc<Mutex<State>>;

fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the client said when it started, said again to a new core.
#[derive(Default)]
struct Start {
    /// The `initialize` request and its id.
    initialize: Option<(Vec<u8>, String)>,
    initialized: Option<Vec<u8>>,
}

/// The relay: its cores and what it knows of the client and the updates.
struct Relay {
    /// This program: what the first core runs unless an update waits.
    program: PathBuf,
    /// The job child cores end with; made only when a child core is
    /// first needed, so an in-process first core pays nothing for it.
    job: Option<Job>,
    shared: Shared,
    /// How long a new core may take to answer `initialize`.
    ready: Duration,
    /// The first core, when it runs in this process (core number 0).
    local: Option<LocalCore>,
    cores: Vec<Core>,
    /// The next core's number.
    next_core: usize,
    /// The updates looked at already.
    known: Known,
    /// How many copies this relay has made; the next copy's number.
    made: usize,
    said: Start,
    /// The baseline hash of `program`, from the housekeeping thread
    /// when it lands; taken once.
    baseline: Option<Receiver<Option<String>>>,
}

/// Relays this process's stdin and stdout to a core of its own until stdin
/// ends; returns the status to end with.
pub fn main(config: &Config) -> i32 {
    let program = match crate::self_exe::current_program() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("lajush: cannot find this program: {e}");
            return 1;
        }
    };
    let shared = Shared::default();
    let ready = config.ready;
    let baseline = housekeeping(&program, config);
    // The first core runs here when it would run this process's own
    // file; from the launcher it would run the pointer's binary, a
    // different file whose version must be the one served, so that
    // core stays a child process.
    let own_file = crate::self_exe::path().is_ok_and(|own| own == program || crate::layout::same_file(&own, &program));
    let mut relay = Relay {
        program,
        job: None,
        shared,
        ready,
        local: None,
        cores: Vec::new(),
        next_core: 1,
        known: Known::default(),
        made: 0,
        said: Start::default(),
        baseline: Some(baseline),
    };
    if own_file {
        relay.local = Some(LocalCore::start(config.clone(), &relay.shared));
        lock(&relay.shared).current = Some(0);
    } else {
        if let Err(e) = relay.ensure_job() {
            eprintln!("lajush: cannot make a job for the core: {e}");
            return 1;
        }
        let job = relay.job.as_ref().expect("the job was just made");
        match start(&relay.program, None, 0, job, &relay.shared) {
            Ok(core) => {
                relay.cores.push(core);
                lock(&relay.shared).current = Some(0);
            }
            Err(e) => {
                eprintln!("lajush: cannot start a core: {e}");
                return 1;
            }
        }
    }
    let mut stdin = io::stdin().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(stdin.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            break;
        }
        if !line.ends_with(b"\n") {
            line.push(b'\n');
        }
        relay.pass(&line);
    }
    relay.end()
}

/// The delayed housekeeping thread: stale copies beside `program`, the kept-output sweep, and the baseline hash of `program` (sent back for [`Known::baseline`]). Detached on purpose: a relay that ends before the delay leaves all three to the next relay, and ending never waits on them.
/// @param program: the program this process runs. @param config: where kept output is.
fn housekeeping(program: &Path, config: &Config) -> Receiver<Option<String>> {
    let (tx, rx) = channel();
    let program = program.to_path_buf();
    let files = config.output_files.clone();
    std::thread::spawn(move || {
        std::thread::sleep(HOUSEKEEPING_DELAY);
        remove_stale_copies(&program);
        crate::output::sweep(&files);
        let hash = crate::update::sha256_file(&program).ok();
        let _ = tx.send(hash);
    });
    rx
}

impl Relay {
    /// Takes the baseline hash if the housekeeping thread has sent it.
    fn check_baseline(&mut self) {
        if let Some(rx) = &self.baseline
            && let Ok(hash) = rx.try_recv()
        {
            self.known.baseline = hash;
            self.baseline = None;
        }
    }

    /// Makes the child cores' job if it does not exist yet.
    fn ensure_job(&mut self) -> io::Result<()> {
        if self.job.is_none() {
            self.job = Some(Job::new()?);
        }
        Ok(())
    }

    /// Passes one line of the client's to the current core, after moving to
    /// a new update if the line is a request and no request waits.
    fn pass(&mut self, line: &[u8]) {
        self.reap_dead_old_cores();
        let message: Value = serde_json::from_slice(line).unwrap_or(Value::Null);
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id").filter(|_| method.is_some()).map(Value::to_string);
        match (method, &id) {
            (Some("initialize"), Some(id)) => self.said.initialize = Some((line.to_vec(), id.clone())),
            (Some("notifications/initialized"), _) => self.said.initialized = Some(line.to_vec()),
            // A cancelled request may get no reply.
            (Some("notifications/cancelled"), _) => {
                if let Some(cancelled) = message.get("params").and_then(|p| p.get("requestId")) {
                    lock(&self.shared).pending.remove(&cancelled.to_string());
                }
            }
            _ => {}
        }
        self.check_baseline();
        let idle = id.is_some() && lock(&self.shared).pending.is_empty();
        // A core moved to on `initialize` has answered it already, to the client.
        if idle
            && let Some(greeting) = self.move_to_update()
            && method == Some("initialize")
        {
            let _state = lock(&self.shared);
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout, "{greeting}").and_then(|()| stdout.flush());
            return;
        }
        let mut state = lock(&self.shared);
        if let Some(id) = id {
            state.pending.insert(id);
        }
        let Some(current) = state.current else { return };
        drop(state);
        if current == 0
            && let Some(local) = &self.local
        {
            if let Some(input) = &local.input {
                let _ = input.send(line.to_vec());
            }
            return;
        }
        let Some(core) = self.cores.iter_mut().find(|core| core.id == current) else { return };
        let input = &mut core.input;
        // A core that has gone is seen to by its output's thread.
        let _ = input.write_all(line).and_then(|()| input.flush());
    }

    /// Moves to the update waiting beside the program, if there is one not
    /// looked at yet and the client has said `initialize`, which the new
    /// core answers; returns that answer. A core that cannot start or
    /// answer is left, with the update, and the running core stays.
    fn move_to_update(&mut self) -> Option<Value> {
        self.said.initialize.as_ref()?;
        // `new_update` records the move in `known` before the new core
        // has started; if the move then fails, the versioned-layout part
        // of that record is rolled back, or the relay would keep serving
        // the old core while believing it serves the new one, and the
        // update would never be retried. The single-file part is not
        // rolled back: the staged file was looked at, and it is offered
        // again only when it is rewritten (a new write time and length,
        // or new bytes).
        let before = self.known.clone();
        let update = new_update(&self.program, &mut self.known)?;
        match self.start_copy(&update) {
            Ok((core, greeting)) => {
                let current = core.id;
                self.cores.push(core);
                lock(&self.shared).current = Some(current);
                self.reap_dead_old_cores();
                self.end_oldest_past_cap();
                Some(greeting)
            }
            Err(e) => {
                // A blanket rollback re-offered one unchanged staged
                // file on every idle request: the relay said "cannot
                // move to" for it on `initialize` and again on the next
                // call, so one bad staged file was counted twice (three
                // messages for two staged files in
                // `a_relay_stays_when_an_update_does_not_answer`).
                // Only the versioned-layout latches are rolled back,
                // so a failed versioned move is still retried; the
                // single-file file stays looked-at.
                self.known.pointer_tag = before.pointer_tag;
                self.known.core_tag = before.core_tag;
                self.known.core_content = before.core_content;
                self.known.core_stat = before.core_stat;
                self.known.core_checked = before.core_checked;
                eprintln!("lajush: cannot move to {}: {e}", update.display());
                None
            }
        }
    }

    /// A new core run from a copy of `update`, told what the client said
    /// when it started, and its answer to `initialize`. In the versioned
    /// layout the new core runs from the versioned binary directly: the
    /// pointer only ever moves to a version that runs, and the binary is
    /// never replaced in place, so no copy is needed.
    fn start_copy(&mut self, update: &Path) -> io::Result<(Core, Value)> {
        self.ensure_job()?;
        self.made += 1;
        let place = self.next_core;
        self.next_core += 1;
        if crate::layout::root_for(update).is_some() {
            let job = self.job.as_ref().expect("the job was just made");
            let mut core = start(update, None, place, job, &self.shared)?;
            return match greet(&mut core, &self.said, place, &self.shared, self.ready) {
                Ok(greeting) => Ok((core, greeting)),
                Err(e) => {
                    lock(&self.shared).held = None;
                    let _ = core.process.kill();
                    let _ = core.process.wait();
                    join_output(core.output, self.ready);
                    Err(e)
                }
            };
        }
        let stem = self.program.file_stem().unwrap_or_default().to_string_lossy();
        let copy = self.program.with_file_name(format!("{stem}{COPY}{}-{}{}", std::process::id(), self.made, std::env::consts::EXE_SUFFIX));
        std::fs::copy(update, &copy)?;
        let job = self.job.as_ref().expect("the job was just made");
        let mut core = match start(&copy, Some(copy.clone()), place, job, &self.shared) {
            Ok(core) => core,
            Err(e) => {
                let _ = std::fs::remove_file(&copy);
                return Err(e);
            }
        };
        match greet(&mut core, &self.said, place, &self.shared, self.ready) {
            Ok(greeting) => Ok((core, greeting)),
            Err(e) => {
                lock(&self.shared).held = None;
                let _ = core.process.kill();
                let _ = core.process.wait();
                join_output(core.output, self.ready);
                let _ = std::fs::remove_file(&copy);
                Err(e)
            }
        }
    }

    /// Reaps old cores that have died on their own, so none sits a zombie
    /// (Unix) or a held handle (Windows) until the relay ends. The
    /// current core is left: its output thread ends the relay if it dies.
    /// Called on every request and move; the waits happen with no lock held.
    fn reap_dead_old_cores(&mut self) {
        let current = lock(&self.shared).current;
        let mut place = 0;
        while place < self.cores.len() {
            if Some(self.cores[place].id) == current {
                place += 1;
                continue;
            }
            match self.cores[place].process.try_wait() {
                Ok(Some(_)) => {
                    let core = self.cores.remove(place);
                    crate::orphans::end_since(&core.beside);
                    join_output(core.output, self.ready);
                    if let Some(copy) = core.copy {
                        let _ = std::fs::remove_file(copy);
                    }
                }
                Ok(None) => place += 1,
                Err(_) => {
                    // Its state cannot be read: settle it as ended.
                    let mut core = self.cores.remove(place);
                    let _ = core.process.kill();
                    let _ = core.process.wait();
                    crate::orphans::end_since(&core.beside);
                    join_output(core.output, self.ready);
                    if let Some(copy) = core.copy {
                        let _ = std::fs::remove_file(copy);
                    }
                }
            }
        }
    }

    /// Ends and waits for the oldest old cores past [`OLD_CORES_CAP`]
    /// (FIFO): their background work ends with them. The current core and
    /// the two newest old cores keep theirs, as before.
    fn end_oldest_past_cap(&mut self) {
        let current = lock(&self.shared).current;
        loop {
            // An in-process first core past its move counts as an old
            // core, and is the oldest of them.
            let local_old = self.local.is_some() && current != Some(0);
            let old = self.cores.iter().filter(|core| Some(core.id) != current).count() + usize::from(local_old);
            if old <= OLD_CORES_CAP {
                return;
            }
            if local_old {
                if let Some(local) = self.local.take() {
                    local.end();
                }
                continue;
            }
            let Some(place) = self.cores.iter().position(|core| Some(core.id) != current) else { return };
            let core = self.cores.remove(place);
            self.end_core(core);
        }
    }

    /// Ends one old core: its input closes, it is given the ready time to end by itself, then it is killed and waited for, what it left is ended, its output thread joined and its copy removed. No lock is held while waiting.
    /// @param core: the core.
    fn end_core(&self, core: Core) {
        let Core { mut process, input, copy, output, beside, .. } = core;
        drop(input);
        let until = Instant::now() + self.ready;
        loop {
            match process.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
                _ => {
                    let _ = process.kill();
                    let _ = process.wait();
                    break;
                }
            }
        }
        crate::orphans::end_since(&beside);
        join_output(output, self.ready);
        if let Some(copy) = copy {
            // A copy still held (a program a command started may run from
            // it) is removed by the next relay (remove_stale_copies).
            let _ = std::fs::remove_file(copy);
        }
    }

    /// Ends every core and removes the copies; returns the status of the
    /// core last used.
    fn end(self) -> i32 {
        let current = {
            let mut state = lock(&self.shared);
            state.ending = true;
            state.current
        };
        let (mut status, mut copies) = (1, Vec::new());
        for core in self.cores {
            let Core { id, mut process, input, copy, output, .. } = core;
            drop(input);
            let code = process.wait().ok().and_then(|s| s.code());
            join_output(output, self.ready);
            if Some(id) == current {
                status = code.unwrap_or(1);
            }
            copies.extend(copy);
        }
        // What the cores started ends with them; the copies are free once it has.
        if let Some(job) = &self.job {
            let _ = job.terminate(0);
        }
        let until = Instant::now() + self.ready;
        while self.job.as_ref().is_some_and(|job| job.active_processes().is_ok_and(|n| n > 0)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        // On Windows a program's file can stay open for a moment after its
        // last process ended (its image going away, a virus scanner reading
        // a new program): try again until the same deadline. A copy still
        // left is removed by the next relay (remove_stale_copies).
        for copy in copies {
            while std::fs::remove_file(&copy).is_err() && copy.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if let Some(local) = self.local {
            local.end();
            if current == Some(0) {
                status = 0;
            }
        }
        crate::orphans::end();
        status
    }
}

/// The updates a relay has looked at.
#[derive(Clone, Default)]
struct Known {
    /// By write time and length: a file seen so is not read again.
    /// (Single-file installs only; see [`new_update`].)
    seen: HashSet<(SystemTime, u64)>,
    /// By content (SHA-256): the same release downloaded again, or the
    /// program itself, starts no new core. (Single-file installs only.)
    contents: HashSet<String>,
    /// Whether the program's own content is in `contents` yet.
    program_read: bool,
    /// Versioned layout: the tag the pointer named the last time the
    /// relay looked. The versioned binary is re-read only when this
    /// changes, so an unchanged pointer costs a pointer read, not a
    /// full binary read and hash on every idle request.
    pointer_tag: Option<String>,
    /// Versioned layout: the tag of the version the current core runs,
    /// and that version's content hash. The relay moves whenever the
    /// pointer tag differs from this, including back to a version it
    /// served before (a rollback); the hash only skips a pointless move
    /// to a different tag with identical bytes.
    core_tag: Option<String>,
    core_content: Option<String>,
    /// Versioned layout: the current core version's binary stat
    /// (write time and length) when its content was last read, and
    /// when that read happened. Bytes changed under an unchanged
    /// tag (#25) are caught by the stat changing, and by a forced
    /// re-read at most once a minute when the stat was preserved.
    core_stat: Option<(SystemTime, u64)>,
    core_checked: Option<Instant>,
    /// Versioned layout: the tag last reported as not installed yet, so
    /// a version the pointer names before its binary appears is logged
    /// once, not on every idle request while it stays missing.
    missing_logged: Option<String>,
    /// The hash of the program the relay started from, once the
    /// housekeeping thread has read it (see [`housekeeping`]). Until
    /// it lands, `core_content`/`contents` may not know the starting
    /// bytes yet: a candidate is then moved to rather than skipped as
    /// identical, which is safe, and the first look never hashes.
    baseline: Option<String>,
}

impl Known {
    /// Folds the baseline hash in where it belongs: the starting
    /// core's content in the versioned layout (only while that core
    /// is still the one served, so a late baseline never overwrites
    /// a moved-to core's hash), the program's own content beside a
    /// single-file install.
    fn apply_baseline(&mut self, program: &Path) {
        let Some(hash) = self.baseline.clone() else { return };
        if let Some(root) = crate::layout::root_for(program) {
            if self.core_content.is_none() {
                let own = program
                    .parent()
                    .and_then(|dir| dir.file_name())
                    .and_then(|name| name.to_str())
                    .filter(|name| program == crate::layout::version_exe(&root, name));
                if own.is_some() && self.core_tag.as_deref() == own {
                    self.core_content = Some(hash);
                }
            }
        } else if !self.program_read {
            self.program_read = true;
            self.contents.insert(hash);
        }
    }
}

/// A file's write time and length, when both can be read: the cheap
/// latch that says whether its bytes are worth re-reading.
fn stat_of(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// The update waiting beside `program`, unless there is none or one with its content was looked at already (or is the program itself). In the versioned layout there is no file waiting beside the program: the wait is for the pointer to name another version than the one the current core runs, and that version's binary is the update. The pointer is read on every idle request, but the versioned binary is read only when the pointer tag changes, so an unchanged pointer costs no re-read; a move back to a version the relay served before (a rollback) moves, and only identical bytes under a new tag are skipped. A binary whose bytes change under an unchanged tag is picked up too (#25): its stat is checked on every look (cheap), and its content re-read when the stat changed or once a minute, so a same-size change with a preserved write time is caught as well, just not instantly. The first look reads no binary at all: it learns the starting tag and stat only, and the starting bytes' hash arrives later from the housekeeping thread ([`Known::baseline`]). Hashing ~26 MB on `initialize` put that read on every cold start for a comparison only an actual candidate needs; a candidate that beats the baseline is hashed itself and moved to even if its bytes turn out identical, so the deferral can cost a pointless move, never a missed update.
/// @param program: the program this process runs. @param known: what earlier looks found.
fn new_update(program: &Path, known: &mut Known) -> Option<PathBuf> {
    known.apply_baseline(program);
    if let Some(root) = crate::layout::root_for(program) {
        let tag = crate::layout::read_pointer(&root)?;
        // The first look learns what the current core serves: the
        // version this process started from, or, when started from the
        // launcher, the version the pointer names (the first core runs
        // that binary directly). Tag and stat only — no binary is read
        // here; the content hash is the housekeeping baseline.
        if known.core_tag.is_none() {
            let own = program
                .parent()
                .and_then(|dir| dir.file_name())
                .and_then(|name| name.to_str())
                .filter(|name| program == crate::layout::version_exe(&root, name))
                .map(str::to_owned);
            match own {
                Some(own) => {
                    known.core_stat = stat_of(program);
                    known.core_checked = Some(Instant::now());
                    known.core_tag = Some(own);
                }
                None => {
                    known.core_tag = Some(tag.clone());
                    let exe = crate::layout::version_exe(&root, &tag);
                    known.core_stat = stat_of(&exe);
                    known.core_checked = Some(Instant::now());
                }
            }
            known.apply_baseline(program);
        }
        // The pointer names the version the core already runs,
        // including after a rollback to the relay's starting version.
        // The tag alone is not the whole story (#25): bytes changed
        // under it are a move too. A stat on every look (cheap)
        // catches the usual rewrite; a forced re-read at most once
        // a minute catches a same-size change with a preserved
        // write time. The binary is ~26 MB, so it is never re-read
        // on every idle request.
        if known.core_tag.as_deref() == Some(tag.as_str()) {
            let exe = crate::layout::version_exe(&root, &tag);
            let stat = stat_of(&exe);
            let revalidate = known.core_checked.is_none_or(|at| at.elapsed() >= Duration::from_secs(60));
            if stat.is_some() && stat == known.core_stat && !revalidate {
                known.pointer_tag = Some(tag);
                return None;
            }
            let hash = match crate::update::sha256_file(&exe) {
                Ok(hash) => {
                    known.missing_logged = None;
                    hash
                }
                Err(_) => {
                    if known.missing_logged.as_deref() != Some(tag.as_str()) {
                        known.missing_logged = Some(tag.clone());
                        eprintln!("lajush: {tag} is not installed yet; waiting for its binary to appear");
                    }
                    return None;
                }
            };
            known.pointer_tag = Some(tag);
            let stat_changed = stat != known.core_stat;
            known.core_stat = stat;
            known.core_checked = Some(Instant::now());
            if known.core_content.as_deref() == Some(hash.as_str()) {
                return None;
            }
            if known.core_content.is_none() && !stat_changed {
                // The baseline never landed (its thread failed) and
                // nothing about the file changed: adopt these bytes
                // as the baseline instead of moving to them.
                known.core_content = Some(hash);
                return None;
            }
            known.core_content = Some(hash);
            return Some(exe);
        }
        // The pointer has not moved since the last look and names a
        // version the core does not run: that move was already made
        // or skipped, and nothing changed since.
        if known.pointer_tag.as_deref() == Some(tag.as_str()) {
            return None;
        }
        let update = crate::layout::version_exe(&root, &tag);
        // A failed read records nothing: the version may appear later
        // (a swap racing the read, a transient lock on the new binary),
        // and the next idle request retries it, as the old code did
        // before this latch existed. But a skipped move must never be
        // silent: say once per tag that the version is not installed
        // yet — not "cannot move to", which would claim a failure
        // (nothing failed; the version simply is not there yet), and
        // not on every look, which would spam stderr while the version
        // stays missing.
        let hash = match crate::update::sha256_file(&update) {
            Ok(hash) => {
                known.missing_logged = None;
                hash
            }
            Err(_) => {
                if known.missing_logged.as_deref() != Some(tag.as_str()) {
                    known.missing_logged = Some(tag.clone());
                    eprintln!("lajush: {tag} is not installed yet; waiting for its binary to appear");
                }
                return None;
            }
        };
        known.pointer_tag = Some(tag.clone());
        // Identical bytes under a new tag: the core already serves
        // them, so a move would change nothing.
        known.core_stat = stat_of(&update);
        known.core_checked = Some(Instant::now());
        if known.core_content.as_deref() == Some(hash.as_str()) {
            known.core_tag = Some(tag);
            return None;
        }
        known.core_tag = Some(tag);
        known.core_content = Some(hash);
        return Some(update);
    }
    let update = crate::update::staged(program);
    let meta = std::fs::metadata(&update).ok()?;
    if !known.seen.insert((meta.modified().ok()?, meta.len())) {
        return None;
    }
    if !known.program_read {
        known.program_read = true;
        if let Ok(hash) = crate::update::sha256_file(program) {
            known.contents.insert(hash);
        }
    }
    known.contents.insert(crate::update::sha256_file(&update).ok()?).then_some(update)
}

/// Joins a core's output thread, waiting at most `grace`: a descendant
/// the core started may hold its stdout pipe open past the core's end,
/// and joining without a bound would stall the relay on it. Past the
/// grace the thread is detached; it ends when the pipe finally closes,
/// dropping whatever it reads meanwhile (it is not the current core).
fn join_output(output: JoinHandle<()>, grace: Duration) {
    let until = Instant::now() + grace;
    while !output.is_finished() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    if output.is_finished() {
        let _ = output.join();
    }
}

/// Says to a new core what the client said when it started, keeping the
/// reply to `initialize` from the client: it is returned.
fn greet(core: &mut Core, said: &Start, place: usize, shared: &Shared, ready: Duration) -> io::Result<Value> {
    let Some((line, id)) = &said.initialize else { return Err(io::Error::other("the client has not said initialize")) };
    let (tx, rx) = channel();
    lock(shared).held = Some((place, id.clone(), tx));
    core.input.write_all(line)?;
    core.input.flush()?;
    let reply = rx.recv_timeout(ready).map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no reply to initialize"))?;
    if reply.get("result").is_none() {
        return Err(io::Error::other(format!("initialize: {reply}")));
    }
    if let Some(line) = &said.initialized {
        core.input.write_all(line)?;
        core.input.flush()?;
    }
    Ok(reply)
}

/// Starts a core, its output passed on. @param program: what to run. @param copy: the copy of a program that this is, if it is one. @param place: its number, the core's name for its whole life (see [`Core::id`]).
/// @param job: what it runs in. @param shared: what the relay's threads share.
fn start(program: &Path, copy: Option<PathBuf>, place: usize, job: &Job, shared: &Shared) -> io::Result<Core> {
    let mut command = Command::new(program);
    command.arg("core").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    #[cfg(unix)]
    crate::job::prepare(&mut command);
    let beside = crate::orphans::adopted();
    let mut process = crate::orphans::spawn(&mut command)?;
    if let Err(e) = job.assign(&process) {
        let _ = process.kill();
        let _ = process.wait();
        return Err(e);
    }
    let (Some(input), Some(out)) = (process.stdin.take(), process.stdout.take()) else {
        return Err(io::Error::other("the core has no pipes"));
    };
    let (shared, pid) = (shared.clone(), process.id());
    let output = std::thread::spawn(move || pass_on(out, (place, pid), &shared));
    Ok(Core { id: place, process, input, copy, output, beside })
}

/// Passes a core's lines to the client: replies to the client's requests, and anything else while it is the current core.
/// @param out: the core's output. @param core: its number and its process ID. @param shared: what the relay's threads share.
fn pass_on(out: ChildStdout, core: (usize, u32), shared: &Shared) {
    let (place, pid) = core;
    let mut reader = BufReader::new(out);
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            break;
        }
        let message: Value = serde_json::from_slice(&line).unwrap_or(Value::Null);
        let reply = message.get("id").filter(|_| message.get("method").is_none()).map(Value::to_string);
        let mut state = lock(shared);
        let current = state.current == Some(place);
        if let Some(id) = reply {
            if state.held.as_ref().is_some_and(|(core, held, _)| *core == place && *held == id) {
                if let Some((_, _, tx)) = state.held.take() {
                    let _ = tx.send(message);
                }
                continue;
            }
            if !state.pending.remove(&id) && !current {
                continue;
            }
        } else if !current {
            continue;
        }
        // Written with the state held, so a reply leaves `pending` and
        // reaches the client in one step.
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(&line).and_then(|()| stdout.flush());
    }
    let state = lock(shared);
    if state.current == Some(place) && !state.ending {
        eprintln!("lajush: the core ended");
        crate::orphans::gone(pid);
        crate::orphans::end();
        std::process::exit(1);
    }
}

/// Removes the copies left beside `program` by relays that have ended.
fn remove_stale_copies(program: &Path) {
    let (Some(dir), Some(stem)) = (program.parent(), program.file_stem()) else { return };
    let prefix = format!("{}{COPY}", stem.to_string_lossy()).to_lowercase();
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        let Some(rest) = name.strip_prefix(&prefix) else { continue };
        let owner = rest.split('-').next().and_then(|pid| pid.parse().ok());
        if owner.is_some_and(|pid| !crate::job::process_alive(pid)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An update is moved to once per content: written again with the same
    /// bytes (a new write time) or with the program's own, it is passed over.
    #[test]
    fn an_update_is_known_by_its_content() {
        let dir = std::env::temp_dir().join(format!("lajush_relay_known_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("lajush.bin");
        std::fs::write(&program, b"old").unwrap();
        let staged = crate::update::staged(&program);
        let mut known = Known::default();
        assert_eq!(new_update(&program, &mut known), None, "no update waits");
        let write = |bytes: &[u8], at: u64| {
            std::fs::write(&staged, bytes).unwrap();
            let file = std::fs::File::options().write(true).open(&staged).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(at)).unwrap();
        };
        write(b"old", 1);
        assert_eq!(new_update(&program, &mut known), None, "the program itself");
        write(b"new", 2);
        assert_eq!(new_update(&program, &mut known), Some(staged.clone()));
        assert_eq!(new_update(&program, &mut known), None, "looked at already");
        write(b"new", 3);
        assert_eq!(new_update(&program, &mut known), None, "the same bytes downloaded again");
        write(b"newer", 4);
        assert_eq!(new_update(&program, &mut known), Some(staged.clone()));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// In the versioned layout an update is the version the pointer names:
    /// the relay moves when the pointer tag differs from the tag of the
    /// version its core runs — forward, back on a rollback, and forward
    /// again — and never for a version it already runs, for identical
    /// bytes under a new tag; bytes changed under an unchanged tag
    /// move too (#25).
    #[test]
    fn an_update_is_the_version_the_pointer_names() {
        let dir = std::env::temp_dir().join(format!("lajush_relay_layout_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib").join("lajush");
        for (tag, bytes) in [("v0.0.8", b"old".as_slice()), ("v0.0.9", b"new".as_slice())] {
            let exe = crate::layout::version_exe(&root, tag);
            std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
            std::fs::write(&exe, bytes).unwrap();
        }
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.8\n").unwrap();
        let program = crate::layout::version_exe(&root, "v0.0.8");
        let mut known = Known::default();
        assert_eq!(new_update(&program, &mut known), None, "the pointer names the program's own version");
        assert_eq!(known.core_content, None, "the first look hashes nothing; the baseline is deferred");
        assert!(known.core_stat.is_some(), "the first look learns the stat latch");
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.9").unwrap();
        assert_eq!(new_update(&program, &mut known), Some(crate::layout::version_exe(&root, "v0.0.9")));
        assert_eq!(new_update(&program, &mut known), None, "looked at already: the pointer tag has not changed");
        // Bytes changed under the same tag are picked up (#25): the
        // stat latch sees the new length and the hash confirms it.
        std::fs::write(crate::layout::version_exe(&root, "v0.0.9"), b"newer").unwrap();
        assert_eq!(
            new_update(&program, &mut known),
            Some(crate::layout::version_exe(&root, "v0.0.9")),
            "changed bytes under an unchanged tag move"
        );
        assert_eq!(new_update(&program, &mut known), None, "the new bytes are now the core's");
        // Same size, preserved write time: the forced revalidation
        // (at most once a minute) still catches the change.
        let exe9 = crate::layout::version_exe(&root, "v0.0.9");
        let stamp = std::fs::metadata(&exe9).unwrap().modified().unwrap();
        std::fs::write(&exe9, b"new3r").unwrap();
        let file = std::fs::File::options().write(true).open(&exe9).unwrap();
        file.set_modified(stamp).unwrap();
        drop(file);
        assert_eq!(new_update(&program, &mut known), None, "inside the revalidation minute the stat latch stands");
        known.core_checked = Some(Instant::now() - Duration::from_secs(61));
        assert_eq!(new_update(&program, &mut known), Some(exe9), "forced revalidation catches preserved-stat bytes");
        // A rollback moves back, and a second move goes forward again.
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.8").unwrap();
        assert_eq!(new_update(&program, &mut known), Some(crate::layout::version_exe(&root, "v0.0.8")));
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.9").unwrap();
        assert_eq!(new_update(&program, &mut known), Some(crate::layout::version_exe(&root, "v0.0.9")));
        // Identical bytes under a new tag: the core already serves them.
        let exe = crate::layout::version_exe(&root, "v0.0.10");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"new3r").unwrap();
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.10").unwrap();
        assert_eq!(new_update(&program, &mut known), None, "the same bytes under a new tag change nothing");
        std::fs::write(crate::layout::pointer_path(&root), "v9.9.9").unwrap();
        assert_eq!(new_update(&program, &mut known), None, "no such version");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A pointer naming a version whose binary cannot be read records
    /// nothing, so the version is picked up when it appears later: the
    /// old code retried every idle request, and a latch here would be
    /// a regression.
    #[test]
    fn a_failed_pointer_read_is_retried() {
        let dir = std::env::temp_dir().join(format!("lajush_relay_retry_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib").join("lajush");
        let exe = crate::layout::version_exe(&root, "v0.0.8");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(crate::layout::pointer_path(&root), "v9.9.9").unwrap();
        let program = crate::layout::version_exe(&root, "v0.0.8");
        let mut known = Known::default();
        assert_eq!(new_update(&program, &mut known), None, "no such version yet");
        assert_eq!(known.pointer_tag, None, "the failed read latched nothing");
        let missing = crate::layout::version_exe(&root, "v9.9.9");
        std::fs::create_dir_all(missing.parent().unwrap()).unwrap();
        std::fs::write(&missing, b"nine").unwrap();
        assert_eq!(new_update(&program, &mut known), Some(missing), "the version is picked up once it appears");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A pointer naming a version with no binary yet logs the skipped
    /// move once per tag — not "cannot move to", and not on every look
    /// — and the version is still picked up when it appears.
    #[test]
    fn a_missing_version_is_logged_once_and_retried() {
        let dir = std::env::temp_dir().join(format!("lajush_relay_missing_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib").join("lajush");
        let exe = crate::layout::version_exe(&root, "v0.0.8");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(crate::layout::pointer_path(&root), "v9.9.9").unwrap();
        let program = crate::layout::version_exe(&root, "v0.0.8");
        let mut known = Known::default();
        assert_eq!(new_update(&program, &mut known), None, "no such version yet");
        assert_eq!(known.missing_logged.as_deref(), Some("v9.9.9"), "the skipped move is logged");
        assert_eq!(new_update(&program, &mut known), None, "still missing");
        assert_eq!(known.missing_logged.as_deref(), Some("v9.9.9"), "logged once, not on every look");
        let missing = crate::layout::version_exe(&root, "v9.9.9");
        std::fs::create_dir_all(missing.parent().unwrap()).unwrap();
        std::fs::write(&missing, b"nine").unwrap();
        assert_eq!(new_update(&program, &mut known), Some(missing), "the version is picked up once it appears");
        assert_eq!(known.missing_logged, None, "the log latch clears once the version appears");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A relay started from the launcher serves the pointer's binary
    /// directly (its program is that binary), and once the deferred
    /// baseline hash lands, identical bytes under a new tag are
    /// skipped there too. Before it lands the first look knows the
    /// tag and stat only.
    #[test]
    fn a_launcher_started_relay_skips_identical_bytes() {
        let dir = std::env::temp_dir().join(format!("lajush_relay_launcher_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib").join("lajush");
        let exe8 = crate::layout::version_exe(&root, "v0.0.8");
        std::fs::create_dir_all(exe8.parent().unwrap()).unwrap();
        std::fs::write(&exe8, b"old").unwrap();
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.8").unwrap();
        let program = exe8.clone();
        let mut known = Known::default();
        assert_eq!(new_update(&program, &mut known), None, "the pointer names the running version");
        assert_eq!(known.core_content, None, "no hash on the first look");
        // The housekeeping baseline lands.
        known.baseline = Some(crate::update::sha256_hex(b"old"));
        assert_eq!(new_update(&program, &mut known), None, "still the running version");
        let old_hash = crate::update::sha256_hex(b"old");
        assert_eq!(known.core_content.as_deref(), Some(old_hash.as_str()), "the baseline becomes the core's content");
        // Identical bytes under a new tag: no move.
        let exe10 = crate::layout::version_exe(&root, "v0.0.10");
        std::fs::create_dir_all(exe10.parent().unwrap()).unwrap();
        std::fs::write(&exe10, b"old").unwrap();
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.10").unwrap();
        assert_eq!(new_update(&program, &mut known), None, "the same bytes under a new tag change nothing");
        // Different bytes under another new tag: a move.
        let exe11 = crate::layout::version_exe(&root, "v0.0.11");
        std::fs::create_dir_all(exe11.parent().unwrap()).unwrap();
        std::fs::write(&exe11, b"new").unwrap();
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.11").unwrap();
        assert_eq!(new_update(&program, &mut known), Some(exe11), "different bytes under a new tag move");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A move whose new core cannot start leaves `Known` as it was, so
    /// the next idle request retries the move instead of serving the
    /// old core while believing it serves the new one.
    #[test]
    fn a_failed_move_is_retried() {
        let dir = std::env::temp_dir().join(format!("lajush_relay_move_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib").join("lajush");
        for (tag, bytes) in [("v0.0.8", b"old".as_slice()), ("v0.0.9", b"new".as_slice())] {
            let exe = crate::layout::version_exe(&root, tag);
            std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
            std::fs::write(&exe, bytes).unwrap();
        }
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.9").unwrap();
        let program = crate::layout::version_exe(&root, "v0.0.8");
        let mut relay = Relay {
            program,
            job: None,
            shared: Shared::default(),
            ready: Duration::from_millis(100),
            local: None,
            cores: Vec::new(),
            next_core: 1,
            known: Known::default(),
            made: 0,
            said: Start {
                initialize: Some((b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}".to_vec(), "1".to_owned())),
                initialized: None,
            },
            baseline: None,
        };
        // The "new core" is a text file, so it cannot start.
        assert_eq!(relay.move_to_update(), None, "the new core cannot start");
        assert_eq!(relay.known.pointer_tag, None, "the failed move latched no pointer tag");
        assert_eq!(relay.known.core_tag, None, "the failed move latched no core tag");
        assert_eq!(relay.move_to_update(), None, "the move is retried, not latched away");
        assert_eq!(relay.known.pointer_tag, None, "the retried move latched nothing either");
        let _ = std::fs::remove_dir_all(dir);
    }
}
