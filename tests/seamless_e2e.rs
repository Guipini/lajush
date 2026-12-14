//! End-to-end tests of the seamless-update behaviour (Phase 3), with real
//! binaries and no session restart.
//!
//! Three scenarios, each one test:
//!
//! 1. `relay_swaps_to_staged_release_mid_session` — a relay running from the
//!    installed 0.0.8 release binary picks up a staged update (the binary
//!    under test) at the next request; the new core answers and no reply is
//!    lost or duplicated. This is Hakim's Phase 1 scenario, re-run with the
//!    Phase 3 binary as the update.
//! 2. `shared_core_is_new_after_update` — a shared-mode client of the old
//!    release gets a core of its own; after the binary at the same install
//!    path is replaced by the new release, a client of the new release gets
//!    a *different* core (a different pipe name) and answers, while the old
//!    core stays alive for its own client and drains once idle.
//! 3. `http_new_session_uses_current_install` — an HTTP server started from
//!    a versioned install serves a new session's workers from the version
//!    the install pointer names *now*; moving the pointer moves the next
//!    session's workers, and an already-connected session keeps its own
//!    version. A server started from a plain single-file install (no
//!    versioned layout) falls back to its own binary for new sessions.
//!
//! Which binaries run:
//!
//! * `LAJUSH_E2E_NEW_EXE` — the binary under test. Default:
//!   `env!("CARGO_BIN_EXE_lajush")` (the debug build of this checkout).
//!   For the release-binary run, build the release binary first and point
//!   the variable at it:
//!
//!   ```sh
//!   LAJUSH_LANE=alpha LAJUSH_BUILD=1 LAJUSH_COMMIT=$GITHUB_SHA \
//!       cargo build --release --locked
//!   LAJUSH_E2E_NEW_EXE=$PWD/target/release/lajush \
//!       cargo test --locked --test seamless_e2e
//!   ```
//!
//! * `LAJUSH_E2E_OLD_EXE` — the installed 0.0.8 release binary. Default:
//!   downloaded from the v0.0.8 GitHub release
//!   (`lajush-linux-x86_64`, checked with `--version`); the test fails if
//!   the download fails, it never silently runs with one binary.
//!
//! What the tests do and do not prove, stated plainly:
//!
//! * The release-tag component of the shared pipe name is covered by the
//!   unit test `pipe::tests::the_name_is_versioned_by_release` (a pure
//!   function, deterministic). These end-to-end tests prove the behaviour
//!   with real binaries: a new release at the same install path gets a new
//!   shared core, and a new HTTP session's workers come from the version
//!   the pointer names. They cannot isolate the release tag from the
//!   binary's length and modification time, which also feed the hash.
//! * The HTTP test fabricates the versioned layout by hand (two version
//!   directories plus a `current` pointer file). It proves the
//!   `WorkerProgram::current` wiring; it does not prove the update path
//!   that *creates* that layout, which is Hakim's Phase 2 (not landed
//!   yet). Until that layout exists, a server started from a plain install
//!   falls back to its own binary — the last part of test 3 asserts
//!   exactly that fallback.
//!
//! Linux only: the tests read `/proc` to tell which binary a core or a
//! worker runs from. On other platforms this file compiles to nothing.

#![cfg(target_os = "linux")]

use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const REPLY_WAIT: Duration = Duration::from_secs(60);
const OLD_RELEASE_URL: &str = "https://github.com/UntaDotMy/lajush/releases/download/v0.0.8/lajush-linux-x86_64";

fn sandbox(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lajush-seamless-e2e-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Serialises writing an executable fixture against starting any process.
///
/// The tests run in parallel threads of one process. A process started
/// while another thread is mid-copy forks with that copy's writable file
/// descriptor in its descriptor table; until it execs (or a worker it
/// forks without exec), the destination inode counts as open for writing,
/// and starting that destination fails with ETXTBSY ("Text file busy").
/// That is the recurring failure this gate removes: no spawn in this file
/// overlaps a fixture write, so no child can inherit a writable descriptor
/// for an executable another test is about to start. The gate is held only
/// for the write itself and for the spawn call itself, never for a
/// process's lifetime, and the tests otherwise keep their parallelism.
static EXE_GATE: Mutex<()> = Mutex::new(());

fn exe_gate() -> MutexGuard<'static, ()> {
    EXE_GATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique temporary path beside `dest`, in the same directory so the
/// rename that installs it is atomic and stays on one filesystem.
fn unique_temp_beside(dest: &Path) -> PathBuf {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{name}.tmp-{}-{n}", std::process::id()))
}

/// Installs the file at `tmp` as the executable at `dest`: permissions set
/// while it is still the temporary, then one atomic rename. The
/// destination inode is never written in place, so a process already
/// running from `dest` keeps its own inode and a later start never meets
/// a half-written or still-open file. Callers hold [`exe_gate`].
fn install_temp_exe(tmp: &Path, dest: &Path) {
    std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    if let Err(e) = std::fs::rename(tmp, dest) {
        let _ = std::fs::remove_file(tmp);
        panic!("cannot install {} as {}: {e}", tmp.display(), dest.display());
    }
}

fn copy_exe(from: &Path, to: &Path) {
    let _gate = exe_gate();
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let tmp = unique_temp_beside(to);
    if let Err(e) = std::fs::copy(from, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        panic!("cannot copy {} to {}: {e}", from.display(), tmp.display());
    }
    // `fs::copy` has closed both files by now; only the rename remains.
    install_temp_exe(&tmp, to);
}

/// The binary under test: `LAJUSH_E2E_NEW_EXE`, else this checkout's debug build.
fn new_exe() -> PathBuf {
    match std::env::var("LAJUSH_E2E_NEW_EXE") {
        Ok(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_lajush")),
    }
}

/// The installed 0.0.8 release binary: `LAJUSH_E2E_OLD_EXE`, else downloaded
/// from the v0.0.8 GitHub release into `dir` and checked with `--version`.
fn old_exe(dir: &Path) -> PathBuf {
    if let Ok(p) = std::env::var("LAJUSH_E2E_OLD_EXE")
        && !p.trim().is_empty()
    {
        return PathBuf::from(p);
    }
    let dest = dir.join("old-lajush");
    {
        // The download writes an executable, so it holds the gate like any
        // other fixture write; it lands on a unique temporary and is
        // renamed into place only once curl has finished and closed it.
        let _gate = exe_gate();
        let tmp = unique_temp_beside(&dest);
        let status = Command::new("curl")
            .args(["-fsSL", "-o"])
            .arg(&tmp)
            .arg(OLD_RELEASE_URL)
            .status()
            .expect("curl must run to download the 0.0.8 release binary");
        assert!(status.success(), "curl failed to download {OLD_RELEASE_URL}");
        install_temp_exe(&tmp, &dest);
    }
    let line = version_line(&dest);
    assert!(line.contains("0.0.8") && line.contains("release"), "downloaded binary does not look like the 0.0.8 release: {line}");
    dest
}

fn version_line(exe: &Path) -> String {
    let _gate = exe_gate();
    let out = Command::new(exe).arg("--version").output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// One `/proc` process: its pid, its exe path ("" when unreadable), and its
/// argv (split on NUL).
fn proc_entry(pid: u32) -> Option<(u32, String, Vec<String>)> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv: Vec<String> = cmd.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
    Some((pid, exe, argv))
}

fn all_pids() -> Vec<u32> {
    let mut pids = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            if let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() {
                pids.push(pid);
            }
        }
    }
    pids
}

fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rfind(')')?;
    let fields: Vec<&str> = stat[after_comm + 2..].split_whitespace().collect();
    // After `(comm)` the fields are state, ppid, ... — the parent is the
    // second field, not the first (the state letter never parses as a pid).
    fields.get(1)?.parse().ok()
}

/// Children of `pid` whose argv[1] is `want` (`core` or `worker`).
fn children_named(pid: u32, want: &str) -> Vec<(u32, String, Vec<String>)> {
    all_pids()
        .into_iter()
        .filter(|p| parent_of(*p) == Some(pid))
        .filter_map(proc_entry)
        .filter(|(_, _, argv)| argv.get(1).is_some_and(|a| a == want))
        .collect()
}

/// `parent_of` reads the real parent: a child started here reports this
/// process as its parent, and `children_named` finds it. Regression test:
/// `parent_of` used to read the state letter (the first field after the
/// comm), which never parses as a pid, so it returned `None` for every
/// process and `children_named` found nothing — the relay and HTTP tests
/// then failed with "no core process" and "no worker process" while the
/// cores and workers were running.
#[test]
fn parent_of_reports_the_real_parent() {
    let mut child = {
        let _gate = exe_gate();
        Command::new("sleep").arg("30").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
    };
    let pid = child.id();
    assert_eq!(parent_of(pid), Some(std::process::id()), "parent_of({pid}) did not report this process");
    // `sleep 30` has argv[1] "30", so `children_named` looks for "30".
    assert!(children_named(std::process::id(), "30").iter().any(|(p, _, _)| *p == pid), "children_named missed a live child");
    let _ = child.kill();
    let _ = child.wait();
}

/// Copied executables start while other copies are still running: several
/// threads copy the binary under test to their own install path and start
/// each copy at once. Regression test for the recurring ETXTBSY failure —
/// a spawn that forked mid-copy inherited the copy's writable descriptor,
/// and starting the destination then failed with "Text file busy". The
/// write-versus-spawn gate plus temp-file-and-rename install in
/// [`copy_exe`] are what this exercises; without them this is the shape of
/// the original race.
#[test]
fn copied_executables_start_while_other_copies_run() {
    let dir = sandbox("copygate");
    let src = new_exe();
    let mut handles = Vec::new();
    for i in 0..4 {
        let src = src.clone();
        let dest = dir.join(format!("install-{i}")).join("lajush");
        handles.push(std::thread::spawn(move || {
            for _ in 0..5 {
                copy_exe(&src, &dest);
                let line = version_line(&dest);
                assert!(line.contains("lajush"), "copied executable did not start: {line}");
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, what: &str, f: F) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("timed out after {timeout:?} waiting for {what}");
}

/// A stdio MCP client over a real server process, mirroring tests/mcp.rs.
struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Value>,
    next_id: u64,
    stderr: Arc<Mutex<String>>,
    seen: HashSet<u64>,
}

impl Client {
    fn spawn(exe: &Path, args: &[&str], envs: &[(&str, &str)], cwd: &Path) -> Self {
        let mut command = Command::new(exe);
        command.args(args).current_dir(cwd);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        for (k, v) in envs {
            command.env(k, v);
        }
        let mut child = {
            let _gate = exe_gate();
            command.spawn().unwrap_or_else(|e| panic!("cannot start {exe:?}: {e}"))
        };
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let seen_stderr = Arc::new(Mutex::new(String::new()));
        let stderr_copy = seen_stderr.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                stderr_copy.lock().unwrap().push_str(&line);
                line.clear();
            }
        });
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(value) = serde_json::from_str::<Value>(&line)
                            && tx.send(value).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        Client { child, stdin: Some(stdin), lines: rx, next_id: 1, stderr: seen_stderr, seen: HashSet::new() }
    }

    fn send(&mut self, mut message: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        message["id"] = json!(id);
        let line = serde_json::to_string(&message).unwrap() + "\n";
        self.stdin.as_mut().unwrap().write_all(line.as_bytes()).unwrap();
        self.stdin.as_mut().unwrap().flush().unwrap();
        id
    }

    fn send_notification(&mut self, message: Value) {
        let line = serde_json::to_string(&message).unwrap() + "\n";
        self.stdin.as_mut().unwrap().write_all(line.as_bytes()).unwrap();
        self.stdin.as_mut().unwrap().flush().unwrap();
    }

    fn reply(&mut self, want: u64) -> Value {
        let start = Instant::now();
        loop {
            let left = REPLY_WAIT.saturating_sub(start.elapsed());
            let value = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no reply to id {want} within {REPLY_WAIT:?}; stderr: {}", self.stderr.lock().unwrap()));
            let id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
            if id != 0 {
                assert!(self.seen.insert(id), "reply id {id} was answered twice");
            }
            if id == want {
                assert!(value.get("result").is_some(), "id {want} was an error, not a result: {value}");
                return value;
            }
        }
    }

    fn initialize(&mut self) {
        let id = self.send(json!({"jsonrpc": "2.0", "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                       "clientInfo": {"name": "seamless-e2e", "version": "0"}}}));
        let reply = self.reply(id);
        assert!(reply["result"]["serverInfo"]["name"].as_str() == Some("lajush"), "unexpected initialize reply: {reply}");
        self.send_notification(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    }

    fn tools_list(&mut self) -> Vec<String> {
        let id = self.send(json!({"jsonrpc": "2.0", "method": "tools/list"}));
        let reply = self.reply(id);
        let tools: Vec<String> = reply["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list without tools: {reply}"))
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
            .collect();
        assert!(!tools.is_empty(), "tools/list came back empty");
        tools
    }

    fn run(&mut self, command: &str) -> String {
        let id = self.send(json!({"jsonrpc": "2.0", "method": "tools/call",
            "params": {"name": "run", "arguments": {"command": command}}}));
        let reply = self.reply(id);
        reply["result"]["content"]
            .as_array()
            .map(|items| items.iter().filter_map(|c| c.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(""))
            .unwrap_or_default()
    }

    fn end(&mut self) {
        if let Some(stdin) = self.stdin.take() {
            drop(stdin);
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => return,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// The shared-core socket files under `xdg` (`lajush-<uid>/core-*.sock`).
fn sockets_under(xdg: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(xdg) else { return out };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("lajush-") {
            continue;
        }
        if let Ok(socks) = std::fs::read_dir(entry.path()) {
            for sock in socks.flatten() {
                if sock.file_name().to_string_lossy().starts_with("core-") {
                    out.push(sock.path());
                }
            }
        }
    }
    out.sort();
    out
}

/// The pid of the core serving `socket`: the process whose cmdline is
/// `lajush core <socket>`.
fn core_for(socket: &Path) -> Option<u32> {
    let needle = socket.to_string_lossy().into_owned();
    all_pids().into_iter().find(|pid| {
        proc_entry(*pid).is_some_and(|(_, _, argv)| argv.get(1).is_some_and(|a| a == "core") && argv.get(2).is_some_and(|a| a == &needle))
    })
}

fn pid_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// A live relay swap: the installed 0.0.8 relay moves to the staged update
/// (the binary under test) at the next request, and the new core answers.
#[test]
fn relay_swaps_to_staged_release_mid_session() {
    let dir = sandbox("relay");
    let old = old_exe(&dir);
    let new = new_exe();
    println!("relay: old={} [{}] new={} [{}]", old.display(), version_line(&old), new.display(), version_line(&new));
    let relay_bin = dir.join("lajush");
    copy_exe(&old, &relay_bin);
    let update = dir.join("lajush.update");

    // Automatic updates are off so the server-start check cannot
    // download the real latest release over the staged update this
    // test copies in (that race made the .core- copy the release
    // binary instead of the staged one); the relay move itself does
    // not depend on the check.
    let envs: [(&str, &str); 5] = [
        ("LAJUSH_RELAY", "on"),
        ("LAJUSH_SHARED", "off"),
        ("LAJUSH_READY_MS", "60000"),
        ("LAJUSH_UPDATE_CHECK_SECS", "604800"),
        ("LAJUSH_UPDATE", "off"),
    ];
    let mut client = Client::spawn(&relay_bin, &["mcp"], &envs, &dir);
    let relay_pid = client.child.id();
    client.initialize();
    std::thread::sleep(Duration::from_millis(500));
    let old_cores = children_named(relay_pid, "core");
    assert!(!old_cores.is_empty(), "no core process after initialize");
    let old_exe_path = old_cores[0].1.clone();
    assert_eq!(Path::new(&old_exe_path), relay_bin, "old core runs from {old_exe_path}, not the relay binary");
    client.tools_list();

    // Stage the update beside the relay binary.
    copy_exe(&new, &update);
    println!("relay: staged update {} ({} bytes)", update.display(), std::fs::metadata(&update).unwrap().len());

    // The next request must move to the new core. The earlier core stays
    // idle by design and /proc enumeration is unordered, so poll for the
    // exact .core- child running a copy of the staged update instead of
    // sleeping a fixed time and taking the first .core- child seen.
    client.tools_list();
    let staged_len = std::fs::metadata(&new).unwrap().len();
    let deadline = Instant::now() + Duration::from_secs(30);
    let new_exe_path = loop {
        let cores: Vec<(u32, String, Vec<String>)> =
            children_named(relay_pid, "core").into_iter().filter(|(_, exe, _)| exe.contains(".core-")).collect();
        if let Some((_, exe, _)) = cores.iter().find(|(_, exe, _)| std::fs::metadata(exe).is_ok_and(|m| m.len() == staged_len)) {
            break exe.clone();
        }
        assert!(
            Instant::now() < deadline,
            "no .core- copy of the staged update ({staged_len} bytes) among the relay's cores after the swap; observed: {:?}; relay stderr: {}",
            cores.iter().map(|(pid, exe, _)| (*pid, exe.clone(), std::fs::metadata(exe).map(|m| m.len()).ok())).collect::<Vec<_>>(),
            client.stderr.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_ne!(new_exe_path, relay_bin.to_string_lossy(), "new core still runs the old binary");
    assert_eq!(std::fs::metadata(&new_exe_path).unwrap().len(), staged_len, "the .core- copy is not a copy of the staged update");
    println!("relay: new core exe {new_exe_path}");

    let out = client.run("echo hello-from-new-core");
    assert!(out.contains("hello-from-new-core"), "run on the new core gave: {out:?}");
    assert_eq!(client.seen, HashSet::from([1, 2, 3, 4]), "a reply was lost or duplicated: {:?}", client.seen);
    println!("PASS: relay swapped mid-session to the staged update; new core answered; no reply lost or duplicated.");
    client.end();
    for name in std::fs::read_dir(&dir).unwrap().flatten() {
        let name = name.file_name().to_string_lossy().into_owned();
        if name.contains(".core-") || name.ends_with(".update") {
            let _ = std::fs::remove_file(dir.join(name));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A new release at the same install path gets a new shared core; the old
/// core stays for its own client and drains once idle.
#[test]
fn shared_core_is_new_after_update() {
    let dir = sandbox("shared");
    let old = old_exe(&dir);
    let new = new_exe();
    println!("shared: old={} [{}] new={} [{}]", old.display(), version_line(&old), new.display(), version_line(&new));
    let install = dir.join("install");
    let install_bin = install.join("lajush");
    copy_exe(&old, &install_bin);
    let xdg = dir.join("xdg");
    std::fs::create_dir_all(&xdg).unwrap();
    let xdg_str = xdg.to_string_lossy().into_owned();
    let envs: [(&str, &str); 5] = [
        ("LAJUSH_SHARED", "on"),
        ("LAJUSH_RELAY", "off"),
        ("LAJUSH_CORE_IDLE_MS", "2000"),
        ("LAJUSH_READY_MS", "60000"),
        ("XDG_RUNTIME_DIR", &xdg_str),
    ];

    let mut client_a = Client::spawn(&install_bin, &["mcp"], &envs, &dir);
    client_a.initialize();
    client_a.tools_list();
    let socks_a = sockets_under(&xdg);
    assert_eq!(socks_a.len(), 1, "one shared socket after the first client, got {socks_a:?}");
    let core_a = core_for(&socks_a[0]).expect("no core process serves the first socket");
    assert_eq!(
        std::fs::read_link(format!("/proc/{core_a}/exe")).unwrap(),
        install_bin,
        "the first core does not run from the install binary"
    );
    println!("shared: first core pid {core_a}, socket {}", socks_a[0].display());

    // Replace the binary at the same install path with the new release.
    let staged = install.join("lajush.new");
    copy_exe(&new, &staged);
    std::fs::rename(&staged, &install_bin).unwrap();

    let mut client_b = Client::spawn(&install_bin, &["mcp"], &envs, &dir);
    client_b.initialize();
    client_b.tools_list();
    let socks_b = sockets_under(&xdg);
    assert_eq!(socks_b.len(), 2, "two shared sockets after the update, got {socks_b:?}");
    assert_ne!(socks_b[0], socks_b[1], "the new release joined the old core's socket");
    let socket_b = socks_b.into_iter().find(|s| *s != socks_a[0]).unwrap();
    let core_b = core_for(&socket_b).expect("no core process serves the new socket");
    assert_ne!(core_b, core_a, "the new release joined the old core process");
    assert!(pid_alive(core_a), "the old core died while its client was still connected");
    println!("shared: second core pid {core_b}, socket {}", socket_b.display());
    assert_eq!(
        std::fs::read_link(format!("/proc/{core_b}/exe")).unwrap(),
        install_bin,
        "the second core does not run from the install binary"
    );

    // Both cores answer their own client.
    client_a.tools_list();
    client_b.tools_list();

    // The old core drains once its last client goes; the new one stays.
    client_a.end();
    wait_until(Duration::from_secs(15), "the old core to drain", || !pid_alive(core_a));
    assert!(pid_alive(core_b), "the new core drained while its client was still connected");
    println!("shared: old core {core_a} drained after its client left; new core {core_b} still serves.");
    client_b.end();
    wait_until(Duration::from_secs(15), "the new core to drain", || !pid_alive(core_b));
    println!("PASS: new release got a new shared core; old core drained once idle.");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A tiny HTTP client: one POST with `Connection: close`, returning the
/// status, the headers (lower-cased names) and the parsed JSON body.
fn http_post(addr: &str, token: &str, session: Option<&str>, body: &Value) -> (u16, Vec<(String, String)>, Value) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(30))).unwrap();
    let raw = serde_json::to_string(body).unwrap();
    let mut request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAccept: application/json\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n",
        raw.len()
    );
    if let Some(id) = session {
        request.push_str(&format!("Mcp-Session-Id: {id}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(&raw);
    stream.write_all(request.as_bytes()).unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status: u16 = lines.next().unwrap_or("").split_whitespace().nth(1).unwrap_or("0").parse().unwrap_or(0);
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    (status, headers, parsed)
}

fn http_delete(addr: &str, token: &str, session: &str) {
    let mut stream = TcpStream::connect(addr).unwrap();
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let request = format!(
        "DELETE /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nMcp-Session-Id: {session}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.write_all(request.as_bytes());
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn wait_for_http(addr: &str) {
    wait_until(Duration::from_secs(15), "the HTTP server to listen", || TcpStream::connect(addr).is_ok());
}

/// The worker processes of `server_pid` right now: children whose argv is
/// `lajush worker`, each as (pid, exe path). A worker's argv names no
/// session, so a session's workers are told apart by pid (see
/// [`run_and_watch_workers`]).
fn workers(server_pid: u32) -> Vec<(u32, String)> {
    children_named(server_pid, "worker").into_iter().map(|(pid, exe, _)| (pid, exe)).collect()
}

/// Runs `sleep 6` on `session` in a thread and records every worker exe the
/// server spawns while it runs; returns the run's output text.
///
/// `exclude` names the pids of workers that belong to earlier sessions.
/// Workers are children of the server process with nothing in their argv
/// naming a session, so a new session's workers are the ones that appear
/// after it starts; an earlier session's idle warm worker stays alive (it
/// keeps its own version) and must not be counted as this session's.
fn run_and_watch_workers(addr: &str, token: &str, session: &str, server_pid: u32, exclude: &[u32]) -> (String, Vec<String>) {
    let addr = addr.to_owned();
    let token = token.to_owned();
    let session = session.to_owned();
    let handle = std::thread::spawn(move || {
        let (_, _, reply) = http_post(
            &addr,
            &token,
            Some(&session),
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": {"name": "run", "arguments": {"command": "sleep 6"}}}),
        );
        reply["result"]["content"]
            .as_array()
            .map(|items| items.iter().filter_map(|c| c.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(""))
            .unwrap_or_default()
    });
    let mut seen: Vec<String> = Vec::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        for (pid, exe) in workers(server_pid) {
            if !exclude.contains(&pid) && !seen.contains(&exe) {
                seen.push(exe);
            }
        }
        if !seen.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = handle.join().unwrap();
    (out, seen)
}

fn http_initialize(addr: &str, token: &str) -> String {
    let (status, headers, reply) = http_post(
        addr,
        token,
        None,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                           "clientInfo": {"name": "seamless-e2e", "version": "0"}}}),
    );
    assert_eq!(status, 200, "initialize failed: {status} {reply}");
    assert!(reply.get("result").is_some(), "initialize was an error: {reply}");
    let id = headers.iter().find(|(k, _)| k == "mcp-session-id").map(|(_, v)| v.clone()).expect("initialize gave no Mcp-Session-Id header");
    let (status, _, _) = http_post(addr, token, Some(&id), &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    assert_eq!(status, 202, "notifications/initialized failed: {status}");
    id
}

/// A new HTTP session's workers come from the version the install pointer
/// names now; moving the pointer moves the next session, and a plain
/// single-file install falls back to the server's own binary.
#[test]
fn http_new_session_uses_current_install() {
    let dir = sandbox("http");
    let new = new_exe();
    println!("http: new={} [{}]", new.display(), version_line(&new));
    let root = dir.join("install");
    let v8 = root.join("v0.0.8").join("lajush");
    let v9 = root.join("v0.0.9").join("lajush");
    copy_exe(&new, &v8);
    copy_exe(&new, &v9);
    std::fs::write(root.join("current"), "v0.0.8\n").unwrap();

    let token = "e2e-test-token";
    let port = free_port();
    let addr = format!("127.0.0.1:{port}");
    let mut server = {
        let _gate = exe_gate();
        Command::new(&v8)
            .args(["mcp", "--http", &addr])
            .env("LAJUSH_UPDATE", "off")
            .env("LAJUSH_HTTP_TOKEN", token)
            .env("LAJUSH_RELAY", "off")
            .env("LAJUSH_SHARED", "off")
            .env("LAJUSH_READY_MS", "60000")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(&dir)
            .spawn()
            .unwrap()
    };
    let server_pid = server.id();
    wait_for_http(&addr);

    // Session 1: the pointer names v0.0.8, so its workers come from v0.0.8.
    let session1 = http_initialize(&addr, token);
    let (_, workers1) = run_and_watch_workers(&addr, token, &session1, server_pid, &[]);
    assert!(!workers1.is_empty(), "no worker process was seen for session 1");
    assert!(workers1.iter().all(|exe| Path::new(exe) == v8), "session 1 workers came from {workers1:?}, not {}", v8.display());
    println!("http: session 1 workers from {}", v8.display());

    // Move the pointer; the next session's workers must move with it.
    std::fs::write(root.join("current"), "v0.0.9").unwrap();
    // Session 1's idle warm worker stays alive under the server (it keeps
    // its own version); remember its pid so it is not counted as session 2's.
    let prior_workers: Vec<u32> = workers(server_pid).into_iter().map(|(pid, _)| pid).collect();
    let session2 = http_initialize(&addr, token);
    let (_, workers2) = run_and_watch_workers(&addr, token, &session2, server_pid, &prior_workers);
    assert!(!workers2.is_empty(), "no worker process was seen for session 2");
    assert!(workers2.iter().all(|exe| Path::new(exe) == v9), "session 2 workers came from {workers2:?}, not {}", v9.display());
    println!("http: session 2 workers from {}", v9.display());

    // The first session still answers on its own version.
    let (status, _, reply) = http_post(&addr, token, Some(&session1), &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}));
    assert_eq!(status, 200, "session 1 stopped answering after the pointer moved: {status} {reply}");
    assert!(reply.get("result").is_some(), "session 1 tools/list was an error: {reply}");

    http_delete(&addr, token, &session1);
    http_delete(&addr, token, &session2);
    let _ = server.kill();
    let _ = server.wait();

    // No versioned layout: a plain single-file install falls back to the
    // server's own binary for new sessions.
    let plain = dir.join("plain").join("lajush");
    copy_exe(&new, &plain);
    let port2 = free_port();
    let addr2 = format!("127.0.0.1:{port2}");
    let mut server2 = {
        let _gate = exe_gate();
        Command::new(&plain)
            .args(["mcp", "--http", &addr2])
            .env("LAJUSH_UPDATE", "off")
            .env("LAJUSH_HTTP_TOKEN", token)
            .env("LAJUSH_RELAY", "off")
            .env("LAJUSH_SHARED", "off")
            .env("LAJUSH_READY_MS", "60000")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(&dir)
            .spawn()
            .unwrap()
    };
    let server2_pid = server2.id();
    wait_for_http(&addr2);
    let session3 = http_initialize(&addr2, token);
    let (_, workers3) = run_and_watch_workers(&addr2, token, &session3, server2_pid, &[]);
    assert!(!workers3.is_empty(), "no worker process was seen for the plain-install session");
    assert!(
        workers3.iter().all(|exe| Path::new(exe) == plain),
        "plain-install session workers came from {workers3:?}, not {}",
        plain.display()
    );
    println!("http: plain-install session workers fell back to {}", plain.display());
    http_delete(&addr2, token, &session3);
    let _ = server2.kill();
    let _ = server2.wait();
    println!("PASS: new HTTP sessions use the version the pointer names; plain installs fall back to the server binary.");
    let _ = std::fs::remove_dir_all(&dir);
}
