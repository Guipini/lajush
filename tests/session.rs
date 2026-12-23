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

/// A command that ends the process its shell runs in, from outside the shell.
const END_SHELL: &str = if cfg!(windows) { "taskkill /F /PID $$ >/dev/null" } else { "/bin/sh -c 'kill -9 $PPID'" };

/// `kill -9 $$` ends the command as it ends a bash of its own, and neither the worker nor the next call.
#[test]
fn a_shell_that_ends_itself_leaves_its_worker() {
    let mut s = session(&[]);
    let o = s.run("echo before; kill -9 $$; echo after", None, None, None);
    assert_eq!((o.stdout.as_str(), o.stderr.as_str(), &o.status), ("before\n", "", &Status::Done { exit: 137 }));
    assert_eq!(s.run("echo next", None, None, None).stdout, "next\n");
}

#[test]
fn a_dead_worker_is_reported_promptly() {
    let mut s = session(&[]);
    let start = Instant::now();
    let o = s.run(END_SHELL, None, None, None);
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
    let o = s.run("seq 10000000 21111111", None, None, None);
    assert!(matches!(o.status, Status::Done { .. }), "{o:?}");
    let marker = o.stdout.split("[... lines ").nth(1).unwrap_or_else(|| panic!("{}", &o.stdout[..200]));
    let (range, rest) = marker.split_once(" of 11111112 cut; the first 16777216 bytes are in \"").unwrap();
    let (a, b) = range.split_once('-').unwrap();
    assert!(b.parse::<u64>().unwrap() - a.parse::<u64>().unwrap() > 11_100_000, "{range}");
    let path = rest.split_once('"').unwrap().0;
    assert_eq!(std::fs::metadata(path).unwrap().len(), 16 * 1024 * 1024);
    assert!(o.stdout.len() < 9 * 1024);
    let o = s.run("yes | head -c 100000000", None, None, None);
    let want = "y\n[... 49999999 more of the same line; the first 16777216 bytes are in \"";
    assert!(o.stdout.starts_with(want) && o.stdout.lines().count() == 2, "{}", o.stdout);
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

/// Retired workers are capped: past 16 the oldest is stopped (FIFO), so its
/// background work ends instead of workers piling up for the session's life.
#[test]
fn retired_workers_are_capped_at_sixteen_oldest_stopped_first() {
    let file = std::env::temp_dir().join(format!("lajush_session_retired_cap_{}", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let path = file.to_str().unwrap().replace('\\', "/");
    let mut s = session(&[("LAJUSH_DRAIN_MS", "50")]);
    // The oldest background job would write the file after 30 s if left
    // alone; the cap must stop it long before that, however slow the
    // sixteen calls after it are.
    let o = s.run(&format!("echo $$; (sleep 30; echo x > '{path}') >/dev/null 2>&1 &"), None, None, None);
    assert_eq!(o.status, Status::Background { exit: 0 }, "{o:?}");
    let _oldest_worker: u32 = o.stdout.trim().parse().unwrap();
    for _ in 0..16 {
        let o = s.run("sleep 30 >/dev/null 2>&1 &", None, None, None);
        assert_eq!(o.status, Status::Background { exit: 0 }, "{o:?}");
        assert!(s.retired() <= 16, "retired workers grew past the cap: {}", s.retired());
    }
    assert_eq!(s.retired(), 16);
    assert!(!file.exists(), "the oldest background work was not stopped at the cap");
    {
        // The oldest worker was stopped and waited for at the cap: it is
        // gone, not running and not a zombie, on either platform. (Other
        // tests in this process may leave zombies of their own, so only
        // this worker is checked.)
        #[cfg(target_os = "linux")]
        let alive = {
            assert!(
                std::path::Path::new("/proc/self").try_exists().expect("cannot check /proc"),
                "no /proc to check the oldest worker with"
            );
            std::path::Path::new(&format!("/proc/{_oldest_worker}")).try_exists().expect("cannot check the oldest worker")
        };
        #[cfg(windows)]
        let alive = {
            let out = std::process::Command::new("tasklist").args(["/FI", &format!("PID eq {_oldest_worker}"), "/NH"]).output().unwrap();
            assert!(out.status.success(), "tasklist failed: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).contains(&_oldest_worker.to_string())
        };
        #[cfg(not(any(target_os = "linux", windows)))]
        let alive = false;
        assert!(!alive, "oldest worker {_oldest_worker} still there after the cap");
    }
    s.shutdown();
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

/// A worker started before the config is read runs with the config attached after it: its 10-byte output cap, not the 30,000 of the placeholder, cuts the output.
/// As with `single_forked` above, this runs the exec fallback under the multi-threaded harness; the fork backend is covered by the CLI tests.
#[test]
fn a_single_forked_early_session_runs_once_its_config_is_attached() {
    let mut s = Session::single_forked_early(config(&[]).frame_limit, program(), false);
    s.set_config(config(&[("LAJUSH_OUTPUT_CAP", "10")]));
    let o = s.run("echo hi; echo oops >&2; exit 3", None, None, None);
    assert_eq!((o.stdout.as_str(), o.stderr.as_str(), &o.status), ("hi\n", "oops\n", &Status::Done { exit: 3 }));
    let o = s.run("seq 1 20", None, None, None);
    assert_eq!(o.status, Status::Done { exit: 0 }, "{o:?}");
    assert!(o.stdout.contains("cut"), "the attached 10-byte cap must cut this, not the placeholder's 30,000: {}", o.stdout);
    assert!(o.made > 10, "the command made more than the cap: {o:?}");
}

#[test]
fn a_single_forked_session_is_isolated_from_a_shell_kill() {
    // A command that ends its own shell ends the worker, not the session:
    // the call reports the worker died, and a fresh session works.
    let mut s = single_forked(&[]);
    let o = s.run(END_SHELL, None, None, None);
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

/// Regression only — NOT timer evidence (audit A-1). A foreground
/// `sleep 1` beside a background busy loop, and (Unix) a `read -t 1`
/// whose input stays open with nothing to read, must finish by
/// themselves well inside the parent deadline. But both waits are
/// synchronous on the shell's own thread (the bundled `sleep` sleeps
/// the thread; brush's `read -t` polls its input), so neither needs a
/// worker thread or the runtime's timer driver, and this test would
/// pass even if both were starved. The waits that do need the runtime
/// are guarded by
/// `a_worker_timeout_timer_and_a_second_background_job_run_beside_a_busy_loop`.
#[test]
fn a_foreground_sleep_and_read_finish_beside_a_background_busy_loop() {
    let mut s = session(&[("LAJUSH_DRAIN_MS", "50")]);
    let start = Instant::now();
    let o = s.run("while :; do :; done & sleep 1; echo done", None, Some(CallTimeout::from_millis("timeout_ms", 8000).unwrap()), None);
    assert_eq!(o.stdout.as_str(), "done\n", "{o:?}");
    assert!(matches!(o.status, Status::Done { exit: 0 } | Status::Background { exit: 0 }), "{o:?}");
    assert!(start.elapsed() >= Duration::from_millis(800), "the sleep did not run its second: {:?}", start.elapsed());
    assert!(start.elapsed() < Duration::from_secs(5), "the foreground sleep did not finish beside the busy loop: {:?}", start.elapsed());
    drop(s);

    // The read's input is a fifo a background sleep holds open, so
    // nothing arrives and only its own one-second timeout can end it.
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("lajush_read_timer_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = session(&[("LAJUSH_DRAIN_MS", "50")]);
        let start = Instant::now();
        let o = s.run(
            "mkfifo p; sleep 5 >p & while :; do :; done & read -t 1 x <p; echo done-$?",
            Some(dir.to_str().unwrap()),
            Some(CallTimeout::from_millis("timeout_ms", 8000).unwrap()),
            None,
        );
        assert!(o.stdout.starts_with("done-"), "{o:?}");
        assert!(matches!(o.status, Status::Done { exit: 0 } | Status::Background { exit: 0 }), "{o:?}");
        assert!(start.elapsed() >= Duration::from_millis(800), "the read did not wait for its timeout: {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_secs(5), "the read did not finish beside the busy loop: {:?}", start.elapsed());
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The real D-2 evidence (audit A-1): waits that need the runtime
/// itself, beside a background busy loop that never yields and so holds
/// one worker thread for good. A foreground `timeout 1 sleep 5` ends by
/// its own tokio timer (the `timeout` builtin's), which only a parked
/// worker thread drives — the thread blocking on the runtime parks
/// without driving it — so it must finish by itself in about a second
/// with status 124, far inside the parent deadline; on a one-thread
/// runtime it would end only at that deadline. And a second background
/// job beside the loop must actually run and leave its side effect, not
/// queue behind the loop for ever. Both patterns are cross-platform
/// (bundled `timeout`/`sleep`/`cat`, a plain redirection), so this runs
/// on the Windows leg too, with no cfg.
#[test]
fn a_worker_timeout_timer_and_a_second_background_job_run_beside_a_busy_loop() {
    let mut s = session(&[("LAJUSH_DRAIN_MS", "50")]);
    let start = Instant::now();
    let o = s.run(
        "while :; do :; done & timeout 1 sleep 5; echo done-$?",
        None,
        Some(CallTimeout::from_millis("timeout_ms", 8000).unwrap()),
        None,
    );
    assert_eq!(o.stdout.as_str(), "done-124\n", "{o:?}");
    assert!(matches!(o.status, Status::Done { exit: 0 } | Status::Background { exit: 0 }), "{o:?}");
    assert!(start.elapsed() >= Duration::from_millis(800), "the timeout did not wait its second: {:?}", start.elapsed());
    assert!(start.elapsed() < Duration::from_secs(5), "the timeout timer was starved by the busy loop: {:?}", start.elapsed());
    drop(s);

    // The second background job writes a file while the foreground
    // waits; the file's contents, read back by the foreground, are the
    // proof it ran.
    let dir = std::env::temp_dir().join(format!("lajush_second_job_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = session(&[("LAJUSH_DRAIN_MS", "50")]);
    let start = Instant::now();
    let o = s.run(
        "while :; do :; done & echo x > f & sleep 1; cat f",
        Some(dir.to_str().unwrap()),
        Some(CallTimeout::from_millis("timeout_ms", 8000).unwrap()),
        None,
    );
    assert_eq!(o.stdout.as_str(), "x\n", "the second background job did not run beside the busy loop: {o:?}");
    assert!(matches!(o.status, Status::Done { exit: 0 } | Status::Background { exit: 0 }), "{o:?}");
    assert!(start.elapsed() < Duration::from_secs(5), "the call did not finish beside the busy loop: {:?}", start.elapsed());
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_single_forked_session_kills_detached_work_at_teardown() {
    let dir = std::env::temp_dir().join(format!("lajush_forked_detached_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = single_forked(&[]);
    let sh = if cfg!(windows) { "sh" } else { "/bin/sh" };
    let command = format!("{sh} -c '(sleep 2; echo late > late.txt) & echo started'");
    let o = s.run(&command, Some(dir.to_str().unwrap()), None, None);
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

/// Running: listed in `tasklist`.
#[cfg(windows)]
fn alive(pid: u32) -> bool {
    let out = std::process::Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).split_whitespace().any(|w| w == pid.to_string())
}

/// Running: listed in `/proc` and not ended (a zombie is ended).
#[cfg(unix)]
fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|s| s.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next()).is_some_and(|state| state != "Z"))
}

/// `Session::release_clean` after a clean call: the worker leaves by itself
/// once its request stream closes, and no worker process is left behind.
#[test]
fn release_clean_after_a_clean_call_leaves_no_worker() {
    let mut s = Session::single(config(&[]), program());
    let pid: u32 = s.run("echo $$", None, None, None).stdout.trim().parse().expect("worker pid");
    let o = s.run("true", None, None, None);
    assert!(matches!(o.status, Status::Done { .. }), "{o:?}");
    s.release_clean();
    let start = Instant::now();
    while alive(pid) && start.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(pid), "worker {pid} outlived a clean release");
}

/// A sleeper of the system's `/bin/sh` holds no pipe and is no task of the shell: the call
/// is Done with work still in the worker's job, which `release_clean` then ends.
#[cfg(unix)]
#[test]
fn release_clean_after_a_detached_call_still_ends_the_work() {
    let dir = std::env::temp_dir().join(format!("lajush_session_release_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let late = dir.join("late.txt");
    let mut s = Session::single(config(&[]), program());
    let command = format!("/bin/sh -c '(sleep 2; echo late > \"{}\") >/dev/null 2>&1 & echo started'", late.display());
    let o = s.run(&command, None, None, None);
    assert_eq!(o.stdout, "started\n", "{o:?}");
    assert!(matches!(o.status, Status::Done { .. }), "{o:?}");
    s.release_clean();
    std::thread::sleep(Duration::from_secs(4));
    assert!(!late.exists(), "work left running outlived a release");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The state field of `/proc/{pid}/stat`: `None` when the entry is gone
/// (the process was reaped), otherwise the state letter. This deliberately
/// does NOT use `alive()`: `alive()` counts a zombie as dead, so it cannot
/// tell a reaped worker from one left behind as a zombie.
#[cfg(target_os = "linux")]
fn proc_state(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next().map(str::to_owned)))
}

/// The parent pid of `/proc/{pid}/stat`, or `None` when the entry is gone.
#[cfg(target_os = "linux")]
fn proc_ppid(pid: u32) -> Option<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse().ok()))
}

/// A batch slot that finished must have its worker reaped while another
/// slot is still running — not left as a zombie until the batch exits.
/// Regression test for the `run_batch` + `release_clean` zombie defect:
/// `Worker::release` never waits for the child, so releasing a worker
/// from a batch slot (whose process lives on) left one zombie per clean
/// slot. Batch slots now call `Session::shutdown` instead, which stops
/// and waits for the worker (current and retired alike) at once.
///
/// The first command writes its own worker pid (`$$` is the worker: the
/// shell runs inside the worker process) and then sleeps 2 s, so the
/// test can confirm the pid really is a child of the batch process
/// before the slot ends. The second command sleeps 8 s, so the batch
/// process is still alive for the whole check. The check reads
/// `/proc/{pid}/stat` directly: a missing entry means reaped, state `Z`
/// means the defect is back. Linux-only: `/proc` does not exist on macOS,
/// where the check could not tell a reaped worker from a zombie.
#[cfg(target_os = "linux")]
#[test]
fn a_finished_batch_slot_worker_is_reaped_while_another_slot_runs() {
    let dir = std::env::temp_dir().join(format!("lajush_batch_reap_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pidfile = dir.join("worker.pid");
    let first = format!("echo $$ > {} ; sleep 2", pidfile.display());
    let mut batch = std::process::Command::new(env!("CARGO_BIN_EXE_lajush"))
        .args(["run_batch", &first, "sleep 8"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let batch_pid = batch.id();
    // The fast slot writes its worker pid; wait for it, but fail honestly
    // if the batch ends first — a finished batch cannot show the defect.
    let start = Instant::now();
    while !pidfile.exists() {
        assert!(batch.try_wait().unwrap().is_none(), "the batch ended before its fast slot wrote a pid");
        assert!(start.elapsed() < Duration::from_secs(10), "the fast batch slot never wrote its worker pid");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The file exists once created, but may still be empty for a moment
    // between its creation and the write landing; retry the read briefly.
    let mut pid: u32 = 0;
    let start = Instant::now();
    while pid == 0 {
        if let Ok(text) = std::fs::read_to_string(&pidfile) {
            pid = text.trim().parse().unwrap_or(0);
        }
        assert!(start.elapsed() < Duration::from_secs(2), "the worker pid file stayed unreadable");
        if pid == 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    // Confirm the observed pid is the batch's own worker (a direct child
    // of the batch process) while it is still alive to be seen.
    if let Some(ppid) = proc_ppid(pid) {
        assert_eq!(ppid, batch_pid, "the observed pid {pid} is not a child of the batch process {batch_pid}");
    }
    // Now the slot ends; the worker must be reaped while the batch lives
    // on (the second slot sleeps 8 s). A zombie that persists is the
    // defect; a zombie seen for a moment is not: the worker exits before
    // the slot thread's shutdown waits for it, so state Z is the normal
    // transient between exit and reap, and panicking on first sight of
    // it flakes on a loaded runner (CI run 49274281132, dev code).
    let start = Instant::now();
    let mut zombie_since: Option<Instant> = None;
    loop {
        match proc_state(pid) {
            None => break,
            Some(state) if state == "Z" => {
                let since = *zombie_since.get_or_insert_with(Instant::now);
                assert!(
                    since.elapsed() < Duration::from_secs(2),
                    "worker {pid} is still a zombie 2 s after exiting, while the batch is still running"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Some(_) => {
                assert!(start.elapsed() < Duration::from_secs(5), "worker {pid} was neither reaped nor a zombie after 5 s");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    assert!(batch.try_wait().unwrap().is_none(), "the batch ended before the reap check — the check is vacuous");
    let status = batch.wait().unwrap();
    assert!(status.success(), "the batch itself failed: {status}");
    let _ = std::fs::remove_dir_all(&dir);
}
