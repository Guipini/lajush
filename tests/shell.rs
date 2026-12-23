//! Bash's own answers to a few thousand scripts, replayed through lajush's shell. `tools/record_shell.py` records them and checks them against the
//! bash of the machine. A script under `differing` is one that lajush does not yet answer as bash does.
#![cfg(target_os = "linux")]
use serde_json::Value;
use std::io::{Read as _, Write as _};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The process groups of the scripts that run, and when each is killed if it has not ended.
static RUNNING: Mutex<Vec<(libc::pid_t, Instant)>> = Mutex::new(Vec::new());

/// What a shell answered: standard output, the status as a shell gives it, and whether it wrote to standard error.
#[derive(Debug, PartialEq)]
struct Answer {
    out: String,
    status: i64,
    err: bool,
}

/// The limits that `ulimit` prints in the answers, as `tools/record_shell.py` sets them: a machine's own depend on its memory and settings.
const LIMITS: [(libc::__rlimit_resource_t, libc::rlim_t, Option<libc::rlim_t>); 6] = [
    (libc::RLIMIT_CORE, 0, None),
    (libc::RLIMIT_STACK, 8 << 20, None),
    (libc::RLIMIT_NOFILE, 4096, Some(4096)),
    (libc::RLIMIT_NPROC, 10_000, Some(10_000)),
    (libc::RLIMIT_SIGPENDING, 10_000, Some(10_000)),
    (libc::RLIMIT_MEMLOCK, 1 << 20, Some(1 << 20)),
];

/// Give the calling process [`LIMITS`], with calls that are safe between fork and exec.
fn set_limits() -> std::io::Result<()> {
    for (kind, soft, hard) in LIMITS {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: `limit` is a valid place to write to.
        if unsafe { libc::getrlimit(kind, &raw mut limit) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        limit = libc::rlimit { rlim_cur: soft, rlim_max: hard.unwrap_or(limit.rlim_max) };
        // SAFETY: `limit` is a valid limit to read.
        if unsafe { libc::setrlimit(kind, &raw const limit) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Run one script as `bash` would be started, in a folder and a session of its own.
/// @param shell: lajush under the name `bash`; @param case: the script and how it is given; @param folder: a new, empty folder; @param limit: how long it may take.
fn answer(shell: &Path, case: &Value, folder: &Path, limit: Duration) -> Answer {
    std::fs::create_dir_all(folder).unwrap();
    let script = case["run"].as_str().unwrap();
    let by_stdin = case["stdin"].as_bool().unwrap_or(false);
    let mut command = Command::new(shell);
    if by_stdin {
        command.args(["--norc", "--noprofile"]);
    } else {
        command.args(["-c", script]);
    }
    command.env_clear().envs([("PATH", "/usr/bin:/bin"), ("LC_ALL", "C.UTF-8"), ("TZ", "UTC")]).env("HOME", folder).current_dir(folder);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // SAFETY: between fork and exec only async-signal-safe calls are made. Descriptors that this process was given are no part of the answers.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            if libc::close_range(3, libc::c_uint::MAX, libc::CLOSE_RANGE_CLOEXEC as libc::c_int) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            set_limits()
        });
    }
    let mut child = command.spawn().unwrap();
    let group = libc::pid_t::try_from(child.id()).unwrap();
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner).push((group, Instant::now() + limit));
    let mut given = child.stdin.take().unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    std::thread::scope(|threads| {
        threads.spawn(move || {
            if by_stdin {
                let _ended_early = given.write_all(script.as_bytes());
            }
        });
        let mut pipe = child.stderr.take().unwrap();
        let err = &mut err;
        threads.spawn(move || pipe.read_to_end(err).unwrap());
        child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    });
    let status = child.wait().unwrap();
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner).retain(|(pid, _)| *pid != group);
    std::fs::remove_dir_all(folder).unwrap();
    let status = status.code().unwrap_or_else(|| -status.signal().unwrap());
    let out = String::from_utf8_lossy(&out).replace(folder.to_str().unwrap(), "<D>");
    Answer { out, status: status.into(), err: !err.is_empty() }
}

/// Kill every script that runs past its limit, until all are answered. @param done: how many are answered; @param all: how many there are.
fn end_what_hangs(done: &AtomicUsize, all: usize) {
    while done.load(Ordering::Relaxed) < all {
        std::thread::sleep(Duration::from_millis(100));
        for (group, _) in RUNNING.lock().unwrap_or_else(PoisonError::into_inner).iter().filter(|(_, end)| Instant::now() > *end) {
            // SAFETY: the group is that of a child this test started and has not waited for.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
    }
}

/// The cases whose answer is, or is not, bash's. @param list: `cases` or `differing`; @param same: which ones to give; @param limit: how long a script may take.
/// One that waits a tenth of a second for another program can answer otherwise on a busy machine, in bash as well, so it is asked again alone.
fn answered(list: &str, same: bool, limit: Duration) -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let recorded: Value = serde_json::from_str(&std::fs::read_to_string(root.join("tests/shell/bash.json")).unwrap()).unwrap();
    let cases = recorded[list].as_array().unwrap();
    let work = std::env::temp_dir().join(format!("lajush_shell_{list}_{}", std::process::id()));
    std::fs::create_dir_all(&work).unwrap();
    let shell = work.join("bash");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_lajush"), &shell).unwrap();
    let (next, done, found) = (AtomicUsize::new(0), AtomicUsize::new(0), Mutex::new(Vec::new()));
    std::thread::scope(|threads| {
        threads.spawn(|| end_what_hangs(&done, cases.len()));
        for _ in 0..std::thread::available_parallelism().unwrap().get() {
            threads.spawn(|| {
                while let Some((n, case)) = Some(next.fetch_add(1, Ordering::Relaxed)).and_then(|n| Some((n, cases.get(n)?))) {
                    let got = answer(&shell, case, &work.join(n.to_string()), limit);
                    done.fetch_add(1, Ordering::Relaxed);
                    let bash = bash_says(case);
                    if (got == bash) == same {
                        found.lock().unwrap().push((n, format!("{}\n  bash   {bash:?}\n  lajush {got:?}", case["run"].as_str().unwrap())));
                    }
                }
            });
        }
    });
    let mut found: Vec<(usize, String)> = found.into_inner().unwrap();
    if !same {
        found.retain(|(n, _)| answer(&shell, &cases[*n], &work.join(n.to_string()), limit) != bash_says(&cases[*n]));
    }
    std::fs::remove_dir_all(&work).unwrap();
    found.into_iter().map(|(_, text)| text).collect()
}

/// What bash answered to a case. @param case: the case as recorded.
fn bash_says(case: &Value) -> Answer {
    Answer { out: case["out"].as_str().unwrap().to_owned(), status: case["status"].as_i64().unwrap(), err: case["err"].as_bool().unwrap() }
}

#[test]
fn the_shell_answers_as_bash_does() {
    let wrong = answered("cases", false, Duration::from_secs(60));
    assert!(wrong.is_empty(), "{} scripts are answered otherwise than by bash:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn the_list_of_differences_is_true() {
    let right = answered("differing", true, Duration::from_secs(5));
    assert!(
        right.is_empty(),
        "{} scripts are answered as by bash: move them from `differing` to `cases`:\n{}",
        right.len(),
        right.join("\n")
    );
}
