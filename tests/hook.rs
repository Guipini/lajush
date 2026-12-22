//! `lajush hook <client>`: what each client's hook entry runs before a shell
//! tool call. It must deny the call in the form that client reads, and must
//! never deny when it does not know the client.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const EXE: &str = env!("CARGO_BIN_EXE_lajush");

/// Puts this build's program at `to`. On Unix a hard link, not a copy: a
/// copy just written may not run yet ("Text file busy") while another test
/// thread's fork still holds it open for writing.
fn copy_program(to: &Path) {
    #[cfg(windows)]
    std::fs::copy(EXE, to).unwrap();
    #[cfg(unix)]
    std::fs::hard_link(EXE, to).unwrap();
}

/// What a client sends a hook before a shell call (Claude Code's shape).
const EVENT: &str = r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"ls"}}"#;

/// @param args: after `lajush hook`. A client with no hook is answered without its payload, so the pipe may close first.
fn hook(args: &[&str]) -> Output {
    let mut child =
        Command::new(EXE).arg("hook").args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    if let Err(e) = child.stdin.take().unwrap().write_all(EVENT.as_bytes()) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
    }
    child.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {}", text(&out.stdout)))
}

/// The reason names the tools to use instead, and the fix when they are missing.
fn explains(reason: &str) {
    for needed in ["`run`", "`run_batch`", "lajush install"] {
        assert!(reason.contains(needed), "{needed} missing from: {reason}");
    }
}

#[test]
fn claude_code_is_denied_by_exit_status_2_with_the_reason_on_stderr() {
    let out = hook(&["claude-code"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty(), "{}", text(&out.stdout));
    explains(&text(&out.stderr));
}

#[test]
fn codex_and_the_clients_like_it_are_denied_by_a_permission_decision() {
    for id in ["codex", "zcode", "qwen", "droid", "qoder", "kiro"] {
        let out = hook(&[id]);
        assert_eq!(out.status.code(), Some(0), "{id}");
        let v = json(&out);
        let o = &v["hookSpecificOutput"];
        assert_eq!(o["hookEventName"], "PreToolUse", "{id}");
        assert_eq!(o["permissionDecision"], "deny", "{id}");
        explains(o["permissionDecisionReason"].as_str().unwrap());
    }
}

#[test]
fn cursor_is_denied_by_permission_deny() {
    let out = hook(&["cursor"]);
    assert_eq!(out.status.code(), Some(0));
    let v = json(&out);
    assert_eq!(v["permission"], "deny");
    explains(v["agent_message"].as_str().unwrap());
    explains(v["user_message"].as_str().unwrap());
}

#[test]
fn copilot_cli_is_denied_by_a_permission_decision_at_the_top() {
    let out = hook(&["copilot-cli"]);
    assert_eq!(out.status.code(), Some(0));
    let v = json(&out);
    assert_eq!(v["permissionDecision"], "deny");
    explains(v["permissionDecisionReason"].as_str().unwrap());
}

#[test]
fn devin_is_denied_by_decision_block() {
    let out = hook(&["devin"]);
    assert_eq!(out.status.code(), Some(0));
    let v = json(&out);
    assert_eq!(v["decision"], "block");
    explains(v["reason"].as_str().unwrap());
}

#[test]
fn grok_and_the_clients_like_it_are_denied_by_decision_deny() {
    for id in ["grok", "antigravity", "gemini"] {
        let out = hook(&[id]);
        assert_eq!(out.status.code(), Some(0), "{id}");
        let v = json(&out);
        assert_eq!(v["decision"], "deny", "{id}");
        explains(v["reason"].as_str().unwrap());
    }
}

#[test]
fn an_unknown_or_missing_client_is_never_denied() {
    for args in [&["nobody"][..], &[], &["claude-code", "extra"]] {
        let out = hook(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", text(&out.stderr));
        assert!(out.stdout.is_empty(), "{args:?}: {}", text(&out.stdout));
    }
}

/// A client lajush knows but writes no hook for is told why, not called
/// unknown — and is never denied.
#[test]
fn a_known_client_with_no_hook_is_told_why_and_never_denied() {
    for (id, why) in [
        ("pi", "extension"),
        ("omp", "extension"),
        ("opencode", "plugin"),
        ("claude-desktop", "no shell"),
        ("kilo", "plugin"),
        ("kimi", "config.toml"),
        ("cline", "script files"),
        ("amp", "plugin"),
        ("zed", "no hooks"),
    ] {
        let out = hook(&[id]);
        assert_eq!(out.status.code(), Some(0), "{id}");
        assert!(out.stdout.is_empty(), "{id}: {}", text(&out.stdout));
        let err = text(&out.stderr);
        assert!(err.contains("has no hook") && err.contains(why), "{id}: {err}");
        assert!(!err.contains("unknown client"), "{id}: {err}");
    }
}

/// Run with no client id and a stdin left open, it says what it is at once,
/// not after the payload ends.
#[test]
fn a_missing_client_is_told_before_stdin_ends() {
    use std::io::BufRead;
    let mut child = Command::new(env!("CARGO_BIN_EXE_lajush"))
        .arg("hook")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::BufReader::new(stderr).read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx.recv_timeout(std::time::Duration::from_secs(10));
    drop(child.stdin.take());
    assert_eq!(child.wait().unwrap().code(), Some(0));
    let line = line.expect("nothing said while stdin was open");
    assert!(line.contains("expected one client id"), "{line}");
}

/// Starts `command` with the event on stdin and waits up to a minute: its
/// exit status, stdout and stderr, or why there are none.
fn shell(mut command: Command) -> Result<Output, String> {
    let mut child =
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("not started: {e}"))?;
    // A shell that exits before reading its input is reported by its output.
    let _ = child.stdin.take().unwrap().write_all(EVENT.as_bytes());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    match rx.recv_timeout(std::time::Duration::from_secs(60)) {
        Ok(out) => out.map_err(|e| format!("not waited for: {e}")),
        Err(_) => Err("did not finish in a minute".to_owned()),
    }
}

/// Whether `out` is lajush's denial for grok, run as a hook command.
fn denied(out: &Output) -> bool {
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    out.status.code() == Some(0) && v["decision"] == "deny" && v["reason"].as_str().is_some_and(|r| r.contains("`run`"))
}

#[cfg(windows)]
#[test]
fn the_hook_command_line_runs_alike_in_cmd_powershell_git_bash_and_with_no_shell() {
    use std::os::windows::process::CommandExt;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hook-shell_{}.d", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("lajush.exe");
    copy_program(&exe);
    let line = lajush::install::hook_command(exe.to_str().unwrap(), "grok").expect("a path of letters, digits, - _ . is safe");
    // Git for Windows in its usual folder, as on the CI runners.
    let bash = r"C:\Program Files\Git\bin\bash.exe";
    let mut cmd = Command::new("cmd");
    cmd.raw_arg(format!("/d /c {line}"));
    let mut powershell = Command::new("powershell");
    powershell.args(["-NoProfile", "-NonInteractive", "-Command", &line]);
    let mut git_bash = Command::new(bash);
    git_bash.args(["-c", &line]);
    let mut words = line.split(' ');
    let mut direct = Command::new(words.next().unwrap());
    direct.args(words);
    let mut report = String::new();
    let mut all = true;
    for (name, command) in [("cmd", cmd), ("powershell", powershell), ("git bash", git_bash), ("no shell", direct)] {
        let result = shell(command);
        let ok = result.as_ref().is_ok_and(denied);
        all &= ok;
        let seen = match &result {
            Ok(out) => format!("exit {:?}, stdout {:?}, stderr {:?}", out.status.code(), text(&out.stdout), text(&out.stderr)),
            Err(why) => why.clone(),
        };
        report.push_str(&format!("\n{name}: {} ({seen})", if ok { "denied" } else { "NOT DENIED" }));
    }
    assert!(all, "the line {line:?}:{report}");
}

#[cfg(windows)]
#[test]
fn a_hook_command_line_is_written_for_a_safe_path() {
    let line = lajush::install::hook_command(r"D:\a-b_c.d\lajush.exe", "codex");
    assert_eq!(line.as_deref(), Some("D:/a-b_c.d/lajush.exe hook codex"));
}

#[cfg(windows)]
#[test]
fn no_hook_command_line_is_written_for_a_path_a_shell_could_read_otherwise() {
    use lajush::install::hook_command;
    let mut unsafe_paths: Vec<String> = (' '..='~')
        .filter(|c| !c.is_ascii_alphanumeric() && !matches!(*c, '-' | '_' | '.' | '\\' | '/'))
        .map(|c| format!(r"C:\a{c}b\x"))
        .collect();
    unsafe_paths.extend([r"\\s\h\x", "x.exe", r"C:\é\x", "C:x", r"C:\a\b:c"].map(String::from));
    for path in unsafe_paths {
        assert_eq!(hook_command(&path, "codex"), None, "{path}");
    }
}

/// On Unix the line runs alike through a POSIX shell and with no shell.
#[cfg(unix)]
#[test]
fn the_hook_command_line_runs_alike_in_sh_and_with_no_shell() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hook-shell_{}.d", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("lajush");
    copy_program(&exe);
    let line = lajush::install::hook_command(exe.to_str().unwrap(), "grok").expect("a path of letters, digits, - _ . is safe");
    let mut sh = Command::new("sh");
    sh.args(["-c", &line]);
    let mut words = line.split(' ');
    let mut direct = Command::new(words.next().unwrap());
    direct.args(words);
    for (name, command) in [("sh", sh), ("no shell", direct)] {
        let out = shell(command).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(denied(&out), "{name}: exit {:?}, stdout {:?}, stderr {:?}", out.status.code(), text(&out.stdout), text(&out.stderr));
    }
}

#[cfg(unix)]
#[test]
fn a_unix_hook_command_line_is_written_for_a_safe_path_only() {
    use lajush::install::hook_command;
    assert_eq!(hook_command("/a-b_c.d/lajush", "codex").as_deref(), Some("/a-b_c.d/lajush hook codex"));
    let mut unsafe_paths: Vec<String> = (' '..='~')
        .filter(|c| !c.is_ascii_alphanumeric() && !matches!(*c, '-' | '_' | '.' | '\\' | '/'))
        .map(|c| format!("/a{c}b/x"))
        .collect();
    unsafe_paths.extend(["x", "lajush", "/é/x", "./x"].map(String::from));
    for path in unsafe_paths {
        assert_eq!(hook_command(&path, "codex"), None, "{path}");
    }
}

/// Run by hand with no client, the hook says what it is instead of waiting
/// for a payload; run by a client that gave none, it never denies.
#[test]
fn a_hook_with_no_client_never_denies_and_never_waits() {
    let out = Command::new(EXE).arg("hook").stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let err = text(&out.stderr);
    assert!(err.contains("not denying") && err.contains("stdin"), "{err}");
}

/// With stdin left open, the hook still exits promptly once it has said
/// what it is: it must not wait for stdin EOF to finish.
#[test]
fn a_hook_with_no_client_exits_while_stdin_is_open() {
    let mut child = Command::new(EXE).arg("hook").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    // The write end of stdin stays open in `child` for the whole wait.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(status.code(), Some(0));
            return;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("hook with no client did not exit within 10 s with stdin open");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A known client gets its denial and the hook exits even though stdin
/// stays open: the payload is read only with a grace period, never to EOF.
#[test]
fn a_hook_for_a_known_client_denies_and_exits_while_stdin_is_open() {
    use std::io::BufRead;
    let mut child =
        Command::new(EXE).arg("hook").arg("grok").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(EVENT.as_bytes()).unwrap();
    stdin.flush().unwrap();
    // stdin stays open: `stdin` is kept alive until the process exits.
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("no denial while stdin was open");
    let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("denial is not JSON ({e}): {line}"));
    assert_eq!(v["decision"], "deny", "{line}");
    drop(stdin);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(status.code(), Some(0));
            return;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("hook for grok did not exit within 10 s with stdin open");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// `hook pi` answers at once with stdin left open, not after its end or the payload grace period:
/// a client with no hook needs no payload. It may have ended before the payload is written.
#[test]
fn a_hook_for_a_client_with_no_hook_exits_while_stdin_is_open() {
    use std::io::BufRead;
    let mut child =
        Command::new(EXE).arg("hook").arg("pi").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    if let Err(e) = stdin.write_all(EVENT.as_bytes()) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
    }
    // stdin stays open: `stdin` is kept alive until the process exits.
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::BufReader::new(stderr).read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("no answer while stdin was open");
    assert!(line.contains("has no hook") && line.contains("extension"), "{line}");
    drop(stdin);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(status.code(), Some(0));
            return;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("hook for pi did not exit within 10 s with stdin open");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
