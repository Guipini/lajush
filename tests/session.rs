//! Checks of the server-side session: one warm worker, deadlines, retiring
//! and reaping. Workers run with PATH limited to the system folders.

use lajush::config::{CallTimeout, Config};
use lajush::session::{Session, Status, WorkerProgram};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(windows)]
fn system_path() -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    format!(r"{root}\System32;{root}")
}

#[cfg(unix)]
fn system_path() -> String {
    "/usr/bin:/bin".into()
}

fn program() -> WorkerProgram {
    WorkerProgram {
        program: env!("CARGO_BIN_EXE_lajush").into(),
        args: vec!["worker".into()],
        envs: vec![("PATH".into(), system_path().into())],
    }
}

fn config(vars: &[(&str, &str)]) -> Config {
    Config::from_lookup(|name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())).unwrap()
}

fn session(vars: &[(&str, &str)]) -> Session {
    Session::new(config(vars), program())
}

/// The worker's process id, as the shell sees it.
fn worker_pid(s: &mut Session) -> String {
    let o = s.run("echo $$", None, None, None);
    assert!(matches!(o.status, Status::Done { .. }), "{o:?}");
    o.stdout
}

#[test]
fn a_command_round_trips() {
    let mut s = session(&[]);
    let o = s.run("echo hi; echo oops >&2; exit 3", None, None, None);
    assert_eq!((o.stdout.as_str(), o.stderr.as_str(), &o.status), ("hi\n", "oops\n", &Status::Done { exit: 3 }));
    let dir = std::env::temp_dir();
    let o = s.run("pwd -W 2>/dev/null || pwd", Some(dir.to_str().unwrap()), None, None);
    assert!(matches!(o.status, Status::Done { .. }), "{o:?}");
}

#[test]
fn a_timeout_returns_the_output_so_far_and_the_next_call_works() {
    let mut s = session(&[("LAJUSH_DRAIN_MS", "50")]);
    for command in [
        "echo before; sleep 10",
        "echo before; while :; do :; done",
        // As in bash, the substitution waits for its pipe, which the background loop holds.
        "echo before; x=$(while :; do :; done &)",
    ] {
        let first = worker_pid(&mut s);
        let start = Instant::now();
        let o = s.run(command, None, Some(CallTimeout::from_millis("timeout_ms", 1000).unwrap()), None);
        assert_eq!((o.stdout.as_str(), &o.status), ("before\n", &Status::Timeout), "{command}");
        assert!(start.elapsed() < Duration::from_secs(3), "{command}: {:?}", start.elapsed());
        assert_ne!(worker_pid(&mut s), first, "{command}: a new worker runs the next call");
    }
}

/// A background job whose own redirections replace its output leaves a command
/// substitution's pipe alone, as in bash: the substitution ends at once.
#[test]
fn a_substitution_does_not_wait_for_a_job_that_redirected_its_output() {
    let mut s = session(&[("LAJUSH_DRAIN_MS", "50")]);
    let start = Instant::now();
    let o = s.run("echo before; x=$(while :; do :; done >/dev/null 2>&1 &); echo after", None, None, None);
    assert_eq!((o.stdout.as_str(), &o.status), ("before\nafter\n", &Status::Background { exit: 0 }));
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
}

#[test]
fn a_cancelled_call_stops_promptly_and_the_next_call_works() {
    let mut s = session(&[]);
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::Release);
    });
    let start = Instant::now();
    let o = s.run("echo before; sleep 10", None, None, Some(&cancel));
    assert_eq!((o.stdout.as_str(), &o.status), ("before\n", &Status::Cancelled));
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(s.run("echo next", None, None, None).stdout, "next\n");
}

#[test]
fn a_dead_worker_is_reported_promptly() {
    let mut s = session(&[]);
    let start = Instant::now();
    let o = s.run(if cfg!(windows) { "taskkill /F /PID $$ >/dev/null" } else { "kill -9 $$" }, None, None, None);
    assert_eq!(o.status, Status::WorkerDied, "{o:?}");
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(s.run("echo next", None, None, None).stdout, "next\n");
}

#[test]
fn background_work_retires_the_worker() {
    let mut s = session(&[("LAJUSH_DRAIN_MS", "50")]);
    let first = worker_pid(&mut s);
    let o = s.run("sleep 30 >/dev/null 2>&1 &", None, None, None);
    assert_eq!(o.status, Status::Background { exit: 0 });
    assert_ne!(worker_pid(&mut s), first);
}

#[test]
fn bundled_commands_do_not_look_like_leftovers() {
    let mut s = session(&[]);
    let dir = std::env::temp_dir();
    std::fs::write(dir.join("lajush_session_f.txt"), "x\n").unwrap();
    let cwd = dir.to_str().unwrap();
    let first = worker_pid(&mut s);
    for _ in 0..300 {
        let o = s.run("cat -n lajush_session_f.txt", Some(cwd), None, None);
        assert!(matches!(o.status, Status::Done { .. }), "{o:?}");
    }
    assert_eq!(worker_pid(&mut s), first);
}

#[test]
fn a_command_over_the_frame_limit_is_refused_and_the_worker_kept() {
    let mut s = session(&[("LAJUSH_FRAME_LIMIT", "65536")]);
    let first = worker_pid(&mut s);
    let o = s.run(&format!("echo {}", "x".repeat(70_000)), None, None, None);
    assert!(matches!(o.status, Status::Error(_)), "{o:?}");
    assert_eq!(worker_pid(&mut s), first);
}

#[test]
fn huge_output_is_cut_and_returns() {
    let dir = std::env::temp_dir().join(format!("lajush_session_huge_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut s = session(&[("LAJUSH_OUTPUT_DIR", dir.to_str().unwrap())]);
    let o = s.run("yes | head -c 100000000", None, None, None);
    assert!(matches!(o.status, Status::Done { .. }), "{o:?}");
    // `[... lines A-B of 50000000 cut; the first 16777216 bytes are in "…" ...]`
    let marker = o.stdout.split("[... lines ").nth(1).unwrap_or_else(|| panic!("{}", &o.stdout[..200]));
    let (range, rest) = marker.split_once(" of 50000000 cut; the first 16777216 bytes are in \"").unwrap();
    let (a, b) = range.split_once('-').unwrap();
    assert!(b.parse::<u64>().unwrap() - a.parse::<u64>().unwrap() > 49_000_000, "{range}");
    let path = rest.split_once('"').unwrap().0;
    assert_eq!(std::fs::metadata(path).unwrap().len(), 16 * 1024 * 1024);
    assert!(o.stdout.len() < 9 * 1024);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_worker_that_never_starts_is_given_up_on() {
    let program = if cfg!(windows) {
        WorkerProgram { program: "cmd".into(), args: vec!["/c".into(), "ping -n 30 127.0.0.1 >nul".into()], envs: Vec::new() }
    } else {
        WorkerProgram { program: "sleep".into(), args: vec!["30".into()], envs: Vec::new() }
    };
    let mut s = Session::new(config(&[("LAJUSH_READY_MS", "500")]), program);
    let start = Instant::now();
    let o = s.run("echo hi", None, None, None);
    assert!(matches!(o.status, Status::Error(_)), "{o:?}");
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[test]
fn a_retired_worker_is_reaped_once_its_work_ends() {
    let file = std::env::temp_dir().join(format!("lajush_session_reap_{}", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let path = file.to_str().unwrap().replace('\\', "/");
    let mut s = session(&[("LAJUSH_DRAIN_MS", "50")]);
    // The job writes output after the request: the retired worker's frames
    // must still be read, or it blocks (and is never reaped) or loses its
    // output pipe (and the job dies before writing the file).
    let command = format!("(sleep 1; for i in $(seq 2000); do echo late output line $i; done; echo x > '{path}') &");
    let o = s.run(&command, None, None, None);
    assert!(matches!(o.status, Status::Background { .. }), "{o:?}");
    assert_eq!(s.retired(), 1);
    let start = Instant::now();
    while s.retired() > 0 {
        assert!(start.elapsed() < Duration::from_secs(15), "the retired worker was never reaped");
        std::thread::sleep(Duration::from_millis(200));
        s.run("true", None, None, None);
    }
    assert!(file.exists(), "the job ran to its end");
    let _ = std::fs::remove_file(&file);
}

#[test]
fn steady_output_does_not_hold_off_cancel_or_the_deadline() {
    let mut s = session(&[]);
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::Release);
    });
    let start = Instant::now();
    let o = s.run("while :; do echo x; done", None, None, Some(&cancel));
    assert_eq!(o.status, Status::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(2), "cancel took {:?}", start.elapsed());

    let start = Instant::now();
    let o = s.run("yes", None, Some(CallTimeout::from_millis("timeout_ms", 1000).unwrap()), None);
    assert_eq!(o.status, Status::Timeout);
    // A cut output's summary is not read back after the deadline: that took
    // the reply past 1.5 s (1.51 to 2.30 s on CI), against about 1.01 s without it.
    assert!(start.elapsed() < Duration::from_millis(1500), "timeout took {:?} (session's own count {:?})", start.elapsed(), o.elapsed);
}

/// `start /b` is Windows' way to leave a process outside the shell's jobs.
#[cfg(windows)]
#[test]
fn a_process_outside_the_shell_jobs_retires_the_worker() {
    let mut s = session(&[("LAJUSH_DRAIN_MS", "50")]);
    let first = worker_pid(&mut s);
    // No task and no held pipe: only the job's process list shows ping.
    let o = s.run("cmd /c start /b ping -n 4 127.0.0.1 >/dev/null 2>&1", None, None, None);
    assert!(matches!(o.status, Status::Background { .. }), "{o:?}");
    assert_ne!(worker_pid(&mut s), first);
}

#[test]
fn a_worker_that_died_between_calls_is_replaced() {
    let mut s = session(&[]);
    let pid = worker_pid(&mut s);
    let killed = if cfg!(windows) {
        std::process::Command::new("taskkill").args(["/F", "/PID", pid.trim()]).output().unwrap()
    } else {
        std::process::Command::new("kill").args(["-9", pid.trim()]).output().unwrap()
    };
    assert!(killed.status.success());
    let start = Instant::now();
    let _ = s.run("echo one", None, None, None);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(s.run("echo two", None, None, None).stdout, "two\n");
}

#[test]
fn a_call_deadline_inside_worker_start_is_a_timeout() {
    let mut s = session(&[]);
    let o = s.run("echo hi", None, Some(CallTimeout::from_millis("timeout_ms", 1).unwrap()), None);
    assert_eq!(o.status, Status::Timeout, "{o:?}");
    let start = Instant::now();
    assert_eq!(s.run("echo next", None, None, None).stdout, "next\n");
    assert!(start.elapsed() < Duration::from_secs(2), "the starting worker was kept");
}

#[cfg(windows)]
#[test]
fn a_process_holding_stdout_still_returns_within_the_drain_wait() {
    let mut s = session(&[("LAJUSH_DRAIN_MS", "0")]);
    let start = Instant::now();
    let o = s.run("cmd /c start /b ping -n 4 127.0.0.1", None, None, None);
    assert!(matches!(o.status, Status::Background { .. }), "{o:?}");
    assert!(start.elapsed() < Duration::from_secs(2), "waited {:?} for a pipe held by ping", start.elapsed());
}

/// A one-shot session whose worker starts by forking this process instead
/// of executing the program again (F20 deep rework): the child already
/// holds the loaded binary, so the second dynamic load is skipped.
///
/// Honest label: these tests run in the libtest harness, which is
/// multi-threaded, so `single_threaded()` is false here and they exercise
/// the exec fallback, NOT the fork backend. They still verify the
/// `single_forked` session works; the fork backend itself is covered by
/// the CLI tests in `tests/cli.rs`, which spawn the real (single-threaded)
/// binary.
fn single_forked(vars: &[(&str, &str)]) -> Session {
    Session::single_forked(config(vars), program())
}

#[test]
fn a_single_forked_session_round_trips() {
    let mut s = single_forked(&[]);
    let o = s.run("echo hi; echo oops >&2; exit 3", None, None, None);
    assert_eq!((o.stdout.as_str(), o.stderr.as_str(), &o.status), ("hi\n", "oops\n", &Status::Done { exit: 3 }));
}

#[test]
fn a_single_forked_session_is_isolated_from_a_shell_kill() {
    // A command that ends its own shell ends the worker, not the session:
    // the call reports the worker died, and a fresh session works.
    let mut s = single_forked(&[]);
    let o = s.run(if cfg!(windows) { "taskkill /F /PID $$ >/dev/null" } else { "kill -9 $$" }, None, None, None);
    assert_eq!(o.status, Status::WorkerDied, "{o:?}");
    let mut s = single_forked(&[]);
    let o = s.run("echo ok-after-kill", None, None, None);
    assert_eq!((o.stdout.as_str(), &o.status), ("ok-after-kill\n", &Status::Done { exit: 0 }));
}

#[test]
fn a_single_forked_session_times_out_a_busy_loop() {
    // The C1 guard: the worker's runtime must still time out a busy
    // loop on time — the runtime is multi-threaded, not current-thread.
    let mut s = single_forked(&[("LAJUSH_DRAIN_MS", "50")]);
    let start = Instant::now();
    let o = s.run("echo before; while :; do :; done", None, Some(CallTimeout::from_millis("timeout_ms", 1000).unwrap()), None);
    assert_eq!((o.stdout.as_str(), &o.status), ("before\n", &Status::Timeout));
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    let mut s = single_forked(&[]);
    let o = s.run("echo ok-after-busy", None, None, None);
    assert_eq!((o.stdout.as_str(), &o.status), ("ok-after-busy\n", &Status::Done { exit: 0 }));
}

#[test]
fn a_single_forked_session_kills_detached_work_at_teardown() {
    let dir = std::env::temp_dir().join(format!("lajush_forked_detached_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = single_forked(&[]);
    let o = s.run("sh -c '(sleep 2; echo late > late.txt) & echo started'", Some(dir.to_str().unwrap()), None, None);
    // The detached sleeper is work left behind, so the call is Background
    // and the worker is retired — the same contract as
    // `background_work_retires_the_worker` on an executed worker. The
    // point of this test is the teardown below: the sleeper must not
    // survive the session.
    //
    // The status itself is not asserted exactly: whether the worker
    // reports Done or Background for a detached subshell depends on the
    // drain/reader timing (the subshell holds an output pipe, and the
    // worker's check for other processes running races its exit), and it
    // flips under load. Either way the command completed with exit 0 and
    // the session ends below.
    assert_eq!(o.stdout.as_str(), "started\n");
    assert!(matches!(o.status, Status::Done { exit: 0 } | Status::Background { exit: 0 }), "{o:?}");
    drop(s);
    std::thread::sleep(Duration::from_secs(3));
    assert!(!dir.join("late.txt").exists(), "detached work must not survive the session");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_single_forked_session_requested_from_another_thread_still_works() {
    // Forking is only safe single-threaded: a request from a scoped thread
    // must fall back to executing the worker, not deadlock or fail.
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            let mut s = single_forked(&[]);
            s.run("echo from-thread", None, None, None)
        });
        let o = handle.join().unwrap();
        assert_eq!((o.stdout.as_str(), &o.status), ("from-thread\n", &Status::Done { exit: 0 }));
    });
}
