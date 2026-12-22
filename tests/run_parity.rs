//! Differential parity for `lajush run` (#26 C2): the same command through
//! the worker backend (the behavioral oracle) and the single-process
//! backend must give the same status and the same bytes on each stream.
//!
//! On Windows single-process is the default and the worker is forced with
//! `LAJUSH_FORCE_WORKER=1`; elsewhere the worker is the default and
//! single-process is forced with `LAJUSH_FORCE_SINGLE_PROCESS=1`, so the
//! shared execution core is exercised on both CI legs. The forced
//! off-Windows path has no job containment (see `src/single_process.rs`),
//! so the lifecycle cases that need it are Windows-only, as is the
//! `kill -9 $$` interception (lajush's `kill` builtin is Windows-only;
//! off Windows the shell's own kill ends the single process by signal,
//! which is why single-process is not the default there).

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn lajush() -> Command {
    Command::new(env!("CARGO_BIN_EXE_lajush"))
}

/// One backend's run: status code, stdout, stderr, and how long it took.
struct Ran {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    elapsed: Duration,
}

/// Runs `args` (after `run`) on one backend, with `stdin` piped when
/// given and `envs` set on top of this process's environment.
fn run_backend(single: bool, args: &[&str], stdin: Option<&[u8]>, envs: &[(&str, &str)]) -> Ran {
    let start = Instant::now();
    let mut command = lajush();
    command
        .arg("run")
        .args(args)
        .env("LAJUSH_FORCE_WORKER", if single { "0" } else { "1" })
        .env("LAJUSH_FORCE_SINGLE_PROCESS", if single { "1" } else { "0" })
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in envs {
        command.env(name, value);
    }
    let mut child = command.spawn().expect("run lajush");
    // Bounded, with the streams read on their own threads: a run that
    // hangs, or a descendant left holding a stream pipe after lajush
    // ends, fails here naming the case instead of hanging the whole
    // suite (observed on Linux CI at 81202f2, where the Test step ran
    // past 35 minutes with no test named).
    let stdin_thread = stdin.map(|bytes| {
        let mut pipe = child.stdin.take().unwrap();
        let bytes = bytes.to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        })
    });
    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
    let mut stdout_pipe = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut bytes);
        let _ = stdout_tx.send(bytes);
    });
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
    let mut stderr_pipe = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut bytes);
        let _ = stderr_tx.send(bytes);
    });
    let deadline = start + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("single={single} args={args:?}: lajush did not end within 60s");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = stdout_rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_else(|_| panic!("single={single} args={args:?}: stdout pipe still held open after lajush ended"));
    let stderr = stderr_rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_else(|_| panic!("single={single} args={args:?}: stderr pipe still held open after lajush ended"));
    if let Some(thread) = stdin_thread {
        let _ = thread.join();
    }
    Ran { code: status.code(), stdout, stderr, elapsed: start.elapsed() }
}

/// Bytes with the parts that legitimately differ between two runs made
/// equal: the kept-output file's path in a cut line, and the elapsed
/// milliseconds in a timeout/died line.
fn normalized(bytes: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes).into_owned();
    let mut out = String::new();
    for line in text.lines() {
        let mut line = line.to_owned();
        if line.contains("bytes cut")
            && let (Some(a), Some(b)) = (line.find('"'), line.rfind('"'))
            && a < b
        {
            line.replace_range(a + 1..b, "FILE");
        }
        for marker in ["timed out after ", "died after "] {
            if let Some(at) = line.find(marker) {
                let rest = &line[at + marker.len()..];
                let digits = rest.chars().take_while(char::is_ascii_digit).count();
                if digits > 0 {
                    line.replace_range(at + marker.len()..at + marker.len() + digits, "N");
                }
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    if !text.is_empty() && !text.ends_with('\n') {
        out.pop();
    }
    out.into_bytes()
}

/// Asserts both backends agree on `args`, and returns the worker's run
/// for case-specific assertions.
fn parity(args: &[&str], stdin: Option<&[u8]>, envs: &[(&str, &str)]) -> Ran {
    let worker = run_backend(false, args, stdin, envs);
    let single = run_backend(true, args, stdin, envs);
    assert_eq!(
        (worker.code, normalized(&worker.stdout), normalized(&worker.stderr)),
        (single.code, normalized(&single.stdout), normalized(&single.stderr)),
        "backends disagree on {args:?}: worker stdout {:?} stderr {:?}; single stdout {:?} stderr {:?}",
        String::from_utf8_lossy(&worker.stdout),
        String::from_utf8_lossy(&worker.stderr),
        String::from_utf8_lossy(&single.stdout),
        String::from_utf8_lossy(&single.stderr),
    );
    worker
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn basic_commands_and_exit_statuses_match() {
    for command in [
        "true",
        "false",
        "echo hello",
        "echo out; echo err >&2",
        "exit 0",
        "exit 1",
        "exit 2",
        "exit 42",
        "exit 125",
        "exit 127",
        "exit 255",
        // Past 255 the worker's status is a byte; single-process keeps
        // the same byte, it does not widen or truncate differently.
        "exit 256",
        "exit 300",
        "exit 65535",
        "(exit 7); echo $?",
        "echo a | tr a b | cat",
        "x=5; echo $((x * 2))",
        "for i in 1 2 3; do echo $i; done",
        "printf 'no newline'",
        "printf 'a\\tb\\n'",
    ] {
        parity(&[command], None, &[]);
    }
    let out = parity(&["echo out-ok; echo 'error: something failed' >&2; exit 3"], None, &[]);
    assert_eq!((out.code, text(&out.stdout), text(&out.stderr)), (Some(3), "out-ok\n".into(), "error: something failed\n".into()));
}

/// `run` ends as `bash -c` does: the EXIT trap runs once, last, and only an `exit` in it changes the status.
#[test]
fn the_exit_trap_runs_when_the_command_ends() {
    for (command, code, stdout) in [
        ("trap 'echo bye:$?' EXIT; echo hi", 0, "hi\nbye:0\n"),
        ("trap 'echo bye:$?' EXIT; exit 3", 3, "bye:3\n"),
        ("trap 'echo bye:$?' EXIT; false", 1, "bye:1\n"),
        ("trap 'exit 7' EXIT; exit 3", 7, ""),
        ("trap false EXIT; true", 0, ""),
        ("set -e; trap 'echo bye:$?' EXIT; false; echo no", 1, "bye:1\n"),
        ("trap 'echo bye' EXIT; trap - EXIT; echo hi", 0, "hi\n"),
        ("trap 'echo bye' EXIT; (echo sub); x=$(echo cap); echo $x | cat", 0, "sub\ncap\nbye\n"),
        ("trap 'echo bye' EXIT; printf 'a\\nb\\n' | xargs -n1 echo", 0, "a\nb\nbye\n"),
        ("d=$(mktemp -d); trap 'rm -rf \"$d\"; [ -e \"$d\" ] || echo gone' EXIT; echo x > \"$d/f\"; cat \"$d/f\"", 0, "x\ngone\n"),
        ("awk 'BEGIN { system(\"trap \\\"echo bye\\\" EXIT; echo hi\") }'", 0, "hi\nbye\n"),
    ] {
        let out = parity(&[command], None, &[]);
        assert_eq!((out.code, text(&out.stdout)), (Some(code), stdout.into()), "{command}: {}", text(&out.stderr));
    }
}

#[test]
fn the_shell_is_named_bash() {
    let out = parity(&["echo \"$0 $#\""], None, &[]);
    assert_eq!((out.code, text(&out.stdout)), (Some(0), "bash 0\n".into()), "{}", text(&out.stderr));
}

#[test]
#[cfg(target_os = "linux")]
fn single_process_teardown_does_not_wait_out_the_freeze_bound() {
    let out = run_backend(true, &["true"], None, &[]);
    assert_eq!(out.code, Some(0), "{}", text(&out.stderr));
    assert!(out.elapsed < Duration::from_millis(800), "single-process true took {:?}; the freeze bound is 1s", out.elapsed);
}

#[test]
fn errors_match() {
    for args in [
        &["--nope", "true"][..],
        &["--cap", "x", "true"][..],
        &["--timeout-ms", "0", "true"][..],
        &["--fail-fast", "true"][..],
        &["echo a", "echo b"][..],
        &["if then fi"][..],
        &["echo 'unterminated"][..],
        &["no_such_command_lajush_parity"][..],
        &["--cwd", "/no/such/dir/lajush-parity", "true"][..],
    ] {
        parity(args, None, &[]);
    }
    // A broken config is status 2 and the command does not run, either way.
    let out = parity(&["echo should-not-print"], None, &[("LAJUSH_OUTPUT_CAP", "lots")]);
    assert_eq!((out.code, text(&out.stdout)), (Some(2), String::new()));
    // A short command fits the smallest frame, either way; a command
    // past the frame limit is refused before it runs (in file_commands_match,
    // where the command can be longer than one argument may be).
    let out = parity(&["echo fits"], None, &[("LAJUSH_FRAME_LIMIT", "65536")]);
    assert_eq!((out.code, text(&out.stdout)), (Some(0), "fits\n".into()));
}

#[test]
fn stdin_matches() {
    parity(&["cat"], Some(b"hello\n"), &[]);
    parity(&["cat; echo done"], Some(b""), &[]);
    parity(&["wc -c"], Some(&[0u8, 1, 2, 255, 254, b'\n']), &[]);
    parity(&["read line; echo \"got:$line\""], Some(b"one\ntwo\n"), &[]);
    // No stdin passed on: the null device, either way.
    let out = parity(&["cat; echo done"], None, &[]);
    assert_eq!(text(&out.stdout), "done\n");
    // The worker's stdin variable is internal: the command never sees it.
    let out = parity(&["echo ${LAJUSH_WORKER_STDIN:-unset}"], Some(b"x"), &[]);
    assert_eq!(text(&out.stdout), "unset\n");
}

#[test]
fn cwd_and_env_match() {
    let dir = std::env::temp_dir().join(format!("lajush_parity_cwd_{}", std::process::id()));
    std::fs::create_dir_all(dir.join("inner")).unwrap();
    std::fs::write(dir.join("inner").join("marker.txt"), "x").unwrap();
    parity(&["--cwd", dir.to_str().unwrap(), "ls inner"], None, &[]);
    parity(&["echo $LAJUSH_PARITY_VAR"], None, &[("LAJUSH_PARITY_VAR", "present")]);
    parity(&["--cwd", dir.to_str().unwrap(), "cd inner; cat marker.txt"], None, &[]);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn file_commands_match() {
    let dir = std::env::temp_dir().join(format!("lajush_parity_file_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["command.sh", "with space.sh", "ünïcode.sh"] {
        let file = dir.join(name);
        std::fs::write(&file, "echo from-file; exit 5").unwrap();
        let out = parity(&["--file", file.to_str().unwrap()], None, &[]);
        assert_eq!((out.code, text(&out.stdout)), (Some(5), "from-file\n".into()));
    }
    // Missing file: 125, even with a broken config, either way.
    let missing = dir.join("missing.sh");
    let out = parity(&["--file", missing.to_str().unwrap()], None, &[("LAJUSH_OUTPUT_CAP", "lots")]);
    assert_eq!(out.code, Some(125));
    // Not UTF-8: 125 either way.
    let bad = dir.join("bad.sh");
    std::fs::write(&bad, [0xff, 0xfe]).unwrap();
    let out = parity(&["--file", bad.to_str().unwrap()], None, &[]);
    assert_eq!(out.code, Some(125));
    // Past the frame limit: refused with 125 before it runs, either way,
    // even though no frame carries it single-process.
    let huge = dir.join("huge.sh");
    std::fs::write(&huge, format!("echo should-not-print #{}", "x".repeat(70_000))).unwrap();
    let out = parity(&["--file", huge.to_str().unwrap()], None, &[("LAJUSH_FRAME_LIMIT", "65536")]);
    assert_eq!(out.code, Some(125), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "");
    // From stdin: the command does not also get the stdin.
    let out = parity(&["--file", "-"], Some(b"echo from-stdin; cat; echo end"), &[]);
    assert_eq!(text(&out.stdout), "from-stdin\nend\n");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn output_and_cap_match() {
    // Empty, one stream, both, binary, UTF-8.
    parity(&["printf ''"], None, &[]);
    parity(&["printf 'x' >&2"], None, &[]);
    parity(&["printf '\\001\\002\\377\\n'"], None, &[]);
    parity(&["echo 'héllo wörld'"], None, &[]);
    // Cap boundaries: under, at, over, far over, on each stream.
    for cap in ["10", "100"] {
        for command in ["seq 1 3", "seq 1 20", "seq 1 200", "seq 1 200 >&2", "seq 1 200; seq 1 200 >&2"] {
            parity(&["--cap", cap, command], None, &[]);
        }
    }
    // Cap 0 is raw and uncut, either way.
    let out = parity(&["--cap", "0", "seq 1 5000 | wc -l"], None, &[]);
    assert_eq!(text(&out.stdout).trim(), "5000");
    // The configured cap applies when no --cap is given, either way.
    let out = parity(&["seq 1 20"], None, &[("LAJUSH_OUTPUT_CAP", "10")]);
    assert!(text(&out.stdout).contains("bytes cut"), "{}", text(&out.stdout));
}

#[test]
fn large_concurrent_output_matches() {
    // A megabyte on each stream at once, uncut: neither backend may
    // deadlock on a full pipe or lose bytes.
    let command = "seq 1 200000 & seq 1 200000 >&2 & wait";
    let worker = run_backend(false, &["--cap", "0", command], None, &[]);
    let single = run_backend(true, &["--cap", "0", command], None, &[]);
    assert_eq!(worker.code, Some(0));
    assert_eq!((worker.code, worker.stdout.len(), worker.stderr.len()), (single.code, single.stdout.len(), single.stderr.len()));
    assert_eq!(worker.stdout, single.stdout);
    assert_eq!(worker.stderr, single.stderr);
}

#[test]
fn timeouts_match() {
    let out = parity(&["--timeout-ms", "300", "sleep 30"], None, &[]);
    assert_eq!(out.code, Some(124));
    assert!(text(&out.stderr).contains("timed out after"), "{}", text(&out.stderr));
    assert!(out.elapsed < Duration::from_secs(10), "{:?}", out.elapsed);
    // Output before the deadline is kept, either way.
    let out = parity(&["--timeout-ms", "500", "echo before; sleep 30"], None, &[]);
    assert_eq!((out.code, text(&out.stdout)), (Some(124), "before\n".into()));
    // A busy loop cannot stall the deadline, either way.
    let out = parity(&["--timeout-ms", "500", "echo before; while :; do :; done"], None, &[]);
    assert_eq!((out.code, text(&out.stdout)), (Some(124), "before\n".into()));
    // Blocked on stdin past the deadline. (Stdin is a pipe nobody writes
    // to or closes until the run ends: the helper holds it open.)
    for single in [false, true] {
        let start = Instant::now();
        let mut child = lajush()
            .args(["run", "--timeout-ms", "500", "cat; echo done"])
            .env("LAJUSH_FORCE_WORKER", if single { "0" } else { "1" })
            .env("LAJUSH_FORCE_SINGLE_PROCESS", if single { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run lajush");
        let _held_stdin = child.stdin.take().unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(124), "single={single}: {}", text(&out.stderr));
        assert!(start.elapsed() < Duration::from_secs(10), "single={single}: {:?}", start.elapsed());
    }
}

/// The first output arrives while the command still runs, on both
/// backends: streaming, not buffered at the end.
#[test]
fn output_streams_before_the_command_ends() {
    for single in [false, true] {
        let mut child = lajush()
            .args(["run", "--cap", "0", "echo first; sleep 3; echo second"])
            .env("LAJUSH_FORCE_WORKER", if single { "0" } else { "1" })
            .env("LAJUSH_FORCE_SINGLE_PROCESS", if single { "1" } else { "0" })
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("run lajush");
        let mut stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        // The reader keeps the pipe open after the first chunk and reads
        // to the end: dropping it here would close lajush's stdout under
        // the second line, and 141 (reader gone) would be the right
        // status, not the 0 this test asserts.
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let n = stdout.read(&mut buf).unwrap_or(0);
            let _ = tx.send(buf[..n].to_vec());
            let mut rest = Vec::new();
            let _ = stdout.read_to_end(&mut rest);
            let _ = tx.send(rest);
        });
        let first =
            rx.recv_timeout(Duration::from_secs(2)).unwrap_or_else(|_| panic!("single={single}: no output before the command ended"));
        assert_eq!(text(&first), "first\n", "single={single}");
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0), "single={single}");
        let rest = rx.recv_timeout(Duration::from_secs(2)).unwrap_or_else(|_| panic!("single={single}: no output after the first chunk"));
        assert_eq!(text(&rest), "second\n", "single={single}");
    }
}

/// Race-sensitive basics, repeated: a backend that only usually works
/// fails here. Twenty each, as the #26 gate requires on Windows; the
/// same count runs on Linux, where it is cheap.
#[test]
fn repeated_runs_match() {
    for i in 0..20 {
        let worker = run_backend(false, &["echo ok"], None, &[]);
        let single = run_backend(true, &["echo ok"], None, &[]);
        assert_eq!(
            (worker.code, text(&worker.stdout), text(&worker.stderr)),
            (single.code, text(&single.stdout), text(&single.stderr)),
            "run {i}"
        );
        assert_eq!(single.code, Some(0), "run {i}: {}", text(&single.stderr));
    }
}

/// Background work left behind ends with the run, on both backends, and
/// a background child holding the output pipe does not hang the run.
#[test]
fn background_work_ends_with_the_run() {
    let dir = std::env::temp_dir().join(format!("lajush_parity_bg_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut runs = Vec::new();
    for single in [false, true] {
        let late = dir.join(if single { "late-single.txt" } else { "late-worker.txt" });
        let command = format!("(sleep 2; echo late > '{}') >/dev/null 2>&1 & echo started", late.display().to_string().replace('\\', "/"));
        let out = run_backend(single, &[&command], None, &[("LAJUSH_STARTUP_TRACE", "1")]);
        assert_eq!(text(&out.stdout), "started\n", "single={single}: {}", text(&out.stderr));
        assert!(out.elapsed < Duration::from_secs(10), "single={single}: {:?}", out.elapsed);
        runs.push((single, out, late.exists()));
    }
    std::thread::sleep(Duration::from_secs(4));
    for (single, out, existed_at_return) in &runs {
        let late = dir.join(if *single { "late-single.txt" } else { "late-worker.txt" });
        let age = std::fs::metadata(&late).and_then(|m| m.modified()).map(|t| t.elapsed().unwrap_or_default()).unwrap_or_default();
        assert!(
            !late.exists(),
            "single={single} background work outlived the run: elapsed={:?} code={:?} existed_at_return={existed_at_return} late_age={age:?} late={:?} stderr={}",
            out.elapsed,
            out.code,
            std::fs::read_to_string(&late).unwrap_or_default(),
            text(&out.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(dir);
    // Holding the pipe: the drain wait bounds it, either way.
    let out = parity(&["(sleep 5; echo late) & echo started"], None, &[("LAJUSH_DRAIN_MS", "200")]);
    assert_eq!(text(&out.stdout), "started\n");
    assert!(out.elapsed < Duration::from_secs(10), "{:?}", out.elapsed);
}

/// A program that detached itself (its parent gone, a session of its own) ends with a single-process run too, before its next step.
#[test]
#[cfg(target_os = "linux")]
fn a_detached_program_ends_with_a_single_process_run() {
    let dir = std::env::temp_dir().join(format!("lajush_parity_detached_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for _ in 0..10 {
        let command =
            "setsid -f sh -c 'sleep 1; echo > late' >/dev/null 2>&1; (sh -c 'sleep 1; echo > late' >/dev/null 2>&1 &); echo started";
        let out = run_backend(true, &["--cwd", dir.to_str().unwrap(), command], None, &[]);
        assert_eq!((out.code, text(&out.stdout)), (Some(0), "started\n".into()), "{}", text(&out.stderr));
    }
    std::thread::sleep(Duration::from_secs(2));
    assert!(!dir.join("late").exists(), "a detached program went on");
    let _ = std::fs::remove_dir_all(dir);
}

/// Ending a timed-out command's program must not send its shell on to the next step, on either backend.
#[test]
fn a_timed_out_command_runs_no_next_step() {
    let dir = std::env::temp_dir().join(format!("lajush_parity_next_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for single in [false, true] {
        for _ in 0..12 {
            let args = ["--timeout-ms", "500", "--cwd", dir.to_str().unwrap(), "sleep 30; echo > late"];
            assert_eq!(run_backend(single, &args, None, &[]).code, Some(124), "single={single}");
        }
        std::thread::sleep(Duration::from_millis(300));
        assert!(!dir.join("late").exists(), "single={single}: the next step ran");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A command that ends its own shell: 137 and the `died` line on both
/// backends. Windows-only: lajush's `kill` builtin is what single-process
/// intercepts there (see the module docs).
#[test]
#[cfg(windows)]
fn killing_the_shell_matches() {
    for command in ["kill -9 $$", "kill $$"] {
        let out = parity(&[command], None, &[]);
        assert_eq!(out.code, Some(137), "{command}: {}", text(&out.stderr));
        assert!(text(&out.stderr).contains("died"), "{command}: {}", text(&out.stderr));
    }
    // Output written before the kill: single-process keeps it; the
    // worker may lose the chunk racing its own death (observed on
    // Windows CI: worker stdout empty, single "before"). That race is
    // the worker's, not a contract to reproduce by dropping output, so
    // only the status and the died line are pinned here, and `after`
    // must not run on either backend.
    for single in [false, true] {
        let out = run_backend(single, &["echo before; kill -9 $$; echo after"], None, &[]);
        assert_eq!(out.code, Some(137), "single={single}: {}", text(&out.stderr));
        assert!(text(&out.stderr).contains("died"), "single={single}: {}", text(&out.stderr));
        assert!(!text(&out.stdout).contains("after"), "single={single}: {}", text(&out.stdout));
        if single {
            assert_eq!(text(&out.stdout), "before\n", "single-process keeps output written before the kill");
        }
    }
    let out = parity(&["--cap", "0", "kill -9 $$"], None, &[]);
    assert_eq!(out.code, Some(137));
}

/// A nested `lajush run` inside a run: the inner single-process joins
/// its job nested inside the outer run's containment, and its background
/// work still ends with it. Windows-only, where containment is a job.
#[test]
#[cfg(windows)]
fn nested_run_is_contained() {
    let exe = env!("CARGO_BIN_EXE_lajush").replace('\\', "/");
    let dir = std::env::temp_dir().join(format!("lajush_parity_nested_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for single in [false, true] {
        let late = dir.join(if single { "nested-single.txt" } else { "nested-worker.txt" });
        let inner =
            format!("(sleep 2; echo late > '{}') >/dev/null 2>&1 & echo inner-started", late.display().to_string().replace('\\', "/"));
        let command = format!("'{exe}' run \"{inner}\"");
        let out = run_backend(single, &[&command], None, &[]);
        assert_eq!(text(&out.stdout), "inner-started\n", "single={single}: {}", text(&out.stderr));
        assert_eq!(out.code, Some(0), "single={single}");
    }
    std::thread::sleep(Duration::from_secs(4));
    assert!(!dir.join("nested-worker.txt").exists(), "nested worker background work outlived the run");
    assert!(!dir.join("nested-single.txt").exists(), "nested single-process background work outlived the run");
    let _ = std::fs::remove_dir_all(dir);
}

/// The backend that actually ran is provable from the startup trace,
/// without touching the measured lane: single-process marks its job and
/// readiness under one pid, the worker marks its own process.
#[test]
fn trace_names_the_backend() {
    let single = run_backend(true, &["true"], None, &[("LAJUSH_STARTUP_TRACE", "1")]);
    let err = text(&single.stderr);
    #[cfg(windows)]
    {
        assert!(err.contains("c2-job-assigned"), "no C2 job mark: {err}");
        assert!(err.contains("c2-ready"), "no C2 ready mark: {err}");
        let pids: std::collections::HashSet<&str> =
            err.lines().filter_map(|l| l.split_whitespace().nth(2)).filter(|f| f.starts_with("pid=")).collect();
        assert_eq!(pids.len(), 1, "single-process trace shows more than one process: {err}");
    }
    #[cfg(not(windows))]
    assert!(err.contains("c2-ready"), "no C2 ready mark: {err}");
    let worker = run_backend(false, &["true"], None, &[("LAJUSH_STARTUP_TRACE", "1")]);
    let err = text(&worker.stderr);
    assert!(err.contains("worker-ready"), "no worker mark: {err}");
    assert!(!err.contains("c2-job-assigned"), "worker run joined a C2 job: {err}");
}

/// Ctrl-Break ends the run with the console's status on both backends,
/// and nothing is left running: neither backend installs a handler, so
/// the contract is the worker's by construction. (Ctrl-C cannot be
/// generated to a new process group — Windows disables it there — and
/// generating it to the whole console would signal every parallel test;
/// it reaches the same default handler Ctrl-Break does, in a process
/// with no handler of its own either way.) Windows-only.
#[test]
#[cfg(windows)]
fn ctrl_break_matches() {
    use std::os::windows::process::CommandExt;
    // CREATE_NEW_PROCESS_GROUP: the child leads its own group, so the
    // console event reaches it (and its tree) and not this test.
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CTRL_BREAK_EVENT: u32 = 1;
    for single in [false, true] {
        let mut child = lajush()
            .args(["run", "echo ready; sleep 30"])
            .env("LAJUSH_FORCE_WORKER", if single { "0" } else { "1" })
            .env("LAJUSH_FORCE_SINGLE_PROCESS", if single { "1" } else { "0" })
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .expect("run lajush");
        let pid = child.id();
        // Wait for the command to be running before signalling it.
        let mut stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let n = stdout.read(&mut buf).unwrap_or(0);
            let _ = tx.send(buf[..n].to_vec());
        });
        let ready = rx.recv_timeout(Duration::from_secs(10)).expect("the command never started");
        assert_eq!(text(&ready), "ready\n", "single={single}");
        // SAFETY: plain arguments; the group is the child's own.
        let sent = unsafe { windows_sys::Win32::System::Console::GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) };
        assert_ne!(sent, 0, "GenerateConsoleCtrlEvent({CTRL_BREAK_EVENT}, {pid}) failed: {}", std::io::Error::last_os_error());
        let start = Instant::now();
        let out = child.wait_with_output().unwrap();
        assert!(start.elapsed() < Duration::from_secs(10), "single={single}: the run did not end");
        // The console's termination status, the same either way:
        // STATUS_CONTROL_C_EXIT.
        assert_eq!(out.status.code(), Some(-1073741510), "single={single}: {:?}", out.status);
    }
}
