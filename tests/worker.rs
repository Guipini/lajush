//! Checks of `lajush worker` through its frame protocol, the way the MCP
//! server drives it. PATH is limited to the system folders and every
//! wait has a deadline, as in the engine tests.

use lajush::frame::{read_frame, write_frame};
use lajush::job::Job;
use lajush::proto::{Reply, Request, chunk_capacity};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(30);
const FRAME_LIMIT: u32 = 16 * 1024 * 1024;

#[cfg(windows)]
fn system_path() -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    format!(r"{root}\System32;{root}")
}

#[cfg(unix)]
fn system_path() -> String {
    "/usr/bin:/bin".into()
}

/// One command's result as the worker reported it.
#[derive(Debug, Default)]
struct Run {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit: u8,
    pipes_closed: bool,
    background: u32,
    chunk_sizes: Vec<usize>,
    /// Chunks for other request ids seen while waiting.
    others: Vec<Reply>,
}

impl Run {
    fn out(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    fn err(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

struct Worker {
    child: Child,
    job: Job,
    requests: Option<ChildStdin>,
    replies: Receiver<Option<Reply>>,
    frame_limit: u32,
}

impl Worker {
    fn start(env: &[(&str, &str)]) -> Self {
        let frame_limit = env.iter().find(|(k, _)| *k == "LAJUSH_FRAME_LIMIT").map_or(FRAME_LIMIT, |(_, v)| v.parse().unwrap());
        let mut command = Command::new(env!("CARGO_BIN_EXE_lajush"));
        // Unix: a job is a session, which the worker must start to be assigned.
        #[cfg(unix)]
        lajush::job::prepare(&mut command);
        let mut child = command
            .arg("worker")
            .current_dir(std::env::temp_dir())
            .envs(env.iter().copied())
            .env("PATH", system_path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn lajush worker");
        let job = Job::new().unwrap();
        job.assign(&child).unwrap();
        let requests = child.stdin.take();
        let mut frames = child.stdout.take().unwrap();
        let (tx, replies) = channel();
        std::thread::spawn(move || {
            loop {
                match read_frame(&mut frames, frame_limit) {
                    Ok(Some(f)) => {
                        if tx.send(Some(Reply::decode(&f).expect("well-formed reply"))).is_err() {
                            return;
                        }
                    }
                    // End of stream (clean or not) is reported as None.
                    _ => {
                        let _ = tx.send(None);
                        return;
                    }
                }
            }
        });
        let w = Self { child, job, requests, replies, frame_limit };
        assert_eq!(w.next(DEADLINE), Some(Reply::Ready), "worker says Ready first");
        w
    }

    fn next(&self, wait: Duration) -> Option<Reply> {
        match self.replies.recv_timeout(wait) {
            Ok(r) => r,
            Err(RecvTimeoutError::Timeout) => panic!("no reply within {wait:?}"),
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }

    fn send(&mut self, id: u64, cwd: Option<&str>, command: &str) {
        let req = Request::Run { id, cwd: cwd.map(Into::into), command: command.into() };
        write_frame(self.requests.as_mut().unwrap(), &req.encode(), self.frame_limit).unwrap();
    }

    /// Replies until `Done` for `id`.
    fn collect(&self, id: u64) -> Run {
        let start = Instant::now();
        let mut run = Run::default();
        loop {
            let left = DEADLINE.checked_sub(start.elapsed()).expect("request finished within the deadline");
            match self.next(left).expect("worker still running") {
                Reply::Stdout { id: i, bytes } if i == id => {
                    run.chunk_sizes.push(bytes.len());
                    run.stdout.extend(bytes);
                }
                Reply::Stderr { id: i, bytes } if i == id => {
                    run.chunk_sizes.push(bytes.len());
                    run.stderr.extend(bytes);
                }
                Reply::Done { id: i, exit, pipes_closed, background } if i == id => {
                    run.exit = exit;
                    run.pipes_closed = pipes_closed;
                    run.background = background;
                    return run;
                }
                other => run.others.push(other),
            }
        }
    }

    /// Ends the request stream, as the server does when it retires a worker.
    fn close(&mut self) {
        drop(self.requests.take());
    }

    /// Waits up to `wait` for the worker process to exit.
    fn exited_within(&mut self, wait: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < wait {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn run(&mut self, id: u64, command: &str) -> Run {
        self.send(id, None, command);
        self.collect(id)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.job.terminate(1);
        let _ = self.child.wait();
    }
}

/// Waits for its turn among the tests that keep processors busy without end: side by side they would take the time that
/// some of them measure.
fn busy_turn() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

#[test]
fn output_comes_before_done() {
    let mut w = Worker::start(&[]);
    let r = w.run(1, "echo hi; echo oops >&2; exit 0");
    assert_eq!((r.out(), r.err(), r.exit, r.pipes_closed), ("hi\n".into(), "oops\n".into(), 0, true));
    let (native, said) = if cfg!(windows) { ("cmd /c echo native", "native\r\n") } else { ("/bin/echo native", "native\n") };
    let r = w.run(2, native);
    assert_eq!((r.out(), r.exit), (said.into(), 0));
    // Nothing for either request arrives after its Done.
    assert!(matches!(w.replies.recv_timeout(Duration::from_millis(300)), Err(RecvTimeoutError::Timeout)));
}

#[test]
fn commands_never_read_the_request_stream() {
    let mut w = Worker::start(&[]);
    let r = w.run(1, "cat");
    assert_eq!((r.out(), r.exit), (String::new(), 0));
    // A system program that reads stdin: it must find it empty.
    let r = w.run(2, if cfg!(windows) { "findstr x" } else { "/usr/bin/grep x" });
    assert_eq!((r.out(), r.exit), (String::new(), 1));
    assert_eq!(w.run(3, "echo still here").out(), "still here\n");
}

#[test]
fn nothing_persists_between_requests() {
    let mut w = Worker::start(&[]);
    let first = w.run(1, "pwd").out();
    let r = w.run(2, "cd ..; export LAJUSH_T=1; f() { :; }; alias a=b; pwd");
    assert_ne!(r.out(), first, "cd worked inside the request");
    let r = w.run(3, "pwd; echo \"[$LAJUSH_T]\"; type -t f a; true");
    assert_eq!(r.out(), format!("{first}[]\n"));
}

/// A second request after the one-request hint runs fresh; hint hidden.
#[test]
fn a_single_request_hint_still_serves_further_requests_fresh() {
    let mut w = Worker::start(&[("LAJUSH_WORKER_SINGLE", "1")]);
    let first = w.run(1, "cd ..; export LAJUSH_T=1; f() { :; }; echo \"[$LAJUSH_WORKER_SINGLE]\"; pwd");
    assert_eq!(first.exit, 0, "{}", first.err());
    assert!(first.out().starts_with("[]\n"), "hint hidden: {:?}", first.out());
    let second = w.run(2, "pwd; echo \"[$LAJUSH_T]\"; type -t f; true");
    assert_eq!(second.exit, 0, "{}", second.err());
    assert_ne!(second.out(), first.out(), "cd and exports do not persist");
    assert!(second.out().contains("[]\n"), "fresh shell: {:?}", second.out());
    assert_eq!(w.run(3, "echo third").out(), "third\n");
}

#[test]
fn a_worker_ignores_settings_it_does_not_use() {
    let mut w = Worker::start(&[("LAJUSH_OUTPUT_CAP", "zzz"), ("LAJUSH_MAX_CALLS", "many")]);
    let r = w.run(1, "echo still here");
    assert_eq!((r.out(), r.exit), ("still here\n".into(), 0));
}

#[test]
fn exit_ends_the_request_not_the_worker() {
    let mut w = Worker::start(&[]);
    assert_eq!(w.run(1, "exit 3").exit, 3);
    assert_eq!(w.run(2, "(exit 4)").exit, 4);
    assert_eq!(w.run(3, "echo after").out(), "after\n");
}

#[test]
fn cwd_is_applied_and_a_bad_one_is_reported() {
    let mut w = Worker::start(&[]);
    let dir = std::env::temp_dir().join(format!("lajush_worker_cwd_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("marker.txt"), "m").unwrap();
    w.send(1, Some(dir.to_str().unwrap()), "cat marker.txt");
    assert_eq!(w.collect(1).out(), "m");
    let missing = dir.join("missing");
    w.send(2, Some(missing.to_str().unwrap()), "echo ran");
    let r = w.collect(2);
    assert_eq!((r.out(), r.exit), (String::new(), 1));
    assert!(r.err().contains("missing"), "{}", r.err());
    assert_eq!(w.run(3, "echo next").out(), "next\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn late_output_keeps_its_request_id() {
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "100")]);
    let r = w.run(1, "(sleep 2; echo late) & echo now");
    assert_eq!((r.out(), r.pipes_closed), ("now\n".into(), false));
    let start = Instant::now();
    let mut late = Vec::new();
    let mut id = 2;
    while !late.iter().any(|r| matches!(r, Reply::Stdout { id: 1, bytes } if bytes == b"late\n")) {
        assert!(start.elapsed() < DEADLINE, "late output never arrived: {late:?}");
        let r = w.run(id, "sleep 0.2");
        late.extend(r.others);
        id += 1;
    }
}

#[test]
fn output_bytes_arrive_exactly_within_chunk_limits() {
    let mut w = Worker::start(&[("LAJUSH_FRAME_LIMIT", "65536")]);
    let r = w.run(1, "s=$(printf '%200000s' ''); printf '%s\\303\\251' \"$s\"");
    let mut expected = vec![b' '; 200_000];
    expected.extend("é".as_bytes());
    assert_eq!(r.stdout.len(), expected.len());
    assert!(r.stdout == expected);
    assert!(r.chunk_sizes.iter().all(|&n| n <= chunk_capacity(65536)), "{:?}", r.chunk_sizes);
}

#[test]
fn a_dead_worker_closes_its_frame_stream_promptly() {
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "50")]);
    let (command, said) = if cfg!(windows) {
        ("sleep 30 >/dev/null 2>&1 & cmd /c echo started", "started\r\n")
    } else {
        ("sleep 30 >/dev/null 2>&1 & /bin/echo started", "started\n")
    };
    let r = w.run(1, command);
    assert_eq!(r.out(), said);
    let start = Instant::now();
    while w.job.active_processes().unwrap() < 2 {
        assert!(start.elapsed() < Duration::from_secs(10), "the background sleep never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    w.child.kill().unwrap();
    // The background sleep must not hold the frame stream open.
    let start = Instant::now();
    loop {
        match w.replies.recv_timeout(Duration::from_secs(5)) {
            Ok(None) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Some(_)) => {}
            Err(RecvTimeoutError::Timeout) => panic!("frame stream still open 5 s after the worker died"),
        }
    }
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn done_is_not_starved_by_a_flooding_background_writer() {
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "100")]);
    w.send(1, None, "yes & echo now");
    let start = Instant::now();
    let mut chunks = 0u64;
    loop {
        let left = Duration::from_secs(2).checked_sub(start.elapsed()).expect("Done within 2 s under a flood");
        match w.replies.recv_timeout(left) {
            Ok(Some(Reply::Done { id: 1, pipes_closed, .. })) => {
                assert!(!pipes_closed, "yes still holds the output pipe");
                break;
            }
            Ok(Some(_)) => chunks += 1,
            Ok(None) | Err(RecvTimeoutError::Disconnected) => panic!("worker ended"),
            Err(RecvTimeoutError::Timeout) => panic!("no Done within 2 s ({chunks} chunks seen)"),
        }
    }
    assert!(chunks > 0, "the flood was running");
}

#[test]
fn a_shell_error_is_reported_and_the_worker_goes_on() {
    let mut w = Worker::start(&[]);
    let r = w.run(1, "echo before; if then");
    assert_ne!(r.exit, 0);
    assert!(!r.err().is_empty(), "the error is on stderr");
    assert_eq!(w.run(2, "echo next").out(), "next\n");
}

#[test]
fn running_background_work_is_counted() {
    let _turn = busy_turn();
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "100")]);
    assert_eq!(w.run(1, "echo hi").background, 0);
    assert_eq!(w.run(2, "echo a | cat | cat; x=$(echo y)").background, 0);
    assert_eq!(w.run(3, "sleep 0.1 & wait").background, 0);
    assert_eq!(w.run(4, "while :; do :; done >/dev/null 2>&1 &").background, 1);
    assert_eq!(w.run(5, "echo after").background, 1, "the count is for the whole worker");
}

#[test]
fn background_work_started_any_way_is_counted() {
    let _turn = busy_turn();
    for command in [
        "(while :; do :; done &) >/dev/null 2>&1",
        "(while :; do sleep 0.2; done &) >/dev/null 2>&1",
        // Neither the job table nor the output pipes show this one.
        "(exec >/dev/null 2>&1; while :; do :; done &)",
        "{ exec >/dev/null 2>&1; while :; do :; done & }",
        if cfg!(windows) { "ping -n 30 127.0.0.1 >/dev/null &" } else { "/bin/sleep 30 >/dev/null &" },
        "sleep 30 >/dev/null 2>&1 &",
    ] {
        let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "100")]);
        assert!(w.run(1, command).background >= 1, "{command}");
    }
}

#[test]
fn an_idle_worker_exits_when_its_requests_end() {
    let mut w = Worker::start(&[]);
    w.run(1, "echo hi");
    w.close();
    assert!(w.exited_within(Duration::from_secs(2)));
}

#[test]
fn a_closed_worker_waits_for_its_background_jobs() {
    let file = std::env::temp_dir().join(format!("lajush_worker_bg_{}", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let path = file.to_str().unwrap().replace('\\', "/");
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "50")]);
    // This form leaves the request's pipes closed, so only the task count
    // can keep the worker alive.
    let r = w.run(1, &format!("{{ exec >/dev/null 2>&1; (sleep 1; echo x > '{path}') & }}"));
    assert!(r.pipes_closed && r.background >= 1, "{r:?}");
    w.close();
    assert!(w.exited_within(Duration::from_secs(10)), "the worker exits once the job ends");
    assert!(file.exists(), "the job ran to its end before the worker exited");
    let _ = std::fs::remove_file(&file);
}

#[cfg(windows)]
#[test]
fn a_closed_worker_waits_for_a_detached_writer() {
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "50")]);
    // `start /b` leaves ping running outside the shell's jobs, writing into
    // the request's output pipe for about two seconds.
    let r = w.run(1, "cmd /c start /b ping -n 3 127.0.0.1");
    assert_eq!(r.background, 0, "no task: only the pipe shows the writer");
    w.close();
    assert!(!w.exited_within(Duration::from_millis(1000)), "the worker waits while the pipe is held");
    assert!(w.exited_within(Duration::from_secs(10)), "and exits once it closes");
    // ping's summary comes at its end, well after the close: the wait is
    // what delivered it.
    let late: Vec<u8> = w
        .replies
        .try_iter()
        .flatten()
        .filter_map(|r| match r {
            Reply::Stdout { id: 1, bytes } => Some(bytes),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(String::from_utf8_lossy(&late).contains("statistics"), "{}", String::from_utf8_lossy(&late));
}

#[test]
fn a_closed_worker_stays_while_a_task_runs() {
    let _turn = busy_turn();
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "50")]);
    w.run(1, "while :; do :; done >/dev/null 2>&1 &");
    w.close();
    assert!(!w.exited_within(Duration::from_millis(1500)));
}

impl Worker {
    /// Replies until `Done` for `id`, or `None` if `wait` passes first:
    /// a starved worker must fail the test, not hang the suite.
    fn collect_within(&self, id: u64, wait: Duration) -> Option<Run> {
        let start = Instant::now();
        let mut run = Run::default();
        loop {
            let left = wait.checked_sub(start.elapsed())?;
            match self.replies.recv_timeout(left) {
                Ok(Some(Reply::Stdout { id: i, bytes })) if i == id => run.stdout.extend(bytes),
                Ok(Some(Reply::Stderr { id: i, bytes })) if i == id => run.stderr.extend(bytes),
                Ok(Some(Reply::Done { id: i, exit, pipes_closed, background })) if i == id => {
                    run.exit = exit;
                    run.pipes_closed = pipes_closed;
                    run.background = background;
                    return Some(run);
                }
                Ok(Some(other)) => run.others.push(other),
                Ok(None) | Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) => return None,
            }
        }
    }
}

#[test]
fn busy_jobs_do_not_starve_the_timeout_timer_or_a_candidate() {
    let _turn = busy_turn();
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "50")]);
    let (mut started, mut id) = (0, 1);
    for (target, bound) in [(2, 3), (4, 3), (8, 5)] {
        while started < target {
            let r = w.run(id, "while :; do :; done >/dev/null 2>&1 &");
            assert_eq!(r.background as usize, started + 1, "{target} busy jobs counted");
            started += 1;
            id += 1;
        }
        let start = Instant::now();
        w.send(id, None, "timeout 1 sleep 5; echo rc=$?");
        let r = w
            .collect_within(id, Duration::from_secs(bound + 2))
            .unwrap_or_else(|| panic!("timeout timer starved beside {target} busy jobs"));
        assert!(start.elapsed() <= Duration::from_secs(bound), "{target} busy: {:?}", start.elapsed());
        assert_eq!(r.out(), "rc=124\n", "{target} busy jobs");
        id += 1;
    }
    let start = Instant::now();
    w.send(id, None, "sleep 1; echo candidate-done");
    let r = w.collect_within(id, Duration::from_secs(7)).expect("candidate starved beside 8 busy jobs");
    assert!(start.elapsed() <= Duration::from_secs(5), "candidate: {:?}", start.elapsed());
    assert_eq!(r.out(), "candidate-done\n");
}

#[test]
fn a_heartbeat_keeps_ticking_beside_busy_jobs() {
    let _turn = busy_turn();
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "50")]);
    for id in 1..=4 {
        w.run(id, "while :; do :; done >/dev/null 2>&1 &");
    }
    w.send(5, None, "for i in 1 2 3 4 5 6 7 8 9 10; do echo tick; sleep 0.1; done");
    let start = Instant::now();
    let (mut ticks, mut last, mut worst) = (0, None::<Instant>, Duration::ZERO);
    loop {
        let Some(left) = Duration::from_secs(15).checked_sub(start.elapsed()) else {
            panic!("heartbeat unfinished after 15 s with {ticks} ticks");
        };
        match w.replies.recv_timeout(left) {
            Ok(Some(Reply::Stdout { id: 5, bytes })) => {
                for _ in bytes.split(|b| *b == b'\n').filter(|line| *line == b"tick") {
                    if let Some(previous) = last {
                        worst = worst.max(previous.elapsed());
                    }
                    last = Some(Instant::now());
                    ticks += 1;
                }
            }
            Ok(Some(Reply::Done { id: 5, .. })) => break,
            Ok(Some(_)) => {}
            Ok(None) | Err(RecvTimeoutError::Disconnected) => panic!("worker ended during the heartbeat after {ticks} ticks"),
            Err(RecvTimeoutError::Timeout) => panic!("heartbeat unfinished after 15 s with {ticks} ticks"),
        }
    }
    assert_eq!(ticks, 10);
    assert!(worst <= Duration::from_secs(1), "worst heartbeat gap {worst:?}");
}

/// D-2 (#24): at the admission cap a further shell task is rejected at once, not queued behind busy jobs, `wait` says so, and the foreground
/// stays responsive.
#[test]
fn a_task_past_the_admission_cap_is_rejected_not_queued() {
    let _turn = busy_turn();
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "50"), ("LAJUSH_MAX_SHELL_TASKS", "4")]);
    for id in 1..=4 {
        assert_eq!(w.run(id, "while :; do :; done >/dev/null 2>&1 &").background, id as u32);
    }
    let start = Instant::now();
    w.send(5, None, "sleep 0.2 & wait; echo rc=$?");
    let r = w.collect_within(5, Duration::from_secs(3)).expect("rejection is prompt, not a queue");
    assert!(start.elapsed() <= Duration::from_secs(3), "{:?}", start.elapsed());
    let told = "wait: sleep 0.2: lajush: too many concurrent shell tasks (limit: 4); task not started\n";
    assert_eq!((r.out().as_str(), r.err().as_str(), r.exit), ("rc=0\n", told, 0), "the fifth task was rejected");
    let start = Instant::now();
    w.send(6, None, "timeout 1 sleep 5; echo rc=$?");
    let r = w.collect_within(6, Duration::from_secs(3)).expect("foreground responsive at the cap");
    assert!(start.elapsed() <= Duration::from_secs(3));
    assert_eq!(r.out(), "rc=124\n");
}

/// D-2 (#24): nested work past a small cap finishes or fails explicitly
/// in bounded time; it never waits for a permit its parent holds.
#[test]
fn nested_work_past_a_small_cap_never_hangs() {
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "50"), ("LAJUSH_MAX_SHELL_TASKS", "2")]);
    for (id, command) in [
        (1, "(echo a | cat | cat); echo rc=$?"),
        (2, "x=$(echo $(echo deep)); echo \"x=$x rc=$?\""),
        (3, "echo a | cat | cat | cat; echo rc=$?"),
        (4, "sleep 0.1 & wait; echo alive rc=$?"),
    ] {
        let start = Instant::now();
        w.send(id, None, command);
        let r = w.collect_within(id, Duration::from_secs(5)).unwrap_or_else(|| panic!("nested work hung: {command}"));
        assert!(start.elapsed() <= Duration::from_secs(5), "{command}: {:?}", start.elapsed());
        if id == 4 {
            assert_eq!(r.out(), "alive rc=0\n", "permits are reusable after rejection");
        }
    }
}

/// D-2 (#24): killing an internal busy job and closing the worker are
/// bounded; session termination ends the worker with no orphan wait.
#[test]
fn teardown_beside_a_busy_job_is_bounded() {
    let _turn = busy_turn();
    let mut w = Worker::start(&[("LAJUSH_DRAIN_MS", "50")]);
    w.run(1, "while :; do :; done >/dev/null 2>&1 &");
    let start = Instant::now();
    w.send(2, None, "kill %1; echo rc=$?");
    let r = w.collect_within(2, Duration::from_secs(3)).expect("kill of an internal job answers");
    assert!(start.elapsed() <= Duration::from_secs(3));
    // The drain wait is 50 ms and background work is running, so on a
    // loaded Windows runner the reader thread can deliver the echo chunk
    // just after Done; the answer is still bounded, so collect it.
    let mut out = r.out();
    let late_deadline = Instant::now() + Duration::from_secs(2);
    while !out.starts_with("rc=") && Instant::now() < late_deadline {
        match w.replies.recv_timeout(late_deadline.saturating_duration_since(Instant::now())) {
            Ok(Some(Reply::Stdout { id: 2, bytes })) => out.push_str(&String::from_utf8_lossy(&bytes)),
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert!(out.starts_with("rc="), "{out:?}");
    w.close();
    assert!(!w.exited_within(Duration::from_millis(1000)), "the busy job keeps the worker alive");
    let start = Instant::now();
    let _ = w.job.terminate(1);
    assert!(w.exited_within(Duration::from_secs(3)), "termination ends the worker");
    assert!(start.elapsed() <= Duration::from_secs(3));
}
