//! End-to-end tests of `lajush mcp`: a line-JSON MCP client over the
//! server's real stdin and stdout.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;
// Forty seconds: every test in this file runs beside the others on
// a loaded CI runner, and a relay move starts a whole new core; a
// twenty-second wait timed out on replies that were merely slow.
const REPLY_WAIT: Duration = Duration::from_secs(40);
/// How long one HTTP step may wait: the server answers in milliseconds
/// when it is alive, so a wait this long means it never will. The server
/// only closes the connection after it answers, and its wait for a
/// session's answer is 24 h, so an unbounded read here would hang the
/// test until CI kills the run.
const HTTP_WAIT: Duration = Duration::from_secs(10);

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Value>,
    next_id: u64,
    /// What the server wrote to stderr, shown when it stops replying.
    stderr: Arc<Mutex<String>>,
    /// Replies that came while another was waited for.
    early: Vec<Value>,
}

/// Starts a program that this test may just have copied: Unix calls it busy while a child another test starts still holds
/// the copy open, until that child runs its own program. @param command: the program.
fn spawn_copied(command: &mut Command) -> Child {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        match command.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(10));
            }
            started => return started.unwrap(),
        }
    }
}

impl Client {
    fn start() -> Self {
        Self::start_with(0, "50")
    }

    fn start_with(flags: u32, drain_ms: &str) -> Self {
        Self::start_env(flags, &[("LAJUSH_DRAIN_MS", drain_ms)])
    }

    fn start_env(flags: u32, vars: &[(&str, &str)]) -> Self {
        Self::start_env_in(flags, vars, None)
    }

    /// As [`Client::start_env`], with the server started in `dir`.
    fn start_env_in(flags: u32, vars: &[(&str, &str)], dir: Option<&Path>) -> Self {
        Self::start_program(Path::new(env!("CARGO_BIN_EXE_lajush")), flags, vars, dir)
    }

    /// As [`Client::start_env_in`], with the server run from another file. @param program: the file. @param flags: Windows' process creation flags.
    /// @param vars: variables it gets. @param dir: the folder it runs in.
    fn start_program(program: &Path, flags: u32, vars: &[(&str, &str)], dir: Option<&Path>) -> Self {
        let mut command = Command::new(program);
        if let Some(dir) = dir {
            command.current_dir(dir);
        }
        #[cfg(windows)]
        command.creation_flags(flags);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, i32::try_from(flags).unwrap());
        command.arg("mcp").env("LAJUSH_DRAIN_MS", "50").envs(vars.iter().copied());
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = spawn_copied(&mut command);
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(serde_json::from_str(&line).expect("each line is JSON")).is_err() {
                    break;
                }
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let (pipe, sink) = (child.stderr.take().unwrap(), stderr.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines() {
                let Ok(line) = line else { break };
                sink.lock().unwrap().push_str(&format!("{line}\n"));
            }
        });
        let mut c = Self { stdin: child.stdin.take(), child, lines, next_id: 1, stderr, early: Vec::new() };
        let init = c.request(
            "initialize",
            json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}),
        );
        assert!(init.get("result").is_some(), "{init}");
        c.notify("notifications/initialized", json!({}));
        c
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Sends a request and returns its id without waiting.
    fn start_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    /// Waits for the reply to `id`. Replies to other requests that come
    /// first are kept for when they are waited for; other lines are skipped.
    fn reply(&mut self, id: u64) -> Value {
        let is_it = |m: &Value| m.get("id") == Some(&json!(id));
        if let Some(i) = self.early.iter().position(is_it) {
            return self.early.remove(i);
        }
        let until = Instant::now() + REPLY_WAIT;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(m) if is_it(&m) => return m,
                Ok(m) if m.get("id").is_some() && m.get("method").is_none() => self.early.push(m),
                Ok(_) => {}
                Err(e) => panic!(
                    "no reply to {id}: {e:?}; replies to others kept meanwhile: {:?}; stderr: {:?}",
                    self.early,
                    self.stderr.lock().unwrap()
                ),
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.start_request(method, params);
        self.reply(id)
    }

    fn start_call(&mut self, arguments: Value) -> u64 {
        self.start_request("tools/call", json!({"name": "run", "arguments": arguments}))
    }

    fn start_batch(&mut self, arguments: Value) -> u64 {
        self.start_request("tools/call", json!({"name": "run_batch", "arguments": arguments}))
    }

    /// Calls `run_batch` and returns its text and `isError`.
    fn batch(&mut self, arguments: Value) -> (String, bool) {
        let id = self.start_batch(arguments);
        result_of(&self.reply(id))
    }

    /// Calls `run` and returns its text and `isError`.
    fn call(&mut self, arguments: Value) -> (String, bool) {
        let id = self.start_call(arguments);
        result_of(&self.reply(id))
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn exited_within(&mut self, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn result_of(reply: &Value) -> (String, bool) {
    let result = reply.get("result").unwrap_or_else(|| panic!("not a result: {reply}"));
    let text = result["content"][0]["text"].as_str().unwrap_or_else(|| panic!("no text: {reply}"));
    (text.to_owned(), result.get("isError") == Some(&json!(true)))
}

/// Replaces the milliseconds in a status line with `N`.
fn mask(text: &str) -> String {
    let Some(end) = text.rfind(" ms") else { return text.to_owned() };
    let start = text[..end].rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + 1);
    format!("{}N{}", &text[..start], &text[end..])
}

/// Replaces every number of milliseconds (`<digits> ms`) with `N`.
fn mask_all(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(end) = rest.find(" ms") {
        let start = rest[..end].rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + 1);
        if start == end {
            out.push_str(&rest[..end + 3]);
        } else {
            out.push_str(&rest[..start]);
            out.push_str("N ms");
        }
        rest = &rest[end + 3..];
    }
    out.push_str(rest);
    out
}

/// A command that waits (up to about ten seconds) for the file `go` to exist.
const AWAIT_GO: &str = "for i in $(seq 200); do [ -e go ] && break; sleep 0.05; done; [ -e go ] && echo went";

/// A directory of one test, taken away with it: some hold copies of the program.
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A fresh, empty directory for one test. @param name: the test's.
fn scratch(name: &str) -> Scratch {
    let dir = std::env::temp_dir().join(format!("lajush_mcp_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

/// Waits until `path` holds a whole line: a redirection creates the file
/// before `echo` writes into it, so existing is not enough.
fn wait_for_file(path: &Path) {
    let until = Instant::now() + REPLY_WAIT;
    while !std::fs::read_to_string(path).is_ok_and(|text| text.ends_with('\n')) {
        assert!(Instant::now() < until, "{} never got its line", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    let out = Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).split_whitespace().any(|w| w == pid.to_string())
}

/// Running: listed in `/proc` and not ended (a zombie is ended).
#[cfg(unix)]
fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|s| s.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next()).is_some_and(|state| state != "Z"))
}

/// What a model is sent of a tool: its `_meta` is for the client. @param tool: the tool as listed.
fn description_and_schema(tool: &Value) -> String {
    format!("{}{}{}", tool["name"], tool["description"], tool["inputSchema"])
}

#[test]
fn lists_run_and_run_batch_with_fixed_schemas() {
    let mut c = Client::start();
    let reply = c.request("tools/list", json!({}));
    let tools = reply["result"]["tools"].as_array().unwrap_or_else(|| panic!("{reply}"));
    assert_eq!(tools.len(), 2, "{reply}");
    assert_eq!(tools[0]["name"], "run");
    assert_eq!(
        tools[0]["inputSchema"],
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Bash command line."},
                "cwd": {"type": "string", "description": "Working directory (default: server's)."},
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 86400000,
                    "description": "Stop the command and its children after this many ms (default: LAJUSH_TIMEOUT_MS, else 120000)."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        })
    );
    let description = tools[0]["description"].as_str().unwrap().to_lowercase();
    for phrase in ["fresh shell", "do not carry over", "keeps running until the server exits", "dropped", "run side by side"] {
        assert!(description.contains(phrase), "{phrase:?} missing from {description:?}");
    }
    // Sent to the model on every turn: kept short.
    assert!(description.len() <= 400, "{} bytes: {description:?}", description.len());
    assert_eq!(tools[1]["name"], "run_batch");
    assert_eq!(
        tools[1]["inputSchema"],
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
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 86400000,
                    "description": "Stop each command and its children after this many ms (default: LAJUSH_TIMEOUT_MS, else 120000)."
                },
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
    );
    let description = tools[1]["description"].as_str().unwrap().to_lowercase();
    for phrase in ["side by side", "in the order given", "fresh shell", "`after`"] {
        assert!(description.contains(phrase), "{phrase:?} missing from {description:?}");
    }
    // Sent to the model on every turn: kept short.
    assert!(description.len() <= 340, "{} bytes: {description:?}", description.len());
    let bytes: usize = tools.iter().map(|t| description_and_schema(t).len()).sum();
    assert!(bytes <= 2000, "{bytes} bytes: {reply}");
}

/// A client shell tool's `run_in_background` and `description` are taken and
/// ignored by both tools, not refused.
#[test]
fn shell_tool_habits_are_ignored() {
    let mut c = Client::start();
    let (text, error) = c.call(json!({"command": "echo hi", "run_in_background": true, "description": "say hi"}));
    assert_eq!((mask(&text).as_str(), error), ("hi\n[exit 0 · N ms]", false));
    let (text, error) = c.batch(json!({"commands": ["echo hi"], "run_in_background": "true", "description": "say hi"}));
    assert!(!error && text.contains("hi\n"), "{text}");
}

#[test]
fn renders_output_and_status() {
    let mut c = Client::start();
    let (text, error) = c.call(json!({"command": "echo hi; echo oops >&2; exit 3"}));
    assert_eq!((mask(&text).as_str(), error), ("hi\n[stderr]\noops\n[exit 3 · N ms]", false));
    let (text, error) = c.call(json!({"command": "true"}));
    assert_eq!((mask(&text).as_str(), error), ("[exit 0 · N ms]", false));
    let (text, error) = c.call(json!({"command": "printf no-newline"}));
    assert_eq!((mask(&text).as_str(), error), ("no-newline\n[exit 0 · N ms]", false));
    let (text, error) = c.call(json!({"command": "sleep 30 >/dev/null 2>&1 &"}));
    assert_eq!((mask(&text).as_str(), error), ("[exit 0 · N ms · background work still running]", false));
    let (text, error) = c.call(json!({"command": "echo before; sleep 10", "timeout_ms": 500}));
    assert_eq!((mask(&text).as_str(), error), ("before\n[timed out after N ms]", true));
}

/// The shell runs in the MCP core process itself, not in a worker process
/// the core starts: `$$` is the server's own pid, with the relay off (the
/// core is this process) and on (the first core runs in the relay process).
/// A hard crash, abort or self-kill in a command therefore ends the whole
/// MCP session and every call running beside it; that divergence is the
/// accepted price of removing the worker from the cold path.
#[test]
fn the_shell_runs_in_the_core_process() {
    for relay in ["off", "on"] {
        let mut c = Client::start_env(0, &[("LAJUSH_RELAY", relay)]);
        let server = c.child.id();
        for _ in 0..2 {
            let (text, error) = c.call(json!({"command": "echo $$"}));
            assert!(!error, "relay {relay}: {text}");
            assert_eq!(text.lines().next(), Some(server.to_string().as_str()), "relay {relay}: the shell is not in the core: {text}");
        }
    }
}

/// `exec` does not end the server: the program runs, its status is
/// the call's, and the next call runs. (The shell clone is a
/// subshell, so brush delegates `exec` to running the command, as it
/// did in a worker; the containment launcher's exec path is the
/// backstop for a shell that is not a subshell.)
#[test]
fn exec_does_not_end_the_server() {
    let mut c = Client::start();
    #[cfg(windows)]
    let command = "exec whoami.exe";
    #[cfg(unix)]
    let command = "exec /bin/true";
    let (text, error) = c.call(json!({"command": command}));
    assert!(!error, "{text}");
    assert!(text.contains("[exit 0"), "{text}");
    let (text, error) = c.call(json!({"command": "echo next"}));
    assert_eq!((mask(&text).as_str(), error), ("next\n[exit 0 · N ms]", false));
}

/// `trap 'kill 0' EXIT` is how many scripts end what they started. The server, and the client that started it, are in no group such a program can reach.
#[cfg(unix)]
#[test]
fn a_program_that_signals_its_group_ends_only_its_command() {
    let mut c = Client::start();
    let beside = c.start_call(json!({"command": "/bin/sleep 1; echo beside"}));
    for (command, status) in [
        ("/bin/sh -c \"trap 'kill 0' EXIT; echo bye\"", "exit 143"),
        ("/bin/sh -c 'kill -9 0'", "exit 137"),
        ("kill $$; echo no", "exit 143"),
        ("kill -9 $$", "exit 137"),
    ] {
        let (text, _) = c.call(json!({"command": command}));
        assert!(text.contains(status) && !text.contains("no\n"), "{command}: {text}");
    }
    let (text, error) = result_of(&c.reply(beside));
    assert_eq!((mask(&text).lines().next(), error), (Some("beside"), false), "{text}");
}

/// The processes whose command line has a word. @param word: the word.
#[cfg(target_os = "linux")]
fn processes_with(word: &str) -> Vec<String> {
    let folders = std::fs::read_dir("/proc").unwrap().flatten();
    let lines = folders.filter_map(|f| std::fs::read_to_string(f.path().join("cmdline")).ok());
    lines.filter(|line| line.split('\0').any(|w| w == word)).collect()
}

/// However the server ends, what its commands started ends with it, also a program whose own parent is gone or that left for a session of its own. The time tells the programs from those of any other test.
#[cfg(target_os = "linux")]
#[test]
fn no_program_outlives_the_server() {
    for (row, signal) in [None, Some(libc::SIGTERM), Some(libc::SIGHUP), Some(libc::SIGINT)].into_iter().enumerate() {
        let time = format!("7{}{row}", std::process::id());
        let commands = [
            format!("/bin/sleep {time}"),
            format!("/bin/sh -c '/bin/sleep {time} & exit'; /bin/sleep {time}"),
            format!("/bin/sleep {time} & sleep 60"),
            format!("setsid -f /bin/sleep {time}"),
        ];
        let mut c = Client::start();
        for command in &commands {
            c.start_call(json!({"command": command}));
        }
        let until = Instant::now() + Duration::from_secs(10);
        while processes_with(&time).len() < 5 {
            assert!(Instant::now() < until, "the programs did not start: {:?}", processes_with(&time));
            std::thread::sleep(Duration::from_millis(20));
        }
        match signal {
            None => c.close_stdin(),
            // SAFETY: the server is a child that has not been waited for.
            Some(signal) => assert_eq!(unsafe { libc::kill(c.child.id().try_into().unwrap(), signal) }, 0),
        }
        assert!(c.exited_within(Duration::from_secs(5)), "{signal:?}: the server is still up");
        assert_eq!(processes_with(&time), Vec::<String>::new(), "{signal:?}: left behind");
    }
}

/// No program leads the group it runs in, as under `bash -c`: one that does may not start a session.
#[cfg(target_os = "linux")]
#[test]
fn a_program_may_start_a_session() {
    let mut c = Client::start();
    let (text, _) = c.call(json!({"command": "setsid /bin/sh -c '/bin/sleep 0.3; echo waited for'"}));
    assert!(text.starts_with("waited for\n"), "{text}");
}

/// A daemon that keeps its command's output open does not hold the reply back.
#[cfg(target_os = "linux")]
#[test]
fn a_daemon_does_not_hold_the_reply() {
    let mut c = Client::start();
    let start = Instant::now();
    let (text, error) = c.call(json!({"command": "setsid -f /bin/sleep 20; echo started"}));
    assert!(!error && text.starts_with("started\n") && text.contains("background work still running"), "{text}");
    assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
}

/// Programs whose parent ends first come to the server, which leaves none of them a zombie.
#[cfg(target_os = "linux")]
#[test]
fn no_zombie_stays() {
    let mut c = Client::start();
    let (text, error) = c.call(json!({"command": "for i in 1 2 3 4 5; do /bin/sh -c '/bin/sleep 0.2 >/dev/null 2>&1 & exit'; done"}));
    assert!(!error, "{text}");
    let children = format!("/proc/{0}/task/{0}/children", c.child.id());
    let until = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&children).unwrap().trim().is_empty() {
        assert!(Instant::now() < until, "left: {}", std::fs::read_to_string(&children).unwrap());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A core that dies cannot end what it started; the relay above it does.
#[cfg(target_os = "linux")]
#[test]
fn a_core_that_dies_leaves_no_program() {
    let dir = scratch("relay_dies");
    let program = dir.join("lajush.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_lajush"), &program).unwrap();
    let mut c = Client::start_program(&program, 0, &[("LAJUSH_RELAY", "on"), ("LAJUSH_READY_MS", "10000")], None);
    let relay = c.child.id();
    let update = dir.join("lajush.exe.update");
    let mut later = std::fs::read(&program).unwrap();
    later.push(0);
    std::fs::write(&update, later).unwrap();
    std::fs::set_permissions(&update, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let time = format!("6{relay}");
    let (text, _) = c.call(json!({"command": format!("/bin/sleep {time} & setsid -f /bin/sleep {time}")}));
    assert!(text.contains("background work still running"), "{text}");
    let cores = relay_core_pids(relay);
    let [core] = cores[..] else { panic!("no core of its own: {cores:?} {:?}", c.stderr.lock().unwrap()) };
    assert_eq!(processes_with(&time).len(), 2);
    kill_pid(core);
    assert!(c.exited_within(Duration::from_secs(5)), "the relay is still up");
    assert_eq!(processes_with(&time), Vec::<String>::new(), "left behind");
}

/// The C library keeps freed memory, which makes every program the server then starts slower. The commands held 55 to 124 MiB before.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn memory_a_command_has_freed_goes_back() {
    let mut c = Client::start();
    for command in ["seq 600000 | sort -rn | tail -n 1", "seq 600000 | jq -s length", "seq 600000 | sort -u | tail -n 1"] {
        let (text, error) = c.call(json!({"command": command}));
        assert!(!error, "{command}: {text}");
    }
    let status = std::fs::read_to_string(format!("/proc/{}/status", c.child.id())).unwrap();
    let held = status.lines().find_map(|l| l.strip_prefix("RssAnon:")).unwrap().trim().trim_end_matches(" kB").parse::<u64>().unwrap();
    assert!(held < 24 * 1024, "the server holds {held} KiB after its commands");
}

/// Time a process has used, in hundredths of a second, from `/proc` (Linux). @param pid: the process.
#[cfg(target_os = "linux")]
fn time_used(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields = stat.rsplit_once(')').unwrap().1.split_whitespace().skip(11).take(2);
    fields.map(|field| field.parse::<u64>().unwrap()).sum()
}

/// A command that is busy in the server ends when its time is up: none goes on using a processor.
#[cfg(target_os = "linux")]
#[test]
fn a_timeout_ends_a_busy_command() {
    let mut c = Client::start_env(0, &[("LAJUSH_RELAY", "off")]);
    for command in [
        "while :; do :; done",
        "awk 'BEGIN { while (1); }'",
        "jq -n '[range(1e15)]'",
        "cat /dev/zero | gzip > /dev/null",
        "printf x | sed ':a; b a'",
        "(while true; do :; done) & wait",
    ] {
        let (text, error) = c.call(json!({"command": command, "timeout_ms": 300}));
        assert!(error && text.contains("timed out"), "{command}: {text}");
    }
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let before = time_used(c.child.id());
        std::thread::sleep(Duration::from_millis(500));
        let used = time_used(c.child.id()) - before;
        if used < 5 {
            break;
        }
        assert!(Instant::now() < end, "something still runs: {used} hundredths of a second used in half a second");
    }
    assert!(c.call(json!({"command": "echo next"})).0.starts_with("next\n"));
}

/// The call of a busy loop times out, and the next call runs in a fresh engine.
#[test]
fn a_busy_loop_times_out_and_the_next_call_runs() {
    let mut c = Client::start();
    let (text, error) = c.call(json!({"command": "while true; do :; done", "timeout_ms": 500}));
    assert!(error && text.contains("timed out"), "{text}");
    let (text, error) = c.call(json!({"command": "echo next"}));
    assert_eq!((mask(&text).as_str(), error), ("next\n[exit 0 · N ms]", false));
}

/// A timeout ends the external programs a command started, including
/// a background descendant, so nothing it left writes later.
#[test]
fn a_timeout_ends_external_descendants() {
    let dir = scratch("timeout_tree");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start();
    let (text, error) = c.call(json!({"command": "(sleep 2; echo > late) & sleep 10", "cwd": cwd, "timeout_ms": 500}));
    assert!(error && text.contains("timed out"), "{text}");
    std::thread::sleep(Duration::from_secs(3));
    assert!(!dir.join("late").exists(), "a descendant of the timed-out command went on running");
    let (text, _) = c.call(json!({"command": "echo next"}));
    assert!(text.starts_with("next\n"), "{text}");
}

/// Ending a timed-out command's program wakes the shell waiting for it, which must not go on to the next step.
#[test]
fn a_timed_out_command_runs_no_next_step() {
    let root = scratch("next_step");
    let mut c = Client::start();
    let mut dirs = Vec::new();
    for _ in 0..4 {
        let mut calls = Vec::new();
        for _ in 0..4 {
            let dir = root.join(dirs.len().to_string());
            std::fs::create_dir(&dir).unwrap();
            calls.push(
                c.start_call(json!({"command": "echo > first; sleep 30; echo > late", "cwd": dir.to_str().unwrap(), "timeout_ms": 1000})),
            );
            dirs.push(dir);
        }
        for call in calls {
            let (text, error) = result_of(&c.reply(call));
            assert!(error && text.contains("timed out"), "{text}");
        }
    }
    std::thread::sleep(Duration::from_millis(500));
    for dir in dirs {
        assert!(dir.join("first").exists() && !dir.join("late").exists(), "the next step ran, or the command never started: {dir:?}");
    }
}

#[test]
fn cwd_is_used() {
    let dir = scratch("cwd");
    std::fs::write(dir.join("here.txt"), "x").unwrap();
    let mut c = Client::start();
    let (text, _) = c.call(json!({"command": "ls", "cwd": dir.to_str().unwrap()}));
    assert!(text.starts_with("here.txt\n"), "{text}");
}

#[test]
fn bad_arguments_are_tool_errors_naming_the_field() {
    let mut c = Client::start();
    for (arguments, field) in [
        (json!({"command": "true", "timeout_ms": 0}), "timeout_ms"),
        (json!({"command": "true", "timeout_ms": 86400001}), "timeout_ms"),
        (json!({"command": "true", "timeout_ms": "soon"}), "timeout_ms"),
        (json!({"command": "true", "bogus": 1}), "bogus"),
        (json!({}), "command"),
    ] {
        let (text, error) = c.call(arguments.clone());
        assert!(error && text.contains(field), "{arguments}: {text}");
    }
}

#[test]
fn an_unknown_tool_is_a_protocol_error() {
    let mut c = Client::start();
    let reply = c.request("tools/call", json!({"name": "nope", "arguments": {}}));
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
}

#[test]
fn a_cancelled_call_stops_and_frees_the_session() {
    let dir = scratch("cancel");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start();
    let id = c.start_call(json!({"command": "echo > started; sleep 2; echo > late; sleep 10", "cwd": cwd}));
    wait_for_file(&dir.join("started"));
    let start = Instant::now();
    c.notify("notifications/cancelled", json!({"requestId": id, "reason": "test"}));
    // No reply comes for a cancelled request; the next call shows the session is free.
    let (text, _) = c.call(json!({"command": "echo next"}));
    assert!(text.starts_with("next\n"), "{text}");
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    std::thread::sleep(Duration::from_secs(3).saturating_sub(start.elapsed()));
    assert!(!dir.join("late").exists(), "the cancelled command went on running");
}

#[test]
fn a_call_cancelled_while_queued_never_runs() {
    let dir = scratch("queued");
    let cwd = dir.to_str().unwrap();
    // One call at a time, so the second call waits in the queue.
    let mut c = Client::start_env(0, &[("LAJUSH_MAX_CALLS", "1")]);
    let first = c.start_call(json!({"command": "echo $$ > started; sleep 2", "cwd": cwd}));
    wait_for_file(&dir.join("started"));
    let queued = c.start_call(json!({"command": "echo > queued", "cwd": cwd}));
    std::thread::sleep(Duration::from_millis(200));
    c.notify("notifications/cancelled", json!({"requestId": queued, "reason": "test"}));
    let (_, error) = result_of(&c.reply(first));
    assert!(!error);
    // The shell is the server process itself, before and after: a
    // cancelled queued call stops nothing that was running.
    let pid = std::fs::read_to_string(dir.join("started")).unwrap();
    let (text, _) = c.call(json!({"command": "echo $$"}));
    assert!(text.starts_with(&pid), "shell pid changed: {pid:?} then {text:?}");
    assert_eq!(pid.trim(), c.child.id().to_string(), "the shell is not the server: {pid:?}");
    assert!(!dir.join("queued").exists(), "a cancelled queued call ran");
}

#[test]
fn closing_stdin_mid_call_ends_the_server_and_its_tree() {
    let dir = scratch("gone");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start();
    c.start_call(json!({"command": "echo $$ > pid; (sleep 2 && echo > late) & sleep 30", "cwd": cwd}));
    wait_for_file(&dir.join("pid"));
    let pid: u32 = std::fs::read_to_string(dir.join("pid")).unwrap().trim().parse().unwrap();
    let start = Instant::now();
    c.close_stdin();
    assert!(c.exited_within(Duration::from_secs(3)), "server still up after {:?}", start.elapsed());
    assert_eq!(pid, c.child.id(), "the shell was not the server process");
    assert!(!alive(pid), "server {pid} still alive after exiting");
    std::thread::sleep(Duration::from_secs(3).saturating_sub(start.elapsed()));
    assert!(!dir.join("late").exists(), "background work outlived the server");
}

#[test]
fn closing_stdin_after_a_background_call_ends_that_work() {
    let dir = scratch("bg");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start();
    let (text, _) = c.call(json!({"command": "(sleep 2; echo > late) >/dev/null 2>&1 &", "cwd": cwd}));
    assert!(text.contains("background work still running"), "{text}");
    let start = Instant::now();
    c.close_stdin();
    assert!(c.exited_within(Duration::from_secs(3)));
    std::thread::sleep(Duration::from_secs(3).saturating_sub(start.elapsed()));
    assert!(!dir.join("late").exists(), "background work outlived the server");
}

#[test]
fn finished_commands_are_clean_with_no_drain_wait() {
    // With no drain wait, a pipe reader not yet scheduled made a finished
    // command look like it left work running, about 1 call in 400. These
    // counts caught it in about 98% of runs.
    let dir = scratch("drain");
    std::fs::write(dir.join("f.txt"), "x\n").unwrap();
    let cwd = dir.to_str().unwrap();
    // The cache off: once f.txt is old enough an answer kept over it would
    // be marked so, which is not what this counts.
    let mut c = Client::start_env(0, &[("LAJUSH_DRAIN_MS", "0"), ("LAJUSH_CACHE", "off")]);
    for i in 0..1500 {
        let (text, _) = c.call(json!({"command": "echo hi"}));
        assert_eq!(mask(&text), "hi\n[exit 0 · N ms]", "echo call {i}");
    }
    for i in 0..200 {
        let (text, _) = c.call(json!({"command": "cat -n f.txt", "cwd": cwd}));
        assert_eq!(mask(&text), "     1\tx\n[exit 0 · N ms]", "cat call {i}");
    }
}

#[cfg(windows)]
#[test]
fn works_without_a_console() {
    let mut c = Client::start_with(DETACHED_PROCESS, "50");
    let (text, error) = c.call(json!({"command": "echo hi"}));
    assert_eq!((mask(&text).as_str(), error), ("hi\n[exit 0 · N ms]", false));
}

/// A code page belongs to a console, so the second program sees the one the first set only if they share it.
#[cfg(windows)]
#[test]
fn programs_share_a_console_when_the_server_has_none() {
    let mut c = Client::start_with(DETACHED_PROCESS, "50");
    let (text, error) = c.call(json!({"command": "chcp.com 65001 >/dev/null; chcp.com | grep -o 65001"}));
    assert_eq!((mask(&text).as_str(), error), ("65001\n[exit 0 · N ms]", false));
}

#[test]
fn calls_sent_together_run_together() {
    let dir = scratch("together");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start();
    // The first call ends only once the second has run: one at a time, it
    // would wait out its whole timeout.
    let waiting = c.start_call(json!({"command": AWAIT_GO, "cwd": cwd, "timeout_ms": 15000}));
    let (text, error) = c.call(json!({"command": "echo > go; echo made", "cwd": cwd}));
    assert_eq!((mask(&text).as_str(), error), ("made\n[exit 0 · N ms]", false));
    let (text, error) = result_of(&c.reply(waiting));
    assert_eq!((mask(&text).as_str(), error), ("went\n[exit 0 · N ms]", false));
}

#[test]
fn calls_past_the_limit_wait_their_turn() {
    let dir = scratch("limit");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start_env(0, &[("LAJUSH_MAX_CALLS", "1")]);
    let waiting = c.start_call(json!({"command": AWAIT_GO, "cwd": cwd, "timeout_ms": 1500}));
    let maker = c.start_call(json!({"command": "echo > go; echo made", "cwd": cwd}));
    let (text, error) = result_of(&c.reply(waiting));
    assert_eq!((mask(&text).as_str(), error), ("[timed out after N ms]", true));
    let (text, _) = result_of(&c.reply(maker));
    assert_eq!(mask(&text), "made\n[exit 0 · N ms]");
}

#[test]
fn a_bad_call_limit_stops_the_server() {
    let out = Command::new(env!("CARGO_BIN_EXE_lajush")).arg("mcp").env("LAJUSH_MAX_CALLS", "0").stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("LAJUSH_MAX_CALLS=0"), "{out:?}");
}

#[test]
fn cancelling_one_running_call_leaves_the_other() {
    let dir = scratch("cancel_one");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start();
    let doomed = c.start_call(json!({"command": "echo > a; sleep 2; echo > late; sleep 10", "cwd": cwd}));
    let kept = c.start_call(json!({"command": format!("echo > b; {AWAIT_GO}"), "cwd": cwd}));
    wait_for_file(&dir.join("a"));
    wait_for_file(&dir.join("b"));
    c.notify("notifications/cancelled", json!({"requestId": doomed, "reason": "test"}));
    std::fs::write(dir.join("go"), "").unwrap();
    let (text, error) = result_of(&c.reply(kept));
    assert_eq!((mask(&text).as_str(), error), ("went\n[exit 0 · N ms]", false));
    std::thread::sleep(Duration::from_secs(3));
    assert!(!dir.join("late").exists(), "the cancelled command went on running");
}

#[test]
fn closing_stdin_stops_every_running_call() {
    let dir = scratch("gone_all");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start();
    c.start_call(json!({"command": "echo $$ > one; sleep 30", "cwd": cwd}));
    c.start_call(json!({"command": "echo $$ > two; sleep 30", "cwd": cwd}));
    wait_for_file(&dir.join("one"));
    wait_for_file(&dir.join("two"));
    let pids: Vec<u32> = ["one", "two"].iter().map(|f| std::fs::read_to_string(dir.join(f)).unwrap().trim().parse().unwrap()).collect();
    c.close_stdin();
    assert!(c.exited_within(Duration::from_secs(3)), "server still up");
    assert!(pids.iter().all(|pid| *pid == c.child.id()), "the shells were not the server process: {pids:?}");
    for pid in pids {
        assert!(!alive(pid), "server {pid} still alive after exiting");
    }
}

#[test]
fn a_batch_runs_its_commands_side_by_side_and_reports_them_in_order() {
    let dir = scratch("batch");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start();
    let (text, error) = c.batch(json!({
        "commands": [AWAIT_GO, "echo > go; echo made", "echo oops >&2; exit 4"],
        "cwd": cwd,
        "timeout_ms": 15000
    }));
    let want = format!(
        "[1] {AWAIT_GO}\nwent\n[exit 0]\n\
         [2] echo > go; echo made\nmade\n[exit 0]\n\
         [3] echo oops >&2; exit 4\n[stderr]\noops\n[exit 4]\n\
         [batch: 3 commands, 2 exited 0 · N ms]"
    );
    assert_eq!((mask_all(&text), error), (want, false));
}

#[test]
fn a_failing_batch_is_an_error_and_fail_fast_skips_what_waits() {
    let dir = scratch("batch_fail");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start_env(0, &[("LAJUSH_MAX_CALLS", "1")]);
    let (text, error) = c.batch(json!({"commands": ["exit 1", "echo > ran"], "cwd": cwd, "fail_fast": true}));
    let want = "[1] exit 1\n[exit 1]\n\
                [2] echo > ran\n[not run: an earlier command failed]\n\
                [batch: 2 commands, 0 exited 0 · N ms]";
    assert_eq!((mask_all(&text).as_str(), error), (want, true));
    assert!(!dir.join("ran").exists());
    for (arguments, field) in [
        (json!({"commands": []}), "commands"),
        (json!({"commands": "ls"}), "commands"),
        (json!({"commands": ["ls", 1]}), "commands"),
        (json!({"commands": ["ls"], "fail_fast": "yes"}), "fail_fast"),
        (json!({"commands": ["ls"], "timeout_ms": 0}), "timeout_ms"),
        (json!({"commands": ["ls"], "bogus": 1}), "bogus"),
    ] {
        let (text, error) = c.batch(arguments.clone());
        assert!(error && text.contains(field), "{arguments}: {text}");
    }
}

#[test]
fn after_orders_commands_and_skips_those_waiting_on_a_failure() {
    let dir = scratch("batch_after");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start();
    let (text, error) = c.batch(json!({
        "commands": ["sleep 1; echo a > f.txt", "cat f.txt", "exit 2", "echo > never", "echo free", "echo > nor"],
        "after": [[], [1], [], [3], [], [4]],
        "cwd": cwd
    }));
    let want = "[1] sleep 1; echo a > f.txt\n[exit 0]\n\
                [2] cat f.txt\na\n[exit 0]\n\
                [3] exit 2\n[exit 2]\n\
                [4] echo > never\n[not run: command 3 did not exit 0]\n\
                [5] echo free\nfree\n[exit 0]\n\
                [6] echo > nor\n[not run: command 4 did not exit 0]\n\
                [batch: 6 commands, 3 exited 0 · N ms]";
    assert_eq!((mask_all(&text).as_str(), error), (want, false));
    assert!(!dir.join("never").exists() && !dir.join("nor").exists());
    for after in [json!("1"), json!([1]), json!([[0]]), json!([[1]]), json!([[], [2]]), json!([[], [], []]), json!([["1"]])] {
        let (text, error) = c.batch(json!({"commands": ["true", "true"], "after": after.clone()}));
        assert!(error && text.contains("after"), "{after}: {text}");
    }
}

#[test]
fn a_cancelled_batch_stops_every_command() {
    let dir = scratch("batch_cancel");
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start();
    let id = c.start_batch(json!({
        "commands": ["echo > a; sleep 2; echo > late_a; sleep 10", "echo > b; sleep 2; echo > late_b; sleep 10"],
        "cwd": cwd
    }));
    wait_for_file(&dir.join("a"));
    wait_for_file(&dir.join("b"));
    c.notify("notifications/cancelled", json!({"requestId": id, "reason": "test"}));
    let (text, _) = c.call(json!({"command": "echo next"}));
    assert!(text.starts_with("next\n"), "{text}");
    std::thread::sleep(Duration::from_secs(3));
    assert!(!dir.join("late_a").exists() && !dir.join("late_b").exists(), "a cancelled batch command went on running");
}

#[test]
fn tools_ask_claude_code_to_load_them_up_front_and_take_their_answers_whole() {
    let mut c = Client::start();
    let reply = c.request("tools/list", json!({}));
    for tool in reply["result"]["tools"].as_array().unwrap_or_else(|| panic!("{reply}")) {
        assert_eq!(tool["_meta"], json!({"anthropic/alwaysLoad": true, "anthropic/maxResultSizeChars": 200_000}), "{tool}");
    }
}

#[test]
fn replies_leave_out_terminal_decoration() {
    let mut c = Client::start();
    let mut bad = Vec::new();
    for (command, want) in [
        (r"printf '\033[31mred\033[0m plain\n'", "red plain\n[exit 0 · N ms]"),
        (r"printf 'get 10%%\rget 50%%\rget 100%%\n'", "get 100%\n[exit 0 · N ms]"),
        (r"printf 'abcdef\rxy\n'", "xy\n[exit 0 · N ms]"),
        (r"printf 'abcdef\r\033[Kxy\n'", "xy\n[exit 0 · N ms]"),
        (r"printf 'a\r\nb\r\n'", "a\r\nb\r\n[exit 0 · N ms]"),
        (r"printf '\033]0;title\007x\n'", "x\n[exit 0 · N ms]"),
        (r"printf '\033[1mbold\033[0m\n' >&2", "[stderr]\nbold\n[exit 0 · N ms]"),
        (r"printf '\033[1mx\n' | od -c | head -1", "0000000 033   [   1   m   x  \\n\n[exit 0 · N ms]"),
    ] {
        let (text, _) = c.call(json!({"command": command}));
        if mask(&text) != want {
            bad.push(format!("{command}\n  want: {want:?}\n  got:  {:?}", mask(&text)));
        }
    }
    let (text, _) = c.batch(json!({"commands": [r"printf '\033[1mb\033[0m\n'"]}));
    if !text.contains("\nb\n[exit 0]") {
        bad.push(format!("run_batch\n  got: {text:?}"));
    }
    assert!(bad.is_empty(), "{} of 9 differ:\n{}", bad.len(), bad.join("\n"));
}

/// The marker a long output's cut leaves, and the file it names.
fn spill_marker(text: &str) -> (String, PathBuf) {
    let start = text.find("\n[... ").unwrap_or_else(|| panic!("no cut in {text:?}"));
    let line = &text[start + 1..start + 1 + text[start + 1..].find('\n').unwrap()];
    let (_, quoted) = line.split_once(" \"").unwrap_or_else(|| panic!("no path in {line:?}"));
    let path = quoted.split_once('"').unwrap().0;
    assert!(!path.contains('\\'), "{path}");
    (line.to_owned(), PathBuf::from(path))
}

/// The output kept before and after a reply's cut, without the status line.
fn kept_ends(text: &str) -> (&str, &str) {
    let start = text.find("\n[... ").unwrap_or_else(|| panic!("no cut in {text:?}"));
    let after = &text[start + 1..];
    let after = &after[after.find("...]\n").unwrap_or_else(|| panic!("no marker end in {text:?}")) + 5..];
    (&text[..start + 1], &after[..after.rfind("\n[").unwrap_or(0) + 1])
}

/// Output past the cap keeps whole lines from its start and end, at most half the cap each, names the lines cut and the command that prints as many of them as a reply shows whole, and keeps all of it in a file.
/// The file is still there after the server ends (#54). Overwritten progress lines are dropped before the cap is counted.
#[test]
fn long_output_is_cut_by_lines_and_kept_whole_in_a_file() {
    let dir = scratch("spill");
    let dir_text = dir.to_str().unwrap();
    // Repeats here are cut again, not answered from the cache or named in a note.
    let vars = [("LAJUSH_OUTPUT_DIR", dir_text), ("LAJUSH_OUTPUT_CAP", "1000"), ("LAJUSH_CACHE", "off"), ("LAJUSH_SAME_MIN", "off")];
    let mut c = Client::start_env(0, &vars);
    let full: String = (1..=2000).map(|i| format!("{i}\n")).collect();
    let (text, error) = c.call(json!({"command": "seq 1 2000"}));
    assert!(!error && text.starts_with("1\n2\n") && mask(&text).ends_with("\n2000\n[exit 0 · N ms]"), "{text}");
    let (head, tail) = kept_ends(&text);
    assert!(head.len() <= 500 && tail.len() <= 500, "{} and {} bytes kept", head.len(), tail.len());
    let (line, path) = spill_marker(&text);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), full, "{line}");
    assert!(path.starts_with(&dir), "{}", path.display());
    let range = line.strip_prefix("[... lines ").and_then(|r| r.split_once(" of 2000 cut")).map(|(r, _)| r.to_owned());
    let (a, b) = range.as_deref().and_then(|r| r.split_once('-')).unwrap_or_else(|| panic!("{line}"));
    let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
    assert_eq!(head, (1..a).map(|i| format!("{i}\n")).collect::<String>(), "{line}");
    assert_eq!(tail, (b + 1..=2000).map(|i| format!("{i}\n")).collect::<String>(), "{line}");
    let slashed = path.to_str().unwrap();
    let last = line.split_once(" next: ").and_then(|(r, _)| r.rsplit_once('-')).unwrap_or_else(|| panic!("{line}")).1;
    assert_eq!(line, format!("[... lines {a}-{b} of 2000 cut, {a}-{last} next: sed -n '{a},{last}p' \"{slashed}\" ...]"));
    // One line longer than the cap: cut by bytes.
    let (text, _) = c.call(json!({"command": "printf '%05000d\\n' 7"}));
    let (line, path) = spill_marker(&text);
    assert!(line.starts_with("[... bytes ") && line.contains(" of 5001 cut"), "{line}");
    assert_eq!(std::fs::read(&path).unwrap().len(), 5001);
    // A progress display that overwrites one line is not cut.
    let (text, _) = c.call(json!({"command": "for i in $(seq 1 3000); do printf '\\rprogress %d' $i; done; echo"}));
    assert_eq!(mask(&text), "progress 3000\n[exit 0 · N ms]");
    // A batch gives each command its share, cut once, with its own file.
    let (text, _) = c.batch(json!({"commands": ["seq 1 2000", "echo x"]}));
    assert_eq!(text.matches("\n[... ").count(), 1, "{text}");
    let (_, path) = spill_marker(&text);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
    c.close_stdin();
    assert!(c.exited_within(Duration::from_secs(10)));
    // #54: the files replies named survive the server, so a pointer from
    // an earlier session still reads; a later sweep bounds them.
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
    assert!(!left.is_empty(), "kept files went with the server");
    assert!(left.iter().any(|e| std::fs::read_to_string(e.path()).is_ok_and(|t| t == full)), "{left:?}");
}

/// By default an output of up to 30,000 bytes comes back whole. Of a longer one 8,000 bytes do, and reading on with the command its cut names takes no more calls than its size asks for.
#[test]
fn an_answer_is_whole_and_so_is_every_part_asked_for_next() {
    let dir = scratch("whole");
    std::fs::write(dir.join("f.txt"), (1..=20_000).map(|i| format!("line {i}\n")).collect::<String>()).unwrap();
    let mut c = Client::start_env(0, &[("LAJUSH_OUTPUT_DIR", dir.join("kept").to_str().unwrap())]);
    // @param command: the command line.
    let mut call = |command: &str| {
        let (text, _) = c.call(json!({"command": command, "cwd": dir.to_str().unwrap()}));
        text[..text.rfind("[exit 0").unwrap_or_else(|| panic!("{text}"))].to_owned()
    };
    let all = std::fs::read_to_string(dir.join("f.txt")).unwrap();
    // @param from: the first line. @param to: the last line.
    let lines = |from: usize, to: usize| all.split_inclusive('\n').skip(from - 1).take(to + 1 - from).collect::<String>();
    for (command, whole) in [("head -c 30000 f.txt", &all[..30_000]), ("head -n 2000 f.txt", &lines(1, 2000))] {
        assert_eq!(call(command).trim_end(), whole.trim_end(), "{command}");
    }
    let text = call("cat f.txt");
    let (head, tail) = (text.split_once("[... ").unwrap().0, text.split_once(" ...]\n").unwrap().1);
    assert!(text.len() < 8_300 && head.len() <= 4_000 && tail.len() <= 4_000, "{} bytes", text.len());
    let (line, _) = spill_marker(&text);
    let numbers: Vec<usize> = line.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect();
    let (first, end, step) = (numbers[0], numbers[1], numbers[4] + 1 - numbers[3]);
    let command = line.split_once(" next: ").unwrap().1.strip_suffix(" ...]").unwrap();
    let (mut read, mut calls, mut from) = (head.to_owned(), 0, first);
    while from <= end {
        let to = (from + step - 1).min(end);
        let part = call(&command.replace(&format!("'{first},{}p'", first + step - 1), &format!("'{from},{to}p'")));
        assert_eq!(part, lines(from, to), "lines {from}-{to}");
        read.push_str(&part);
        (calls, from) = (calls + 1, to + 1);
    }
    assert_eq!(read + tail, all);
    assert_eq!(calls, all.len().div_ceil(29_000));
}

/// Lines that only say that a step went well are counted, in an output too
/// long to be taken in at a glance; the first one stays, and every other line.
#[test]
fn routine_lines_are_counted() {
    let dir = scratch("folded");
    // @param from: the first test's number.
    let passed = |from: usize| (from..from + 300).map(|i| format!("test a::t{i} ... ok\n")).collect::<String>();
    let all = format!("{}test a::bad ... FAILED\n{}test result: FAILED\n", passed(0), passed(300));
    std::fs::write(dir.join("f.txt"), &all).unwrap();
    let vars = [("LAJUSH_OUTPUT_DIR", dir.join("kept").to_str().unwrap().to_owned()), ("LAJUSH_FOLD", "off".to_owned())];
    let vars = vars.each_ref().map(|(name, value)| (*name, value.as_str()));
    let ask = json!({"command": "cat f.txt", "cwd": dir.to_str().unwrap()});
    let (text, _) = Client::start_env(0, &vars[..1]).call(ask.clone());
    let (line, path) = spill_marker(&text);
    assert_eq!(line, format!("[... 299 more lines like it; all output in \"{}\" ...]", path.to_str().unwrap()));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), all);
    let want = format!(
        "test a::t0 ... ok\n{line}\ntest a::bad ... FAILED\ntest a::t300 ... ok\n[... 299 more lines like it ...]\n\
         test result: FAILED\n[exit 0 · N ms]"
    );
    assert_eq!(mask(&text), want);
    let (text, _) = Client::start_env(0, &vars).call(ask);
    assert_eq!(mask(&text), format!("{all}[exit 0 · N ms]"));
}

/// The file that search hits in a row are in, and the folder that names in a row are in, are said once above them; what goes to a pipe or a file is as it was, and `LAJUSH_FOLD=off` shows it all.
#[test]
fn a_name_that_lines_share_is_said_once() {
    let dir = scratch("grouped");
    std::fs::create_dir_all(dir.join("some/long/folder")).unwrap();
    let text = (0..90).map(|i| format!("let value_{i} = {i};\n")).collect::<String>();
    std::fs::write(dir.join("some/long/folder/first.rs"), &text).unwrap();
    std::fs::write(dir.join("some/long/folder/second.rs"), &text).unwrap();
    for i in 0..150 {
        std::fs::write(dir.join(format!("some/long/folder/name-{i}.txt")), "").unwrap();
    }
    let note = "[each line under a heading was printed with that heading in front of it, up to the next blank line]";
    // @param name: the file.
    let hits = |name: &str| (0..90).map(|i| format!("{name}{}:let value_{i} = {i};\n", i + 1)).collect::<String>();
    let (first, second) = ("some/long/folder/first.rs:", "some/long/folder/second.rs:");
    let search = "grep -n value some/long/folder/first.rs some/long/folder/second.rs";
    // @param command: the command line.
    let ask = |command: &str| json!({"command": command, "cwd": dir.to_str().unwrap()});
    let mut c = Client::start_env(0, &[]);
    let (text, _) = c.call(ask(search));
    assert_eq!(mask(&text), format!("{note}\n{first}\n{}\n{second}\n{}[exit 0 · N ms]", hits(""), hits("")));
    let (text, _) = c.call(ask(&format!("{search} > out.txt; {search} | cmp - out.txt; wc -c < out.txt")));
    assert_eq!(mask(&text), format!("{}\n[exit 0 · N ms]", hits(first).len() + hits(second).len()));
    let (text, _) = c.call(ask("ls -d some/long/folder/*.txt | sort -V"));
    let names = (0..150).map(|i| format!("name-{i}.txt\n")).collect::<String>();
    assert_eq!(mask(&text), format!("{note}\nsome/long/folder/\n{names}[exit 0 · N ms]"));
    let (text, _) = Client::start_env(0, &[("LAJUSH_FOLD", "off")]).call(ask(search));
    assert_eq!(mask(&text), format!("{}{}[exit 0 · N ms]", hits(first), hits(second)));
}

/// The commands of a batch share one reply: those that fit stay whole, and
/// the longest are cut until all of them do.
#[test]
fn a_batch_cuts_only_its_longest_outputs() {
    let dir = scratch("batch_fit");
    let mut c = Client::start_env(0, &[("LAJUSH_OUTPUT_DIR", dir.to_str().unwrap())]);
    let small = (1..=2000).map(|i| format!("{i}\n")).collect::<String>();
    let (text, _) = c.batch(json!({"commands": ["seq 1 2000", "seq 100001 104000", "seq 1 2000 >&2", "seq 100001 101000", "echo x"]}));
    assert_eq!(text.matches("\n[... lines ").count(), 1, "{text}");
    assert_eq!(text.matches(&small).count(), 2, "{text}");
    assert!(text.len() < 48_000 + 500 && text.contains("\nx\n"), "{} bytes", text.len());
    let long = format!("echo {}\necho y", "a".repeat(200));
    let (text, _) = c.batch(json!({"commands": [long]}));
    assert!(text.starts_with(&format!("[1] echo {}…\n{}\ny\n", "a".repeat(95), "a".repeat(200))), "{text}");
}

/// A file that would pass `LAJUSH_OUTPUT_FILE_CAP` keeps only its first
/// bytes, and the marker says so; bad values stop the server.
#[test]
fn the_output_file_is_bounded() {
    let dir = scratch("spill_cap");
    let mut c = Client::start_env(
        0,
        &[("LAJUSH_OUTPUT_DIR", dir.to_str().unwrap()), ("LAJUSH_OUTPUT_CAP", "1000"), ("LAJUSH_OUTPUT_FILE_CAP", "5000")],
    );
    let (text, _) = c.call(json!({"command": "seq 1 2000"}));
    let (line, path) = spill_marker(&text);
    assert!(line.contains("the first 5000 bytes are in"), "{line}");
    assert_eq!(std::fs::read(&path).unwrap().len(), 5000);
    let file = dir.join("a-file");
    std::fs::write(&file, "x").unwrap();
    let bad = [("LAJUSH_OUTPUT_FILE_CAP", "lots"), ("LAJUSH_OUTPUT_FILE_CAP", "0"), ("LAJUSH_OUTPUT_DIR", file.to_str().unwrap())];
    for (name, value) in bad {
        let out = Command::new(env!("CARGO_BIN_EXE_lajush")).arg("mcp").env(name, value).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{name}={value}");
        assert!(String::from_utf8_lossy(&out.stderr).contains(name), "{out:?}");
    }
}

/// The note a repeated output gets instead of the output, and the file it
/// names: `[same output as …: … in "<path>" …]`.
fn same_note(text: &str) -> Option<(String, PathBuf)> {
    let start = text.find("[same output as ")?;
    let line = text[start..].lines().next()?;
    let path = line.split_once(" \"")?.1.split_once('"')?.0;
    assert!(!path.contains('\\'), "{path}");
    Some((line.to_owned(), PathBuf::from(path)))
}

/// An output the same command in the same folder gave last time, past `LAJUSH_SAME_MIN` bytes (4096 by default), is not sent again: a note names a file holding it. Asked for once more after that, it is sent.
/// The command still runs every time. A cut output counts as the same only when all of it is.
#[test]
fn a_repeated_output_is_named_not_sent_again() {
    let dir = scratch("same");
    let out = scratch("same_out");
    let vars =
        [("LAJUSH_OUTPUT_DIR", out.to_str().unwrap()), ("LAJUSH_OUTPUT_CAP", "4000"), ("LAJUSH_CACHE", "off"), ("LAJUSH_SAME_MIN", "1024")];
    let mut c = Client::start_env(0, &vars);
    let cwd = dir.to_str().unwrap();
    let mut call = |command: &str| c.call(json!({"command": command, "cwd": cwd})).0;
    let seq500: String = (1..=500).map(|i| format!("{i}\n")).collect();
    let mut bad = Vec::new();
    let mut expect = |what: &str, text: &str, noted: bool| {
        if same_note(text).is_some() != noted {
            bad.push(format!("{what}: {}", &text[..text.len().min(300)]));
        }
    };

    let first = call("seq 1 500");
    expect("first run", &first, false);
    let second = call("seq 1 500");
    expect("second run", &second, true);
    if let Some((line, path)) = same_note(&second) {
        assert_eq!(std::fs::read_to_string(&path).unwrap(), seq500, "{line}");
        assert!(mask(&second).ends_with("]\n[exit 0 · N ms]") && second.lines().count() == 2, "{second}");
        let ago = line.strip_prefix("[same output as ").and_then(|r| r.split_once(" s ago")).map(|(n, _)| n);
        assert!(ago.is_some_and(|n| n.parse::<u64>().is_ok()), "{line}");
        assert!(line.ends_with(&format!(" s ago: 500 lines, 1892 bytes, in \"{}\"]", path.display())), "{line}");
    }
    let third = call("seq 1 500");
    expect("third run", &third, false);
    assert!(third.starts_with(&seq500), "{third}");
    expect("fourth run", &call("seq 1 500"), true);
    expect("fifth run", &call("seq 1 500"), false);

    std::fs::write(dir.join("f.txt"), "a".repeat(2000)).unwrap();
    expect("a file's first read", &call("cat f.txt"), false);
    expect("the same file again", &call("cat f.txt"), true);
    std::fs::write(dir.join("f.txt"), "b".repeat(2000)).unwrap();
    let changed = call("cat f.txt");
    expect("the file changed", &changed, false);
    assert!(changed.starts_with("bbb"), "{changed}");

    expect("short", &call("echo hi"), false);
    expect("short again", &call("echo hi"), false);
    expect("status 1", &call("seq 1 500; test -e flag"), false);
    std::fs::write(dir.join("flag"), "").unwrap();
    expect("status 0", &call("seq 1 500; test -e flag"), false);

    // Cut, with the same first and last lines but a different middle.
    let middle = "n=$(cat n.txt 2>/dev/null || echo 0); echo $((n+1)) > n.txt; seq 1 3000 | sed \"1500s/.*/x$n/\"";
    expect("middle 1", &call(middle), false);
    expect("middle 2", &call(middle), false);
    // Cut and all the same.
    expect("cut 1", &call("seq 1 3000"), false);
    let cut = call("seq 1 3000");
    expect("cut 2", &cut, true);
    if let Some((line, path)) = same_note(&cut) {
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 3000, "{line}");
    }

    // A cut stdout's note leaves stderr that was not cut in the reply.
    let warned = "seq 1 3000; echo warn >&2";
    expect("warn 1", &call(warned), false);
    let warn = call(warned);
    expect("warn 2", &warn, true);
    assert!(warn.contains("]\n[stderr]\nwarn\n[exit 0 · "), "{warn}");

    // Another folder is another command; a batch counts as calls do.
    expect("no cwd", &c.call(json!({"command": "seq 1 500"})).0, false);
    let (batch, _) = c.batch(json!({"commands": ["seq 1 500", "echo x"], "cwd": cwd}));
    expect("batch", &batch, true);
    assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), bad.join("\n"));
    assert!(batch.contains("[1] seq 1 500\n[same output as "), "{batch}");

    // Turned off, and a bad value.
    let mut c = Client::start_env(0, &[("LAJUSH_OUTPUT_DIR", out.to_str().unwrap()), ("LAJUSH_SAME_MIN", "off")]);
    c.call(json!({"command": "seq 1 500", "cwd": cwd}));
    let (text, _) = c.call(json!({"command": "seq 1 500", "cwd": cwd}));
    assert!(same_note(&text).is_none() && text.starts_with("1\n2\n"), "{text}");
    let name = "LAJUSH_SAME_MIN";
    for value in ["lots", "0", ""] {
        let out = Command::new(env!("CARGO_BIN_EXE_lajush")).arg("mcp").env(name, value).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{name}={value}");
        assert!(String::from_utf8_lossy(&out.stderr).contains(name), "{out:?}");
    }
}

/// When the same command in the same folder gives a different stdout, of at
/// least `LAJUSH_SAME_MIN` bytes, the reply holds only the lines that
/// changed, as unified-diff hunks with two lines around each, under a line
/// naming a file that holds all of it. Where the hunks would not be under
/// half the output, it is sent whole. `LAJUSH_DELTA=off` sends it whole.
#[test]
fn a_changed_output_is_sent_as_the_lines_that_changed() {
    let dir = scratch("delta");
    let out = scratch("delta_out");
    let lines = |changed: usize| -> String {
        (1..=300).map(|i| if i == changed { "changed\n".to_owned() } else { format!("line {i}\n") }).collect()
    };
    let vars = [("LAJUSH_OUTPUT_DIR", out.to_str().unwrap()), ("LAJUSH_CACHE", "off"), ("LAJUSH_SAME_MIN", "1024")];
    let mut c = Client::start_env(0, &vars);
    let cwd = dir.to_str().unwrap();
    let mut call = |command: &str| c.call(json!({"command": command, "cwd": cwd})).0;

    std::fs::write(dir.join("f.txt"), lines(0)).unwrap();
    let first = call("cat f.txt");
    assert!(first.starts_with("line 1\nline 2\n"), "{first}");
    std::fs::write(dir.join("f.txt"), lines(150)).unwrap();
    let second = call("cat f.txt");
    let head = second.lines().next().unwrap();
    assert!(head.starts_with("[stdout changed since "), "{second}");
    let path = head.split_once(" \"").unwrap().1.split_once('"').unwrap().0;
    assert!(!path.contains('\\'), "{path}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), lines(150), "{head}");
    assert!(head.ends_with(&format!(" s ago; all 300 lines in \"{path}\"; changed lines:]")), "{head}");
    let hunk = "@@ -148,5 +148,5 @@\n line 148\n line 149\n-line 150\n+changed\n line 151\n line 152\n";
    assert_eq!(mask(&second), format!("{head}\n{hunk}[exit 0 · N ms]"));

    // The same again is the same-output note; a change everywhere is sent whole.
    let third = call("cat f.txt");
    assert!(same_note(&third).is_some(), "{third}");
    std::fs::write(dir.join("f.txt"), lines(0).replace("line", "LINE")).unwrap();
    let whole = call("cat f.txt");
    assert!(whole.starts_with("LINE 1\nLINE 2\n"), "{whole}");

    // In a batch too, with stderr sent as usual.
    std::fs::write(dir.join("f.txt"), lines(0)).unwrap();
    let both = "cat f.txt; echo warn >&2";
    c.batch(json!({"commands": [both], "cwd": cwd}));
    std::fs::write(dir.join("f.txt"), lines(150)).unwrap();
    let (batch, _) = c.batch(json!({"commands": [both], "cwd": cwd}));
    assert!(batch.contains(&format!("\n{hunk}[stderr]\nwarn\n[exit 0]")), "{batch}");

    // Turned off, and a bad value.
    let mut c = Client::start_env(0, &[("LAJUSH_OUTPUT_DIR", out.to_str().unwrap()), ("LAJUSH_DELTA", "off")]);
    std::fs::write(dir.join("f.txt"), lines(0)).unwrap();
    c.call(json!({"command": "cat f.txt", "cwd": cwd}));
    std::fs::write(dir.join("f.txt"), lines(150)).unwrap();
    let (text, _) = c.call(json!({"command": "cat f.txt", "cwd": cwd}));
    assert!(text.starts_with("line 1\n") && text.contains("\nchanged\n"), "{text}");
    let out = Command::new(env!("CARGO_BIN_EXE_lajush")).arg("mcp").env("LAJUSH_DELTA", "maybe").stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("LAJUSH_DELTA"), "{out:?}");
}

/// #54: a changed output that was cut both times is not sent again as the
/// same head and tail with the change hidden in the cut middle. A small
/// middle change comes as the changed lines; a change too large for that
/// comes with a notice that it changed, above the cut output. Stderr is
/// sent as usual either way.
#[test]
fn a_changed_cut_output_shows_or_names_the_change() {
    let dir = scratch("delta_cut");
    let out = scratch("delta_cut_out");
    let vars = [("LAJUSH_OUTPUT_DIR", out.to_str().unwrap()), ("LAJUSH_CACHE", "off"), ("LAJUSH_OUTPUT_CAP", "4096")];
    let mut c = Client::start_env(0, &vars);
    let cwd = dir.to_str().unwrap();
    let mut call = |command: &str| c.call(json!({"command": command, "cwd": cwd})).0;
    let lines = |middle: &str| -> String {
        (1..=1000).map(|i| if i == 500 { format!("{middle}\n") } else { format!("delta line {i} value {i}\n") }).collect()
    };

    std::fs::write(dir.join("f.txt"), lines("delta line 500 value 500")).unwrap();
    let first = call("cat f.txt; echo warn >&2");
    assert!(first.contains("[... lines ") && !first.contains("99999"), "{first}");
    std::fs::write(dir.join("f.txt"), lines("delta line 500 value 99999 CHANGED")).unwrap();
    let second = call("cat f.txt; echo warn >&2");
    assert!(second.starts_with("[stdout changed since "), "{second}");
    assert!(second.contains("99999 CHANGED"), "{second}");
    assert!(second.contains("[stderr]\nwarn\n"), "{second}");
    assert!(same_note(&second).is_none(), "{second}");

    // Every line changed: too much for changed lines, so a notice stands
    // above the cut output instead of silence.
    let all = lines("delta line 500 value 500").replace("delta line", "DELTA LINE");
    std::fs::write(dir.join("f.txt"), &all).unwrap();
    let third = call("cat f.txt; echo warn >&2");
    assert!(third.starts_with("[stdout changed since "), "{third}");
    assert!(third.contains("not shown"), "{third}");
    assert!(third.contains("[... lines ") && third.contains("DELTA LINE 1 value 1"), "{third}");
    assert!(third.contains("[stderr]\nwarn\n"), "{third}");
}

/// Sets `path`'s last write time `secs` seconds in the past, as an old file
/// has; a file written within a few seconds is never cached.
fn age(path: &Path, secs: u64) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(secs)).unwrap();
}

/// A reply without its milliseconds and its cache mark.
fn plain(text: &str) -> String {
    mask(text).replace(" · cached]", "]")
}

/// A command made only of lajush's read-only built-ins over files that
/// exist answers again from memory, marked `· cached`, until a file it
/// names changes, goes, or is replaced; anything else always runs. Every
/// read-only reply equals the one with the cache off (`LAJUSH_CACHE=off`).
#[test]
fn read_only_commands_answer_from_the_cache_until_a_file_changes() {
    let dir = scratch("cache");
    let cwd = dir.to_str().unwrap();
    let f = dir.join("f.txt");
    std::fs::write(&f, "b\na\nb\n").unwrap();
    age(&f, 60);
    let mut on = Client::start_env(0, &[("LAJUSH_SAME_MIN", "off")]);
    let mut off = Client::start_env(0, &[("LAJUSH_SAME_MIN", "off"), ("LAJUSH_CACHE", "off")]);
    let mut bad = Vec::new();
    // `same`: also compare with the reply of the client with the cache off.
    let mut check = |what: &str, command: &str, cached: bool, same: bool| {
        let (text, _) = on.call(json!({"command": command, "cwd": cwd}));
        let (want, _) = off.call(json!({"command": command, "cwd": cwd}));
        if text.ends_with(" · cached]") != cached || (same && plain(&text) != plain(&want)) {
            bad.push(format!("{what}: {command}\n  cache on:  {text:?}\n  cache off: {want:?}"));
        }
    };
    let sort = "sort f.txt | uniq -c";
    check("first", sort, false, true);
    check("again", sort, true, true);
    check("again with grep", "grep -n b f.txt", false, true);
    check("grep again", "grep -n b f.txt", true, true);
    for command in ["cat -n f.txt", "head -2 f.txt", "tail -n 1 f.txt", "wc -l f.txt", "cut -c1 f.txt | sort -r", "sed -n 2p f.txt"] {
        check("first", command, false, true);
        check("again", command, true, true);
    }
    // Renamed over by a file of the same size and write time.
    let h = dir.join("h.txt");
    std::fs::write(&h, "a\nb\nb\n").unwrap();
    let written = std::fs::metadata(&f).unwrap().modified().unwrap();
    std::fs::File::options().write(true).open(&h).unwrap().set_modified(written).unwrap();
    std::fs::rename(&h, &f).unwrap();
    check("renamed over", sort, false, true);
    age(&f, 55);
    check("renamed, kept", sort, false, true);
    check("renamed, again", sort, true, true);
    // Changed (another length), then rewritten with the same length.
    std::fs::write(&f, "c\na\nb\nd\n").unwrap();
    age(&f, 50);
    check("longer", sort, false, true);
    check("longer again", sort, true, true);
    std::fs::write(&f, "x\ny\nz\nw\n").unwrap();
    check("same length, just written", sort, false, true);
    check("just written: not kept", sort, false, true);
    // Replaced by another file, then gone.
    let g = dir.join("g.txt");
    std::fs::write(&g, "q\nq\nq\nq\n").unwrap();
    age(&g, 40);
    std::fs::rename(&g, &f).unwrap();
    check("replaced", sort, false, true);
    std::fs::remove_file(&f).unwrap();
    check("gone", sort, false, true);
    check("gone again", sort, false, true);
    // Not read-only, not built in, more than plain words, or reading no file: always run.
    for command in [
        "seq 1 5 | tr 1 x",
        "echo x >> log.txt; cat log.txt",
        "cat log.txt | sort > out.txt; cat out.txt",
        "sort -o out.txt log.txt",
        "cat $HOME/x",
        "ls",
        "findstr x log.txt",
        "head -1 log.txt; echo done",
    ] {
        check("first", command, false, false);
        check("again", command, false, false);
    }
    assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), bad.join("\n"));
    let out = Command::new(env!("CARGO_BIN_EXE_lajush")).arg("mcp").env("LAJUSH_CACHE", "maybe").stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("LAJUSH_CACHE"), "{out:?}");
}

/// With `LAJUSH_SHARED=on`, `lajush mcp` relays to one core shared by the
/// clients started the same way (here named by `LAJUSH_PIPE`): an answer
/// kept for one client serves another, while each client keeps its own
/// same-output notes and its own folder (where it was started, which a
/// relative `cwd` is taken from), and
/// a client that ends leaves the core serving the others. The core ends on
/// its own once no client has been there for `LAJUSH_CORE_IDLE_MS`.
#[test]
fn shared_clients_reach_one_core() {
    let dir = scratch("shared");
    std::fs::write(dir.join("f.txt"), "x\n".repeat(2000)).unwrap();
    age(&dir.join("f.txt"), 60);
    let cwd = dir.to_str().unwrap();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    #[cfg(windows)]
    let pipe = format!(r"\\.\pipe\lajush-test-{}-{nanos}", std::process::id());
    #[cfg(unix)]
    let pipe = std::env::temp_dir().join(format!("lajush-test-{}-{nanos}.sock", std::process::id())).to_string_lossy().into_owned();
    let vars = [("LAJUSH_SHARED", "on"), ("LAJUSH_PIPE", pipe.as_str()), ("LAJUSH_CORE_IDLE_MS", "3000")];

    let mut a = Client::start_env(0, &vars);
    let (first, _) = a.call(json!({"command": "cat f.txt", "cwd": cwd}));
    assert!(first.starts_with("x\nx\n") && !first.contains("cached"), "{first}");
    let mut b = Client::start_env_in(0, &vars, Some(&dir));
    let (second, _) = b.call(json!({"command": "cat f.txt", "cwd": cwd}));
    // Kept by the core for client a; no note, which is client a's alone.
    assert!(second.starts_with("x\nx\n") && second.ends_with(" · cached]"), "{second}");
    // Client b's own folder is where it was started.
    let (here, _) = b.call(json!({"command": "ls f.txt"}));
    assert_eq!(mask(&here), "f.txt\n[exit 0 · N ms]");
    // And a relative `cwd` is taken from there, not from the core's folder.
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub").join("g.txt"), "g\n").unwrap();
    let (below, _) = b.call(json!({"command": "ls", "cwd": "sub"}));
    assert_eq!(mask(&below), "g.txt\n[exit 0 · N ms]");

    drop(a);
    let (still, _) = b.call(json!({"command": "echo still"}));
    assert_eq!(mask(&still), "still\n[exit 0 · N ms]");
    drop(b);

    // The core ends by itself: the name is free again.
    let until = Instant::now() + Duration::from_secs(20);
    // Listed, not opened: opening a pipe connects to it. A socket file goes
    // when its core does.
    #[cfg(windows)]
    let short = pipe.rsplit('\\').next().unwrap().to_owned();
    #[cfg(windows)]
    let listed = || std::fs::read_dir(r"\\.\pipe\").unwrap().flatten().any(|e| e.file_name().to_string_lossy() == short);
    #[cfg(unix)]
    let listed = || Path::new(&pipe).exists();
    let free = loop {
        let gone = !listed();
        if gone || Instant::now() > until {
            break gone;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(free, "the core still serves {pipe}");
}

/// Each client of a shared core runs as many commands at once as its own
/// `LAJUSH_MAX_CALLS` allows, not the core's.
#[test]
fn a_shared_client_keeps_its_own_max_calls() {
    let dir = scratch("shared_max");
    let cwd = dir.to_str().unwrap();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    #[cfg(windows)]
    let pipe = format!(r"\\.\pipe\lajush-test-max-{}-{nanos}", std::process::id());
    #[cfg(unix)]
    let pipe = std::env::temp_dir().join(format!("lajush-test-max-{}-{nanos}.sock", std::process::id())).to_string_lossy().into_owned();
    let shared = [("LAJUSH_SHARED", "on"), ("LAJUSH_PIPE", pipe.as_str()), ("LAJUSH_CORE_IDLE_MS", "1000")];
    // The core is started by a client that allows many at once.
    let mut a = Client::start_env(0, &shared);
    let _ = a.call(json!({"command": "true"}));
    let mut one = shared.to_vec();
    one.push(("LAJUSH_MAX_CALLS", "1"));
    let mut b = Client::start_env(0, &one);
    let first = b.start_call(json!({"command": "sleep 1; echo > first_done", "cwd": cwd}));
    let second = b.start_call(json!({"command": "test -e first_done && echo after || echo before", "cwd": cwd}));
    let _ = b.reply(first);
    let (text, _) = result_of(&b.reply(second));
    assert!(text.starts_with("after\n"), "the second call ran beside the first: {text}");
}

/// When stdin ends, the server writes one line to stderr summing up its
/// calls: how many, how many the cache answered, notes sent, and output
/// bytes made against reply bytes sent.
#[test]
fn the_server_sums_up_its_calls_on_stderr_when_it_ends() {
    let dir = scratch("stats");
    std::fs::write(dir.join("f.txt"), (1000..2000).map(|i| format!("line {i}\n")).collect::<String>()).unwrap();
    age(&dir.join("f.txt"), 60);
    let mut child = Command::new(env!("CARGO_BIN_EXE_lajush"))
        .arg("mcp")
        .current_dir(&dir)
        .env("LAJUSH_DRAIN_MS", "50")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let init = json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}});
    let messages = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": init}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "run", "arguments": {"command": "cat f.txt"}}}),
    ];
    for m in &messages {
        writeln!(stdin, "{m}").unwrap();
    }
    let mut wait_for = |id: u64| {
        let mut line = String::new();
        loop {
            line.clear();
            assert!(stdout.read_line(&mut line).unwrap() > 0, "the server ended");
            if serde_json::from_str::<Value>(&line).unwrap()["id"] == json!(id) {
                return;
            }
        }
    };
    wait_for(2);
    let again =
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "run", "arguments": {"command": "cat f.txt"}}});
    writeln!(stdin, "{again}").unwrap();
    wait_for(3);
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let summary = |l: &&str| l.starts_with("lajush: ") && l.contains(" calls");
    let line = stderr.lines().find(summary).unwrap_or_else(|| panic!("{stderr}"));
    for part in ["2 calls", "1 answered from the cache", "1 same-output note", "output 20000 bytes"] {
        assert!(line.contains(part), "{part:?} missing from {line:?}");
    }
}

/// Speculation in shadow mode: after each call the server guesses the next
/// one (the command that followed this one last time, in the same folder)
/// and runs nothing. The summary on stderr counts the guesses, how many
/// were right, and how many of those it could have answered ahead from the
/// cache (a read-only command over files that exist).
#[test]
fn the_server_counts_its_guesses_at_the_next_command() {
    let dir = scratch("guess");
    std::fs::write(dir.join("f.txt"), "x\n").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_lajush"))
        .arg("mcp")
        .current_dir(&dir)
        .env("LAJUSH_DRAIN_MS", "50")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let init = json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}});
    writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": init})).unwrap();
    // A B A B A C: the fourth and fifth are guessed right (the fifth, `cat`,
    // read-only); the sixth is guessed wrong. A call in another folder is
    // another command.
    let commands = [("cat f.txt", None), ("echo b", None), ("cat f.txt", None), ("echo b", None), ("cat f.txt", None), ("echo c", None)];
    let elsewhere = ("echo b", Some(std::env::temp_dir()));
    for (id, (command, cwd)) in commands.into_iter().chain([elsewhere]).enumerate() {
        let mut arguments = json!({"command": command});
        if let Some(cwd) = cwd {
            arguments["cwd"] = json!(cwd.to_str().unwrap());
        }
        let call = json!({"jsonrpc": "2.0", "id": id + 1, "method": "tools/call", "params": {"name": "run", "arguments": arguments}});
        writeln!(stdin, "{call}").unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            assert!(stdout.read_line(&mut line).unwrap() > 0, "the server ended");
            if serde_json::from_str::<Value>(&line).unwrap()["id"] == json!(id + 1) {
                break;
            }
        }
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let line = stderr.lines().find(|l| l.starts_with("lajush: ") && l.contains(" calls")).unwrap_or_else(|| panic!("{stderr}"));
    assert!(line.contains("7 calls"), "{line}");
    assert!(line.contains(", 3 guesses at the next command, 2 right (1 could be answered ahead)"), "{line}");
}

/// With nobody reading its stderr any more, the server still ends cleanly;
/// the file its reply named stays for a later reader (#54).
#[test]
fn a_closed_stderr_does_not_stop_the_server_ending() {
    let dir = scratch("closed_stderr");
    let out = dir.join("out");
    let mut child = Command::new(env!("CARGO_BIN_EXE_lajush"))
        .arg("mcp")
        .current_dir(&dir)
        .env("LAJUSH_OUTPUT_DIR", &out)
        .env("LAJUSH_OUTPUT_CAP", "100")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stderr.take());
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let init = json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}});
    let messages = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": init}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "run", "arguments": {"command": "seq 1 500"}}}),
    ];
    for m in &messages {
        writeln!(stdin, "{m}").unwrap();
    }
    let mut line = String::new();
    loop {
        line.clear();
        assert!(stdout.read_line(&mut line).unwrap() > 0, "the server ended");
        if serde_json::from_str::<Value>(&line).unwrap()["id"] == json!(2) {
            break;
        }
    }
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1, "{line}");
    drop(stdin);
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1, "the named file survives the server");
}

/// @param pid: a process. @returns the ids and program file names of the lajush processes it started (not, say, a `conhost.exe`) that still run:
/// Windows lists one that has ended for as long as anything, a virus scanner too, holds a handle to it.
#[cfg(windows)]
fn children_of(pid: u32) -> Vec<(u32, String)> {
    let all = lajush::job::processes().unwrap().into_iter().map(|p| (p.pid, p.parent, p.name.to_lowercase()));
    let own = all.filter(|(_, parent, name)| *parent == pid && name.starts_with("lajush")).map(|(pid, _, name)| (pid, name));
    own.filter(|(pid, _)| lajush::job::process_alive(*pid)).collect()
}

/// With `LAJUSH_RELAY=on` (the default), `lajush mcp` relays to a core of its own:
/// in this process while it runs its own program file, shell included,
/// so it has no lajush child at all. Once a later program waits beside
/// it as `<program>.update` (where an update leaves one), the next call made
/// while no call runs goes to a new core run from a copy of that program:
/// answers kept in memory start again, while the earlier core stays, so the
/// files its replies named stay readable. When the client goes, so do the
/// cores and the copies.
#[cfg(windows)]
#[test]
fn a_relay_moves_to_an_update_between_calls() {
    let dir = scratch("relay");
    let program = dir.join("lajush.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_lajush"), &program).unwrap();
    std::fs::write(dir.join("f.txt"), "x\n".repeat(5000)).unwrap();
    age(&dir.join("f.txt"), 60);
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start_program(&program, 0, &[("LAJUSH_RELAY", "on"), ("LAJUSH_SAME_MIN", "off")], None);
    let relay = c.child.id();
    let names = |pid| children_of(pid).into_iter().map(|(_, name)| name).collect::<Vec<_>>();
    assert_eq!(names(relay), Vec::<String>::new(), "the first core and its shell are the relay process");

    let (first, _) = c.call(json!({"command": "cat f.txt", "cwd": cwd}));
    let (_, kept) = spill_marker(&first);
    let (again, _) = c.call(json!({"command": "cat f.txt", "cwd": cwd}));
    assert!(again.ends_with(" · cached]"), "{again}");

    // A later release: other bytes (a relay knows an update by its content).
    // Bytes past the end of a Windows program are not read when it runs.
    let mut later = std::fs::read(&program).unwrap();
    later.push(0);
    std::fs::write(dir.join("lajush.exe.update"), later).unwrap();
    let (moved, _) = c.call(json!({"command": "cat f.txt", "cwd": cwd}));
    assert!(moved.starts_with("x\n[... 4999 more of the same line") && !moved.contains("cached"), "{moved}");
    assert!(kept.is_file(), "{} went with the move", kept.display());
    let cores = names(relay);
    assert_eq!(cores.len(), 1, "one child core after the move: {cores:?}");
    let (still, _) = c.call(json!({"command": "cat f.txt", "cwd": cwd}));
    assert!(still.ends_with(" · cached]"), "{still}");
    assert_eq!(children_of(relay).len(), 1, "moved again with nothing new");

    drop(c.stdin.take());
    let status = c.child.wait().unwrap();
    assert_eq!(status.code(), Some(0), "{:?}", c.stderr.lock().unwrap());
    assert!(children_of(relay).is_empty());
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(!left.iter().any(|n| n.contains(".core")), "{left:?}");
}

/// Background work left in the in-process first core goes on after a
/// move to an update, as it did in an old child core: the local core
/// stays alive beside the new one until the relay ends or the cap
/// ends it.
#[test]
fn background_work_survives_a_relay_move_from_the_local_core() {
    let dir = scratch("relay_bg");
    let program = dir.join(format!("lajush{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_lajush"), &program).unwrap();
    let cwd = dir.to_str().unwrap();
    let mut c = Client::start_program(&program, 0, &[("LAJUSH_RELAY", "on"), ("LAJUSH_READY_MS", "5000")], None);
    let (text, _) = c.call(json!({"command": "(sleep 25; echo > late) >/dev/null 2>&1 &", "cwd": cwd}));
    assert!(text.contains("background work still running"), "{text}");
    // A later release beside the program, then a call that moves.
    let mut later = std::fs::read(&program).unwrap();
    later.push(0);
    let update = dir.join(format!("lajush{}.update", std::env::consts::EXE_SUFFIX));
    std::fs::write(&update, later).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&update, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // A move copies and starts a whole new core while every other
    // test runs beside this one (see the cap test): give its reply
    // longer than the usual wait, and the background work longer
    // still, so `late` can only arrive after the move.
    let moved = c.start_call(json!({"command": "echo moved"}));
    std::thread::sleep(Duration::from_secs(15));
    let (text, _) = result_of(&c.reply(moved));
    assert_eq!(text.lines().next(), Some("moved"), "{text}");
    // The new core process is a child of the relay (the local core and
    // its shell are the relay itself): the move really happened.
    let children = relay_core_pids(c.child.id());
    assert!(!children.is_empty(), "no new core beside the local core: {children:?}; stderr {:?}", c.stderr.lock().unwrap());
    wait_for_file(&dir.join("late"));
    drop(c.stdin.take());
    assert_eq!(c.child.wait().unwrap().code(), Some(0), "{:?}", c.stderr.lock().unwrap());
}

/// A relay's first core runs in the relay process, shell included:
/// no worker child and no core process, and killing the relay leaves
/// no lajush process behind.
#[cfg(windows)]
#[test]
fn a_relay_has_no_worker_child() {
    let mut c = Client::start_env(0, &[("LAJUSH_RELAY", "on")]);
    let relay = c.child.id();
    assert_eq!(c.call(json!({"command": "echo hi"})).0.lines().next(), Some("hi"));
    let children = children_of(relay);
    assert!(children.is_empty(), "no worker child and no core process: {children:?}");
    c.child.kill().unwrap();
    c.child.wait().unwrap();
    assert!(children_of(relay).is_empty(), "a lajush child outlived the relay");
}

/// A relay moves only to a core that answers: an update that is not a
/// lajush program (here `whoami.exe`), waiting when the relay starts or
/// appearing later, is said to be passed over, and the running core goes on.
#[cfg(windows)]
#[test]
fn a_relay_stays_when_an_update_does_not_answer() {
    let dir = scratch("relay_bad");
    let program = dir.join("lajush.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_lajush"), &program).unwrap();
    let whoami = Path::new(&std::env::var("SystemRoot").unwrap()).join("System32").join("whoami.exe");
    std::fs::copy(&whoami, dir.join("lajush.exe.update")).unwrap();
    let vars = [("LAJUSH_RELAY", "on"), ("LAJUSH_READY_MS", "2000")];
    let mut c = Client::start_program(&program, 0, &vars, None);
    assert_eq!(mask(&c.call(json!({"command": "echo one"})).0), "one\n[exit 0 · N ms]");
    // Another program, written later: looked at once more.
    std::fs::remove_file(dir.join("lajush.exe.update")).unwrap();
    std::fs::copy(&whoami, dir.join("lajush.exe.update")).unwrap();
    std::fs::File::options().write(true).open(dir.join("lajush.exe.update")).unwrap().set_len(1).unwrap();
    assert_eq!(mask(&c.call(json!({"command": "echo two"})).0), "two\n[exit 0 · N ms]");
    drop(c.stdin.take());
    assert_eq!(c.child.wait().unwrap().code(), Some(0));
    let until = Instant::now() + Duration::from_secs(5);
    while c.stderr.lock().unwrap().matches("cannot move to").count() < 2 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    let said = c.stderr.lock().unwrap().clone();
    assert_eq!(said.matches("cannot move to").count(), 2, "{said}");
}

/// The cores a relay process holds: its direct lajush children.
fn relay_core_pids(relay: u32) -> Vec<u32> {
    #[cfg(windows)]
    {
        children_of(relay).into_iter().map(|(pid, _)| pid).collect()
    }
    #[cfg(unix)]
    {
        let mut pids = Vec::new();
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
            let Some((_, rest)) = stat.rsplit_once(") ") else { continue };
            let mut fields = rest.split_whitespace();
            let (Some(_state), Some(ppid)) = (fields.next(), fields.next()) else { continue };
            if ppid.parse::<u32>() == Ok(relay)
                && let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>()
            {
                pids.push(pid);
            }
        }
        pids
    }
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    let _ = Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    #[cfg(unix)]
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
}

/// A relay keeps at most two old cores beside the current one: moving to a
/// further update ends and waits for the oldest (FIFO), so repeated
/// updates do not pile up core processes. An old core that dies on its own
/// is reaped on the next request, not left a zombie until the relay ends.
#[test]
fn a_relay_caps_old_cores_and_reaps_dead_ones() {
    let dir = scratch("relay_cap");
    let program = dir.join(format!("lajush{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_lajush"), &program).unwrap();
    let update = dir.join(format!("lajush{}.update", std::env::consts::EXE_SUFFIX));
    let vars = [("LAJUSH_RELAY", "on"), ("LAJUSH_READY_MS", "5000")];
    let mut c = Client::start_program(&program, 0, &vars, None);
    let relay = c.child.id();
    assert_eq!(c.call(json!({"command": "echo start"})).0.lines().next(), Some("start"));
    assert_eq!(relay_core_pids(relay).len(), 0, "the first core is the relay process itself");
    let mut current = relay;

    // Four moves: 1 child core, then 2, then 3, then still 3 — the
    // local core counts as an old core under the cap, and once it is
    // ended at the cap the two old cores beside the current are both
    // child cores. A
    // move can be passed over once under load (the new core not answering
    // in time); writing the update again with other bytes offers it again.
    for (extra, want) in [(1usize, 1usize), (2, 2), (3, 3), (4, 3)] {
        let before = relay_core_pids(relay);
        let mut moved = None;
        for attempt in 0..5 {
            let mut later = std::fs::read(&program).unwrap();
            later.extend(std::iter::repeat_n(0u8, extra + attempt * 10));
            std::fs::write(&update, later).unwrap();
            // A staged update is a program: executable, as the updater
            // leaves it. Writing it here would otherwise leave it 0644
            // on Unix and the relay's copy of it could not start.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&update, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            // A move copies and starts a whole new core while every other
            // test runs beside this one: give its reply longer than the
            // usual wait (an early reply is kept by the client).
            let call = c.start_call(json!({"command": format!("echo move{extra}")}));
            std::thread::sleep(Duration::from_secs(15));
            let (text, _) = result_of(&c.reply(call));
            assert_eq!(text.lines().next(), Some(format!("move{extra}").as_str()), "{text}");
            moved = relay_core_pids(relay).into_iter().find(|pid| !before.contains(pid));
            if moved.is_some() {
                break;
            }
        }
        current =
            moved.unwrap_or_else(|| panic!("no move {extra}; cores {:?}; stderr {:?}", relay_core_pids(relay), c.stderr.lock().unwrap()));
        assert_eq!(relay_core_pids(relay).len(), want, "cores after move {extra}: {:?}", relay_core_pids(relay));
    }

    // Kill an old core (not the current one, the newest): the next request
    // reaps it instead of leaving it held until the relay ends.
    let cores = relay_core_pids(relay);
    let old = *cores.iter().find(|&&pid| pid != current).unwrap();
    kill_pid(old);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(c.call(json!({"command": "echo after"})).0.lines().next(), Some("after"));
    assert!(!relay_core_pids(relay).contains(&old), "the dead old core {old} was not reaped: {:?}", relay_core_pids(relay));
    #[cfg(unix)]
    assert!(!Path::new(&format!("/proc/{old}")).exists(), "the dead old core {old} is still there (a zombie?)");

    drop(c.stdin.take());
    assert_eq!(c.child.wait().unwrap().code(), Some(0), "{:?}", c.stderr.lock().unwrap());
}

/// One HTTP exchange with `lajush mcp --http`: the status, the session id
/// header, and the body. Every wait is bounded by [`HTTP_WAIT`]: a request
/// the server never answers fails here with `what` naming the step,
/// instead of hanging the test. The reply is read by its `Content-Length`,
/// not to the end of the connection: the server sends `Content-Length` on
/// every response, and reading to the end would wait forever if a stray
/// handle keeps the connection open (the Windows initialize timeout, runs
/// 415/418/423). Reading by length also tells a missing reply apart from
/// a missing close: no head means the server never answered, a short body
/// means it answered but stopped. `stderr` is what the server has printed
/// so far: a server that never answers may have said why on its own stderr
/// (a panic in its session thread, say), and without it the failure shows
/// only this side of the connection.
fn http(
    port: u16,
    method: &str,
    headers: &[(&str, &str)],
    body: &str,
    what: &str,
    stderr: &Arc<Mutex<Vec<String>>>,
) -> (u16, Option<String>, String) {
    let (status, session, _, body) = http_full(port, method, headers, body, what, stderr);
    (status, session, body)
}

/// [`http`], with the reply head as well (for headers such as Retry-After).
fn http_full(
    port: u16,
    method: &str,
    headers: &[(&str, &str)],
    body: &str,
    what: &str,
    stderr: &Arc<Mutex<Vec<String>>>,
) -> (u16, Option<String>, String, String) {
    use std::io::Read;
    use std::net::SocketAddr;
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = std::net::TcpStream::connect_timeout(&address, HTTP_WAIT)
        .unwrap_or_else(|e| panic!("http {what}: connect to {address} failed: {e}; server stderr: {:?}", stderr.lock().unwrap()));
    stream.set_read_timeout(Some(HTTP_WAIT)).unwrap();
    stream.set_write_timeout(Some(HTTP_WAIT)).unwrap();
    let mut request = format!("{method} /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream
        .write_all(request.as_bytes())
        .unwrap_or_else(|e| panic!("http {what}: write to {address} failed: {e}; server stderr: {:?}", stderr.lock().unwrap()));
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap_or_else(|e| {
            panic!(
                "http {what}: no reply within {HTTP_WAIT:?}: the server never answered: {e}; server stderr: {:?}",
                stderr.lock().unwrap()
            )
        });
        if line == "\r\n" || line == "\n" {
            break;
        }
        if line.is_empty() {
            panic!("http {what}: the server closed the connection with no reply; server stderr: {:?}", stderr.lock().unwrap());
        }
        head.push_str(&line);
    }
    let length: usize =
        head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).and_then(|v| v.trim().parse().ok()).unwrap_or_else(|| {
            panic!("http {what}: the reply has no Content-Length: {head:?}; server stderr: {:?}", stderr.lock().unwrap())
        });
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap_or_else(|e| {
        panic!(
            "http {what}: the reply stopped within {HTTP_WAIT:?} with a short body (head: {head:?}): {e}; server stderr: {:?}",
            stderr.lock().unwrap()
        )
    });
    let body = String::from_utf8(body).unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let session = head.lines().find_map(|l| l.strip_prefix("Mcp-Session-Id: ")).map(str::to_owned);
    (status, session, head, body)
}

/// Starts `lajush mcp --http` on a free port with the given extra
/// environment; returns the server, its port and its stderr lines.
fn http_server(vars: &[(&str, &str)]) -> (Child, u16, Arc<Mutex<Vec<String>>>) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lajush"));
    command.args(["mcp", "--http", "127.0.0.1:0"]).env("LAJUSH_HTTP_TOKEN", "t0ken");
    for (name, value) in vars {
        command.env(name, value);
    }
    let mut server = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let stderr_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let (first_tx, first_rx) = channel();
    {
        let stderr_lines = stderr_lines.clone();
        let lines = BufReader::new(server.stderr.take().unwrap()).lines();
        std::thread::spawn(move || {
            let mut first = Some(first_tx);
            for line in lines {
                match line {
                    Ok(line) => {
                        if let Some(tx) = first.take() {
                            let _ = tx.send(line.clone());
                        }
                        stderr_lines.lock().unwrap().push(line);
                    }
                    Err(_) => break,
                }
            }
        });
    }
    let line = first_rx
        .recv_timeout(HTTP_WAIT)
        .unwrap_or_else(|_| panic!("the HTTP server printed no listen line; its stderr: {:?}", stderr_lines.lock().unwrap()));
    let port: u16 = line.rsplit(':').next().unwrap().trim_end_matches("/mcp").parse().unwrap_or_else(|_| panic!("{line}"));
    (server, port, stderr_lines)
}

fn stop_http_server(server: &mut Child) {
    let _ = server.kill();
    let until = Instant::now() + HTTP_WAIT;
    loop {
        match server.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            _ => panic!("the HTTP server did not end within {HTTP_WAIT:?} of kill"),
        }
    }
}

fn http_initialize(port: u16, stderr: &Arc<Mutex<Vec<String>>>) -> (u16, Option<String>, String, String) {
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}).to_string();
    http_full(port, "POST", &[("Authorization", "Bearer t0ken")], &init, "initialize", stderr)
}

#[test]
fn http_serves_a_session_and_refuses_strangers() {
    let mut server = Command::new(env!("CARGO_BIN_EXE_lajush"))
        .args(["mcp", "--http", "127.0.0.1:0"])
        .env("LAJUSH_HTTP_TOKEN", "t0ken")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The server's stderr, read on a thread of its own: the first line
    // names the port it serves, and every line is kept, so a server that
    // never prints its listen line fails here naming what it did print,
    // instead of the test hanging on its first line forever.
    let stderr_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let (first_tx, first_rx) = channel();
    {
        let stderr_lines = stderr_lines.clone();
        let lines = BufReader::new(server.stderr.take().unwrap()).lines();
        std::thread::spawn(move || {
            let mut first = Some(first_tx);
            for line in lines {
                match line {
                    Ok(line) => {
                        if let Some(tx) = first.take() {
                            let _ = tx.send(line.clone());
                        }
                        stderr_lines.lock().unwrap().push(line);
                    }
                    Err(_) => break,
                }
            }
        });
    }
    let line = first_rx.recv_timeout(HTTP_WAIT).unwrap_or_else(|_| {
        panic!("the HTTP server printed no listen line within {HTTP_WAIT:?}; its stderr so far: {:?}", stderr_lines.lock().unwrap())
    });
    let port: u16 = line.rsplit(':').next().unwrap().trim_end_matches("/mcp").parse().unwrap_or_else(|_| panic!("{line}"));
    let auth = ("Authorization", "Bearer t0ken");
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}).to_string();

    assert_eq!(http(port, "POST", &[], &init, "no token", &stderr_lines).0, 401, "no token");
    assert_eq!(
        http(port, "POST", &[auth, ("Origin", "http://example.com")], &init, "a foreign origin", &stderr_lines).0,
        403,
        "a foreign origin"
    );
    assert_eq!(http(port, "GET", &[auth], "", "no server-sent stream", &stderr_lines).0, 405, "no server-sent stream");

    let (status, session, body) = http(port, "POST", &[auth, ("Origin", "http://localhost:3000")], &init, "initialize", &stderr_lines);
    assert_eq!(status, 200, "{body}");
    let session = session.expect("a session id");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["id"], 1, "{body}");
    let with = [auth, ("Mcp-Session-Id", session.as_str())];
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string();
    assert_eq!(http(port, "POST", &with, &initialized, "notifications/initialized", &stderr_lines).0, 202);
    let call =
        json!({"jsonrpc": "2.0", "id": "c", "method": "tools/call", "params": {"name": "run", "arguments": {"command": "echo over-http"}}})
            .to_string();
    let (status, _, body) = http(port, "POST", &with, &call, "tools/call run echo over-http", &stderr_lines);
    assert_eq!(status, 200, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["id"], "c");
    assert!(reply["result"]["content"][0]["text"].as_str().unwrap().contains("over-http"), "{body}");

    assert_eq!(http(port, "DELETE", &with, "", "DELETE ends the session", &stderr_lines).0, 200);
    assert_eq!(http(port, "POST", &with, &call, "POST after the session ended", &stderr_lines).0, 404, "the session has ended");
    server.kill().unwrap();
    let until = Instant::now() + HTTP_WAIT;
    loop {
        match server.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => panic!("the HTTP server did not end within {HTTP_WAIT:?} of kill"),
            Err(e) => panic!("waiting for the HTTP server failed: {e}"),
        }
    }
}

/// HTTP sessions are capped: the 65th initialize is refused with 503 and
/// Retry-After instead of leaking another session for the process's life.
#[test]
fn http_sessions_are_capped_at_sixty_four() {
    let (mut server, port, stderr) = http_server(&[]);
    for i in 0..64 {
        let (status, session, _, body) = http_initialize(port, &stderr);
        assert_eq!(status, 200, "initialize {i}: {body}");
        assert!(session.is_some(), "initialize {i} gave no session id");
    }
    let (status, _, head, body) = http_initialize(port, &stderr);
    assert_eq!(status, 503, "the 65th initialize: {head} {body}");
    assert!(head.lines().any(|l| l.to_ascii_lowercase().starts_with("retry-after:")), "no Retry-After: {head}");
    stop_http_server(&mut server);
}

/// An idle HTTP session expires (30 minutes by default;
/// `LAJUSH_HTTP_IDLE_MS` shortens it here) and its id then 404s, while a
/// session with a call still running is never expired under it.
#[test]
fn http_idle_sessions_expire_but_active_ones_do_not() {
    let (mut server, port, stderr) = http_server(&[("LAJUSH_HTTP_IDLE_MS", "600")]);
    let auth = ("Authorization", "Bearer t0ken");
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string();

    let (status, session, _, body) = http_initialize(port, &stderr);
    assert_eq!(status, 200, "{body}");
    let idle = session.expect("a session id");
    std::thread::sleep(Duration::from_millis(900));
    let with = [auth, ("Mcp-Session-Id", idle.as_str())];
    assert_eq!(http(port, "POST", &with, &initialized, "POST to an expired session", &stderr).0, 404, "the idle session expired");

    let (status, session, _, body) = http_initialize(port, &stderr);
    assert_eq!(status, 200, "{body}");
    let active = session.expect("a session id");
    let call =
        json!({"jsonrpc": "2.0", "id": "slow", "method": "tools/call", "params": {"name": "run", "arguments": {"command": "sleep 3; echo done"}}})
            .to_string();
    let (call_port, call_stderr, call_session) = (port, stderr.clone(), active.clone());
    let running = std::thread::spawn(move || {
        let with = [("Authorization", "Bearer t0ken"), ("Mcp-Session-Id", call_session.as_str())];
        http(call_port, "POST", &with, &call, "the slow call", &call_stderr)
    });
    // Past the idle expiry, but the call is still running.
    std::thread::sleep(Duration::from_millis(1200));
    let with = [auth, ("Mcp-Session-Id", active.as_str())];
    assert_eq!(http(port, "POST", &with, &initialized, "POST beside a running call", &stderr).0, 202, "an active session is not expired");
    let (status, _, body) = running.join().unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("done"), "{body}");
    // Idle again since the call ended: now it expires.
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(
        http(port, "POST", &with, &initialized, "POST after the call and the expiry", &stderr).0,
        404,
        "idle after the call, it expires"
    );
    stop_http_server(&mut server);
}

/// Calls waiting for a place are capped at four times `LAJUSH_MAX_CALLS`:
/// past that a call is refused with an error at once, instead of the queue
/// (and the server's memory) growing without bound.
#[test]
fn calls_waiting_for_a_place_are_capped() {
    let mut c = Client::start_env(0, &[("LAJUSH_MAX_CALLS", "1"), ("LAJUSH_RELAY", "off")]);
    let slow = c.start_call(json!({"command": "sleep 3; echo slow"}));
    // Let the slow call take the only place.
    std::thread::sleep(Duration::from_millis(700));
    let mut queued = Vec::new();
    for i in 1..=4 {
        queued.push(c.start_call(json!({"command": format!("echo q{i}")})));
    }
    let refused = c.start_call(json!({"command": "echo refused"}));
    // The refusal comes back at once, while the slow call still runs; the
    // queued calls' replies are kept by the client meanwhile if any came.
    let reply = c.reply(refused);
    let message = reply["error"]["message"].as_str().unwrap_or_else(|| panic!("no error reply for the call past the queue cap: {reply}"));
    assert!(message.contains("too many"), "{reply}");
    assert_eq!(result_of(&c.reply(slow)).0.lines().next(), Some("slow"));
    for (i, id) in queued.into_iter().enumerate() {
        assert_eq!(result_of(&c.reply(id)).0.lines().next(), Some(format!("q{}", i + 1).as_str()));
    }
}

/// Threads of a process, from `/proc` (Linux).
#[cfg(target_os = "linux")]
fn thread_count(pid: u32) -> usize {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    status.lines().find_map(|l| l.strip_prefix("Threads:")).unwrap().trim().parse().unwrap()
}

/// Queued calls started when a batch gives its places back reuse a free
/// thread instead of spawning a permanent new one each time, so the
/// server's thread count is stable across many batches.
#[cfg(target_os = "linux")]
#[test]
fn queued_calls_after_a_batch_reuse_threads() {
    let mut c = Client::start_env(0, &[("LAJUSH_MAX_CALLS", "2"), ("LAJUSH_RELAY", "off")]);
    assert_eq!(c.call(json!({"command": "echo warm"})).0.lines().next(), Some("warm"));
    // One batch first, so both places' shell engines are warm and
    // counted in the baseline: what must not grow is the count across
    // further batches.
    let batch = c.start_batch(json!({"commands": ["sleep 1; echo a", "sleep 1; echo b"]}));
    std::thread::sleep(Duration::from_millis(300));
    let queued = c.start_call(json!({"command": "echo qwarm"}));
    assert!(result_of(&c.reply(batch)).0.contains("[batch: 2 commands, 2 exited 0"));
    assert_eq!(result_of(&c.reply(queued)).0.lines().next(), Some("qwarm"));
    std::thread::sleep(Duration::from_millis(500));
    let baseline = thread_count(c.child.id());
    for round in 0..8 {
        // A batch of two takes both places; a call queued meanwhile starts
        // in a place the batch gives back.
        let batch = c.start_batch(json!({"commands": ["sleep 1; echo a", "sleep 1; echo b"]}));
        std::thread::sleep(Duration::from_millis(300));
        let queued = c.start_call(json!({"command": format!("echo q{round}")}));
        assert!(result_of(&c.reply(batch)).0.contains("[batch: 2 commands, 2 exited 0"), "round {round}");
        assert_eq!(result_of(&c.reply(queued)).0.lines().next(), Some(format!("q{round}").as_str()), "round {round}");
    }
    // Let stopped engines' threads end before counting.
    std::thread::sleep(Duration::from_millis(500));
    let after = thread_count(c.child.id());
    assert!(after <= baseline + 2, "threads grew from {baseline} to {after} across batches");
}

/// Background work spread over several sessions leaves no zombie
/// child of the server once it has ended and later calls have run:
/// the external programs are the server's own children now, so an
/// unreaped one would show here.
#[cfg(target_os = "linux")]
#[test]
fn idle_pooled_sessions_do_not_hold_zombie_children() {
    let mut c = Client::start_env(0, &[("LAJUSH_RELAY", "off"), ("LAJUSH_MAX_CALLS", "4")]);
    let ids: Vec<u64> = (0..4).map(|_| c.start_call(json!({"command": "sleep 1 >/dev/null 2>&1 & echo bg"}))).collect();
    for id in ids {
        let (text, is_error) = result_of(&c.reply(id));
        assert!(!is_error && text.contains("bg"), "{text}");
    }
    std::thread::sleep(Duration::from_millis(1500));
    for _ in 0..4 {
        let (text, is_error) = c.call(json!({"command": "echo settle"}));
        assert!(!is_error && text.contains("settle"), "{text}");
    }
    let server = c.child.id();
    let mut zombies = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
        let Some((_, rest)) = stat.rsplit_once(") ") else { continue };
        let mut fields = rest.split_whitespace();
        let (Some(state), Some(ppid)) = (fields.next(), fields.next()) else { continue };
        if state == "Z" && ppid.parse::<u32>() == Ok(server) {
            zombies.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    assert!(zombies.is_empty(), "zombie children of the server: {zombies:?}");
}
