//! End-to-end checks of the `lajush` binary's command line.

use std::process::Command;

fn lajush() -> Command {
    Command::new(env!("CARGO_BIN_EXE_lajush"))
}

/// A build the release workflow did not stamp (this one) is a `dev` build.
#[test]
fn version_flag_prints_package_version_and_lane_and_succeeds() {
    let out = lajush().arg("--version").output().expect("run lajush");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), format!("lajush {} (dev)", env!("CARGO_PKG_VERSION")));
}

/// Only builds of a release lane update themselves.
#[test]
fn a_dev_build_does_not_update_itself() {
    let out = lajush().arg("update").output().expect("run lajush");
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("dev build"), "{err}");
}

#[test]
fn unknown_arguments_print_usage_and_exit_2() {
    let out = lajush().arg("--no-such-flag").output().expect("run lajush");
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("usage: lajush --version"));
    assert!(err.contains("lajush run [option]... <command>"), "{err}");
}

#[test]
fn non_utf8_command_is_a_usage_error_not_an_empty_command() {
    // A lone UTF-16 surrogate (Windows) or a stray byte (Unix) cannot be
    // converted to UTF-8.
    #[cfg(windows)]
    let bad = <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[0xD800]);
    #[cfg(unix)]
    let bad = <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(vec![0xff]);
    let out = lajush().arg("run").arg(bad).output().expect("run lajush");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage: lajush"));
}

/// `timeout` ends everything its command started, not just the command: the
/// inner `timeout`'s own lajush and its `sleep` hold the output pipe, so it
/// closes early only if they end with the outer deadline.
#[test]
fn timeout_ends_the_whole_process_tree() {
    let start = std::time::Instant::now();
    let out = lajush().args(["run", "timeout 0.5 timeout 60 sleep 60; echo $?"]).output().expect("run lajush");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "124\n");
    assert_eq!(out.status.code(), Some(0));
    assert!(start.elapsed() < std::time::Duration::from_secs(30), "took {:?}", start.elapsed());
}

/// A job that waits in `sleep` when its shell ends must not take that for the
/// end of its `sleep` and run its next command.
#[test]
fn a_job_left_behind_does_not_run_its_next_command_early() {
    let dir = std::env::temp_dir().join(format!("lajush_cli_left_behind_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let start = std::time::Instant::now();
    std::thread::scope(|scope| {
        for i in 0..32 {
            let dir = &dir;
            scope.spawn(move || {
                let command = format!("sh -c '(sleep 600; echo early > sh{i}) >/dev/null 2>&1 & echo started'");
                let out = lajush().args(["run", &command]).current_dir(dir).output().expect("run lajush");
                assert_eq!(String::from_utf8_lossy(&out.stdout), "started\n");
            });
        }
    });
    let early: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(early.is_empty() || start.elapsed().as_secs() >= 600, "{early:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What `system` leaves in the background goes on while awk does, as under
/// awk's own `/bin/sh`.
#[test]
fn a_job_left_by_awks_system_runs_to_its_end() {
    let command = r#"d=$(mktemp -d) && cd "$d" && awk 'BEGIN { system("(sleep 1; echo late > f) &"); system("cat f 2>/dev/null; echo now; sleep 4; cat f") }'; cd / && rm -r "$d""#;
    let out = lajush().args(["run", command]).output().expect("run lajush");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "now\nlate\n", "{}", String::from_utf8_lossy(&out.stderr));
}

/// @param args: what lajush is given; @param stdin: its standard input, if any.
fn run_with(args: &[&str], stdin: Option<&[u8]>) -> std::process::Output {
    run_command(lajush().args(args), stdin)
}

/// @param command: the program and its arguments. @param stdin: its standard input, if any.
fn run_command(command: &mut std::process::Command, stdin: Option<&[u8]>) -> std::process::Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = command
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run lajush");
    if let Some(bytes) = stdin {
        child.stdin.take().unwrap().write_all(bytes).unwrap();
    }
    child.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Long output keeps its first and last lines and names the file holding
/// all of it, as the MCP tool's does.
#[test]
fn run_caps_long_output_and_names_the_file_with_all_of_it() {
    let out = run_with(&["run", "seq 1 200000"], None);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.starts_with("1\n2\n") && stdout.ends_with("200000\n"), "{stdout}");
    assert!(stdout.len() < 16 * 1024, "{} bytes", stdout.len());
    let cut = stdout.lines().find(|l| l.contains("cut")).unwrap_or_else(|| panic!("no cut line: {stdout}"));
    let file = cut.split('"').nth(1).unwrap_or_else(|| panic!("no file named: {cut}"));
    let kept = std::fs::read_to_string(file).unwrap();
    assert_eq!(kept.lines().count(), 200_000);
    let whole = run_with(&["run", "--cap", "0", "seq 1 200000 | wc -l"], None);
    assert_eq!(text(&whole.stdout).trim(), "200000");
}

#[test]
fn run_has_options_and_help() {
    let help = run_with(&["run", "--help"], None);
    assert_eq!(help.status.code(), Some(0));
    let said = text(&help.stdout);
    for option in ["--cwd", "--cap", "--timeout-ms", "--file"] {
        assert!(said.contains(option), "{said}");
    }
    let dir = std::env::temp_dir().join(format!("lajush_cli_cwd_{}", std::process::id()));
    std::fs::create_dir_all(dir.join("inner")).unwrap();
    std::fs::write(dir.join("inner").join("marker.txt"), "x").unwrap();
    let out = run_with(&["run", "--cwd", dir.to_str().unwrap(), "ls inner"], None);
    assert_eq!((out.status.code(), text(&out.stdout)), (Some(0), "marker.txt\n".to_owned()), "{}", text(&out.stderr));
    let slow = run_with(&["run", "--timeout-ms", "300", "sleep 30"], None);
    assert_eq!(slow.status.code(), Some(124));
    let bad = run_with(&["run", "--nope", "true"], None);
    assert_eq!(bad.status.code(), Some(2));
    let batch_only = run_with(&["run", "--fail-fast", "true"], None);
    assert_eq!(batch_only.status.code(), Some(2));
    let usage = run_with(&["--help"], None);
    assert_eq!(usage.status.code(), Some(0));
    assert!(text(&usage.stdout).contains("run_batch"));
    let _ = std::fs::remove_dir_all(dir);
}

/// The exit status, separate streams and standard input are as before.
#[test]
fn run_keeps_status_streams_and_stdin() {
    let out = run_with(&["run", "echo out-ok; echo 'error: something failed' >&2; exit 3"], None);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(text(&out.stdout), "out-ok\n");
    assert_eq!(text(&out.stderr), "error: something failed\n");
    let out = run_with(&["run", "cat; printf 'a\\nb\\n' | wc -l"], Some(b"hello\n"));
    assert_eq!((out.status.code(), text(&out.stdout)), (Some(0), "hello\n2\n".to_owned()), "{}", text(&out.stderr));
}

/// A command that ends the process its shell runs in, from outside the shell.
const END_SHELL: &str = if cfg!(windows) { "taskkill /F /PID $$ >/dev/null" } else { "/bin/sh -c 'kill -9 $PPID'" };

/// A shell that ends itself gives status 137, one whose process is ended is reported, and nothing a command started outlives lajush.
#[test]
fn run_survives_its_shell_and_leaves_nothing_running() {
    let out = run_with(&["run", "kill -9 $$; echo after"], None);
    assert_eq!((out.status.code(), text(&out.stdout), text(&out.stderr)), (Some(137), String::new(), String::new()));
    let out = run_command(lajush().args(["run", END_SHELL]).env("LAJUSH_FORCE_WORKER", "1"), None);
    assert_eq!(out.status.code(), Some(137), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("died"), "{}", text(&out.stderr));
    let dir = std::env::temp_dir().join(format!("lajush_cli_orphan_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let late = dir.join("late.txt");
    let command = format!("(sleep 2; echo late > '{}') >/dev/null 2>&1 & echo started", late.display().to_string().replace('\\', "/"));
    let out = run_with(&["run", &command], None);
    assert_eq!(text(&out.stdout), "started\n", "{}", text(&out.stderr));
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert!(!late.exists(), "work left running outlived lajush");
    let _ = std::fs::remove_dir_all(dir);
}

/// The ids of processes running this program as `lajush sleep 61`: the
/// bundled `sleep`'s own process, not the `lajush run` that started it
/// (whose command is one argument, `sleep 61`).
#[cfg(unix)]
fn sleep_grandchildren() -> Vec<u32> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else { return found };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_str().unwrap_or("").parse::<u32>() else { continue };
        if pid == std::process::id() {
            continue;
        }
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else { continue };
        let args: Vec<&[u8]> = cmdline.split(|&b| b == 0).filter(|a| !a.is_empty()).collect();
        let is_sleep = args.len() == 3 && args[0].ends_with(b"lajush") && args[1] == b"sleep" && args[2] == b"61";
        if is_sleep {
            found.push(pid);
        }
    }
    found
}

/// `--cap 0` is contained too: a command that ends its shell gets 137,
/// and killing lajush leaves nothing running.
#[test]
fn run_cap_zero_survives_its_shell_and_leaves_nothing_running() {
    let out = run_command(lajush().args(["run", "--cap", "0", END_SHELL]).env("LAJUSH_FORCE_WORKER", "1"), None);
    assert_eq!(out.status.code(), Some(137), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("died"), "{}", text(&out.stderr));
    #[cfg(unix)]
    {
        let mut top = lajush()
            .args(["run", "--cap", "0", "sleep 61"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("run lajush");
        let start = std::time::Instant::now();
        let mut grandchild = Vec::new();
        while start.elapsed() < std::time::Duration::from_secs(10) {
            grandchild = sleep_grandchildren();
            if !grandchild.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!grandchild.is_empty(), "the sleep grandchild never started");
        top.kill().expect("kill lajush");
        let _ = top.wait();
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(10) && !sleep_grandchildren().is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(sleep_grandchildren().is_empty(), "the sleep grandchild outlived lajush: {:?}", grandchild);
    }
}

#[test]
fn run_reads_a_long_command_from_a_file() {
    let dir = std::env::temp_dir().join(format!("lajush_cli_file_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("command.sh");
    std::fs::write(&file, format!("x={}; echo ${{#x}}", "a".repeat(1_000_000))).unwrap();
    let out = run_with(&["run", "--file", file.to_str().unwrap()], None);
    assert_eq!((out.status.code(), text(&out.stdout)), (Some(0), "1000000\n".to_owned()), "{}", text(&out.stderr));
    let piped = run_with(&["run", "--file", "-"], Some(b"echo from-stdin"));
    assert_eq!(text(&piped.stdout), "from-stdin\n");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn run_batch_runs_its_commands_and_reports_each() {
    let out = run_with(&["run_batch", "echo a", "echo b; exit 4"], None);
    assert_eq!(out.status.code(), Some(1), "one command did not exit 0");
    let said = text(&out.stdout);
    assert!(said.contains("[1] echo a\na\n[exit 0"), "{said}");
    assert!(said.contains("[2] echo b; exit 4\nb\n[exit 4"), "{said}");
    assert!(said.contains("[batch: 2 commands, 1 exited 0"), "{said}");
    let ok = run_with(&["run_batch", "true", "true"], None);
    assert_eq!(ok.status.code(), Some(0));
    let help = run_with(&["run_batch", "--help"], None);
    assert_eq!(help.status.code(), Some(0));
    assert!(text(&help.stdout).contains("run_batch"));
}

#[test]
fn run_batch_reuses_a_worker_but_not_its_shell() {
    let out = lajush()
        .env("LAJUSH_MAX_CALLS", "1")
        .args(["run_batch", "export LAJUSH_POOL_MARK=seen; echo first", "echo ${LAJUSH_POOL_MARK:-unset}"])
        .output()
        .expect("run lajush");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains("first\n[exit 0]\n[2]"), "{said}");
    assert!(said.contains("unset\n[exit 0]\n[batch: 2 commands, 2 exited 0"), "{said}");
}

#[test]
fn run_batch_recovers_in_one_place_after_death_and_timeout() {
    let out = lajush()
        .env("LAJUSH_MAX_CALLS", "1")
        .args(["run_batch", "--timeout-ms", "2000", END_SHELL, "sleep 30", "echo after"])
        .output()
        .expect("run lajush");
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains("[the shell process died after"), "{said}");
    assert!(said.contains("[timed out after"), "{said}");
    assert!(said.contains("[3] echo after\nafter\n[exit 0]"), "{said}");
    assert!(said.contains("[batch: 3 commands, 1 exited 0"), "{said}");
}

#[test]
fn run_batch_background_work_ends_with_the_batch() {
    let dir = std::env::temp_dir().join(format!("lajush_cli_batch_bg_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = lajush()
        .env("LAJUSH_MAX_CALLS", "1")
        .env("LAJUSH_DRAIN_MS", "50")
        .args(["run_batch", "--cwd", dir.to_str().unwrap(), "(sleep 0.5; echo late > late.txt) & echo started", "sleep 1.2; cat late.txt"])
        .output()
        .expect("run lajush");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains("started\n[exit 0 · background work still running]"), "{said}");
    assert!(said.contains("\nlate\n[exit 0]"), "{said}");
    assert!(said.contains("[batch: 2 commands, 2 exited 0"), "{said}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `run_batch` summarises a cut output that names a single file, on
/// either stream, as `run` and the MCP tools do (F22b): the file line
/// used to need two files before it appeared at all. A plain cut with
/// nothing to summarise stays bare, and a skipped command still says so.
#[test]
fn run_batch_cut_output_naming_one_file_gets_a_summary() {
    let one_file = "for i in $(seq 1 10000); do echo \"src/a.rs:$i: foo\"; done";
    let out = run_with(&["run_batch", one_file], None);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains("[summary: 10000 lines name 1 file: src/a.rs (10000)]"), "{said}");
    assert!(said.contains("[batch: 1 commands, 1 exited 0"), "{said}");
    // The same cut on stderr.
    let err = run_with(&["run_batch", "for i in $(seq 1 10000); do echo \"src/a.rs:$i: foo\" >&2; done"], None);
    assert!(text(&err.stdout).contains("[summary: 10000 lines name 1 file: src/a.rs (10000)]"), "{}", text(&err.stdout));
    // An error line deep in the cut region is counted and quoted.
    let boom = run_with(&["run_batch", "seq 1 50000; echo 'error: boom'; seq 50002 100000"], None);
    let boomed = text(&boom.stdout);
    assert!(boomed.contains("[summary: 1 error line]"), "{boomed}");
    assert!(boomed.contains("[line 50001: error: boom]"), "{boomed}");
    // A plain cut with nothing to summarise stays bare (no false positive).
    let plain = run_with(&["run_batch", "seq 1 200000"], None);
    assert!(!text(&plain.stdout).contains("[summary:"), "{}", text(&plain.stdout));
    // A skipped command still says it was not run.
    let skip = run_with(&["run_batch", "--after", "", "--after", "1", "false", "echo never"], None);
    assert_eq!(skip.status.code(), Some(1), "{}", text(&skip.stderr));
    let skipped = text(&skip.stdout);
    assert!(skipped.contains("[not run: command 1 did not exit 0]"), "{skipped}");
}

/// `--fail-fast` stops starting commands still waiting after one fails:
/// with two places, the failing command and one sleeper run, the other
/// eight never start.
#[test]
fn run_batch_fail_fast_skips_waiting_commands() {
    use std::process::Stdio;
    let mut args = vec!["run_batch", "--fail-fast", "false"];
    args.extend(vec!["sleep 0.2"; 9]);
    let out = lajush()
        .args(&args)
        .env("LAJUSH_MAX_CALLS", "2")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run lajush");
    assert_eq!(out.status.code(), Some(1));
    let said = text(&out.stdout);
    assert!(said.contains("[1] false\n[exit 1"), "{said}");
    assert!(said.contains("[2] sleep 0.2\n[exit 0"), "{said}");
    for n in 3..=10 {
        assert!(said.contains(&format!("[{n}] sleep 0.2\n[not run: an earlier command failed]")), "{said}");
    }
    assert!(said.contains("[batch: 10 commands, 1 exited 0"), "{said}");
}

/// `--after` orders commands and skips ones waiting on a failure, as the
/// MCP batch does.
#[test]
fn run_batch_after_orders_commands_and_skips_those_waiting_on_a_failure() {
    let dir = std::env::temp_dir().join(format!("lajush_cli_after_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = run_with(
        &[
            "run_batch",
            "--cwd",
            dir.to_str().unwrap(),
            "--after",
            "",
            "--after",
            "1",
            "--after",
            "",
            "--after",
            "3",
            "--after",
            "",
            "--after",
            "4",
            "sleep 0.3; echo a > f.txt",
            "cat f.txt",
            "exit 2",
            "echo > never",
            "echo free",
            "echo > nor",
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains("[1] sleep 0.3; echo a > f.txt\n[exit 0"), "{said}");
    assert!(said.contains("[2] cat f.txt\na\n[exit 0"), "{said}");
    assert!(said.contains("[3] exit 2\n[exit 2"), "{said}");
    assert!(said.contains("[4] echo > never\n[not run: command 3 did not exit 0]"), "{said}");
    assert!(said.contains("[5] echo free\nfree\n[exit 0"), "{said}");
    assert!(said.contains("[6] echo > nor\n[not run: command 4 did not exit 0]"), "{said}");
    assert!(said.contains("[batch: 6 commands, 3 exited 0"), "{said}");
    assert!(!dir.join("never").exists() && !dir.join("nor").exists());
    assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "a\n");
    let _ = std::fs::remove_dir_all(dir);
}

/// `--after` takes only earlier command numbers, and `--help` names the
/// new options.
#[test]
fn run_batch_after_rejects_bad_dependencies_and_help_names_the_new_options() {
    let help = run_with(&["run_batch", "--help"], None);
    assert_eq!(help.status.code(), Some(0));
    let said = text(&help.stdout);
    assert!(said.contains("--fail-fast") && said.contains("--after"), "{said}");
    // More --after entries than commands.
    let out = run_with(&["run_batch", "--after", "", "--after", "", "--after", "", "true", "true"], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("`after` has 3 entries for 2 commands"), "{}", text(&out.stderr));
    // A command may only wait for earlier ones, never itself or a later one.
    let out = run_with(&["run_batch", "--after", "1", "true", "true"], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("`after` entry 1 may name only earlier commands (1 to 0), not 1"), "{}", text(&out.stderr));
    let out = run_with(&["run_batch", "--after", "", "--after", "2", "true", "true"], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("`after` entry 2 may name only earlier commands (1 to 1), not 2"), "{}", text(&out.stderr));
    // Not a command number at all.
    let out = run_with(&["run_batch", "--after", "x", "true"], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("--after"), "{}", text(&out.stderr));
    // --fail-fast takes no value.
    let out = run_with(&["run_batch", "--fail-fast=true", "true"], None);
    assert_eq!(out.status.code(), Some(2));
}

/// `run_batch` keeps the standard handles private like `run` does, so a
/// batch child cannot inherit them (F27). The effect is Windows-only: on
/// Unix the call is a no-op, so there is no observable Linux behavior to
/// assert — this guards the dispatch in source instead, and CI's Windows
/// leg is the verification path for the behavior itself.
#[test]
fn run_batch_arm_keeps_std_handles_private_like_run() {
    let main = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs")).expect("read src/main.rs");
    for arm in ["[\"run\", rest @ ..]", "[\"run_batch\", rest @ ..]"] {
        let start = main.find(arm).unwrap_or_else(|| panic!("{arm} arm missing from src/main.rs"));
        let dispatch = start + main[start..].find("ExitCode::from(lajush::cli::").expect("dispatch after the arm");
        let body = &main[start..dispatch];
        assert!(body.contains("keep_std_handles_private"), "{arm} arm must call keep_std_handles_private before dispatching");
    }
}

/// `mcp --help` prints dedicated help — the --http form, the token, the
/// loopback and Origin rules — and exits 0, as `run --help` does.
#[test]
fn mcp_help_names_the_http_form_the_token_and_the_loopback_rules() {
    let help = run_with(&["mcp", "--help"], None);
    assert_eq!(help.status.code(), Some(0), "{}", text(&help.stderr));
    let said = text(&help.stdout);
    for needle in ["--http", "127.0.0.1", "LAJUSH_HTTP_TOKEN", "Bearer", "loopback", "Origin", "run_batch", "Mcp-Session-Id"] {
        assert!(said.contains(needle), "{said}");
    }
    // Not the general usage: it names the tools, not every subcommand.
    assert!(!said.contains("lajush uninstall"), "{said}");
}

/// `find` and `timeout` are lajush's own on every system.
#[test]
fn find_and_timeout_work() {
    let out = run_with(&["run", "timeout 1 sleep 0; echo rc=$?; find . -maxdepth 0 -type d"], None);
    assert_eq!((out.status.code(), text(&out.stdout)), (Some(0), "rc=0\n.\n".to_owned()), "{}", text(&out.stderr));
    let out = run_with(&["run", "awk --version | head -1"], None);
    assert!(text(&out.stdout).starts_with("awk (lajush)"), "{}", text(&out.stdout));
}

/// A running lajush's file can be moved aside (as when it is replaced in
/// place); the commands it starts itself for still run.
#[test]
fn bundled_commands_run_after_the_running_file_is_moved() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("moved-exe");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join(format!("la{}", std::env::consts::EXE_SUFFIX));
    // A link, not a copy: a copy is open for writing while it is made, and a
    // test forking meanwhile keeps it open, so running it fails on Linux
    // with "Text file busy".
    std::fs::hard_link(env!("CARGO_BIN_EXE_lajush"), &exe).unwrap();
    let script = format!("mv la{0} aside{0} && echo x > a && cp a b && cat b", std::env::consts::EXE_SUFFIX);
    // On Windows the `mv` can fail with os error 32
    // (ERROR_SHARING_VIOLATION) while the just-created, just-executed file
    // is still held open by a real-time scan (Windows Defender on the CI
    // runner): the running image itself is opened with read and delete
    // sharing, so renaming a running program is allowed — a loaded image's
    // file object has SharedRead and SharedDelete set, and only deletion is
    // refused, with access denied rather than a sharing violation (CPython
    // tracker msg260355, verified in a kernel debugging session) — so a
    // sharing violation here means another holder, not the running program,
    // and that holder goes away within moments. The run is therefore
    // retried a bounded number of times, only on that error, as the probe
    // spawn is retried on "Text file busy" (42584fe): a file that stays
    // locked still fails, after a bounded wait, and the failure says how
    // many attempts ran. Any other failure fails at once.
    const ATTEMPTS: u32 = 20;
    let mut last: Option<(u32, Option<i32>, String, String)> = None;
    for attempt in 1..=ATTEMPTS {
        let out = Command::new(&exe).args(["run", "--cwd", dir.to_str().unwrap(), &script]).output().expect("run lajush");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if stderr.is_empty() && stdout == "x\n" && out.status.code() == Some(0) {
            return;
        }
        let transient = stderr.contains("os error 32");
        last = Some((attempt, out.status.code(), stdout, stderr));
        if !transient || attempt == ATTEMPTS {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let (attempt, code, stdout, stderr) = last.expect("at least one attempt ran");
    assert_eq!(stderr, "", "after {attempt} attempts");
    assert_eq!(stdout, "x\n");
    assert_eq!(code, Some(0));
}

/// A bundled command whose reader goes away ends with status 141, no message.
#[test]
fn a_bundled_command_with_no_reader_ends_quietly_with_141() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("broken-pipe");
    std::fs::create_dir_all(&dir).unwrap();
    let out = lajush()
        .args([
            "run",
            "--cwd",
            dir.to_str().unwrap(),
            "seq 200000 > f; od f | head -1 >/dev/null; echo ${PIPESTATUS[0]}; base64 f | head -1 >/dev/null; echo ${PIPESTATUS[0]}",
        ])
        .output()
        .expect("run lajush");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "141\n141\n");
}

/// The Linux cold run forks its worker and releases it by the bounded proof.
#[test]
#[cfg(target_os = "linux")]
fn run_starts_its_worker_by_forking() {
    let out = lajush().env("LAJUSH_STARTUP_TRACE", "1").args(["run", "true"]).output().expect("run lajush");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains("session-forked"), "no fork mark in trace: {err}");
    assert!(err.contains("worker-ready"), "no worker-ready mark in trace: {err}");
    assert!(err.contains("session-release-bounded"), "clean release did not use the bounded proof: {err}");
}

/// Orphaned and daemonized work left by a clean call ends with the run.
#[test]
#[cfg(target_os = "linux")]
fn run_ends_orphaned_and_daemonized_work_left_by_a_clean_call() {
    let dir = std::env::temp_dir().join(format!("lajush_cli_daemon_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, command) in [
        ("orphan", format!("sh -c '(sleep 2; echo late > \"{}/orphan.txt\") >/dev/null 2>&1 & echo started'", dir.display())),
        (
            "daemon",
            format!(
                "sh -c 'setsid sh -c \"(sleep 2; echo late > \\\"{}/daemon.txt\\\") >/dev/null 2>&1 &\" >/dev/null 2>&1; echo started'",
                dir.display()
            ),
        ),
    ] {
        let out = run_with(&["run", &command], None);
        assert_eq!((out.status.code(), text(&out.stdout)), (Some(0), "started\n".to_owned()), "{name}: {}", text(&out.stderr));
    }
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert!(!dir.join("orphan.txt").exists(), "orphaned work outlived lajush");
    assert!(!dir.join("daemon.txt").exists(), "daemonized work outlived lajush");
    let _ = std::fs::remove_dir_all(dir);
}

/// A daemonized spawner churning short-lived children is not alone and ends with the run, late file and all.
#[test]
#[cfg(target_os = "linux")]
fn run_ends_a_daemonized_spawner_churning_children() {
    let dir = std::env::temp_dir().join(format!("lajush_cli_churn_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let command = format!(
        "sh -c 'setsid sh -c \"echo \\$\\$ > \\\"{}/spawner.pid\\\"; i=0; while [ \\$i -lt 60 ]; do sleep 0.05 & i=\\$((i+1)); done; sleep 2; echo late > \\\"{}/churn.txt\\\"\" >/dev/null 2>&1 & n=0; while [ ! -f {}/spawner.pid ] && [ $n -lt 500 ]; do sleep 0.01; n=$((n+1)); done; echo started'",
        dir.display(),
        dir.display(),
        dir.display()
    );
    let out = lajush().env("LAJUSH_STARTUP_TRACE", "1").args(["run", &command]).output().expect("run lajush");
    assert_eq!((out.status.code(), text(&out.stdout)), (Some(0), "started\n".to_owned()), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains("session-release-bounded"), "release did not use the bounded proof: {err}");
    assert!(err.contains("session-release-not-alone"), "churning spawner was called alone: {err}");
    let spawner: u32 = std::fs::read_to_string(dir.join("spawner.pid")).expect("spawner pid file").trim().parse().expect("spawner pid");
    assert!(!std::path::Path::new(&format!("/proc/{spawner}")).exists(), "spawner {spawner} not confirmed gone");
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert!(!dir.join("churn.txt").exists(), "churning daemonized work outlived lajush");
    let _ = std::fs::remove_dir_all(dir);
}

/// Startup trace v2 (#26 P0): every line carries pid and epoch_ms with
/// the stage last, and the parent and worker marks share one epoch
/// timeline, so a Windows trace (executed worker, own monotonic zero)
/// can be merged. The stage boundaries P0 measures must all be present
/// for the backend that ran.
#[test]
fn startup_trace_lines_carry_pid_epoch_and_stage_last() {
    let out = lajush().env("LAJUSH_STARTUP_TRACE", "1").args(["run", "true"]).output().expect("run lajush");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    let mut stages: Vec<&str> = Vec::new();
    let mut pids: Vec<&str> = Vec::new();
    for line in err.lines().filter(|l| l.starts_with("lajush-trace ")) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(fields.len(), 5, "trace line is not v2: {line}");
        assert!(fields[1].parse::<f64>().is_ok(), "monotonic ms: {line}");
        assert!(fields[2].starts_with("pid="), "pid field: {line}");
        let epoch: f64 = fields[3].strip_prefix("epoch_ms=").and_then(|v| v.parse().ok()).unwrap_or_else(|| panic!("epoch field: {line}"));
        assert!(epoch > 1_700_000_000_000.0, "epoch is a wall clock: {line}");
        pids.push(fields[2]);
        stages.push(fields[4]);
    }
    // The stages of the backend that ran: single-process on Windows
    // (#26 C2), the worker elsewhere. This also proves the dispatch:
    // a silent fallback would show the other backend's stages.
    #[cfg(windows)]
    let expected = &[
        "main",
        "cli-command-settled",
        "cli-program-loaded",
        "c2-job-assigned",
        "c2-exec-started",
        "c2-readers-ready",
        "c2-ready",
        "c2-done-sent",
        "c2-done-received",
        "cli-dropped",
    ][..];
    #[cfg(not(windows))]
    let expected = &[
        "main",
        "cli-command-settled",
        "cli-program-loaded",
        "session-spawn-begin",
        "session-job-assigned",
        "session-ready",
        "session-request-sent",
        "session-done-received",
        "worker-main",
        "worker-ready",
        "worker-request-received",
        "worker-readers-ready",
        "worker-done-sent",
        "cli-dropped",
    ][..];
    for stage in expected {
        assert!(stages.contains(stage), "missing {stage} in trace: {err}");
    }
    pids.sort_unstable();
    pids.dedup();
    #[cfg(windows)]
    assert_eq!(pids.len(), 1, "single-process trace shows more than one process: {err}");
    #[cfg(not(windows))]
    assert!(pids.len() >= 2, "trace shows one process only: {err}");
}

/// `lajush run` twenty times in a row: every run succeeds. Before the
/// sync pipe, the assignment read this process's session before the
/// forked child had started one of its own, and the run failed with exit
/// 125 whenever the parent won that race — nearly always on a loaded
/// machine. With tracing on, every run must also name the fork: a run
/// that fell back to executing the worker would still exit 0 here while
/// losing the startup saving, so success alone does not prove the backend.
#[test]
#[cfg(target_os = "linux")]
fn run_true_twenty_times_all_succeed() {
    for i in 0..20 {
        let out = lajush().env("LAJUSH_STARTUP_TRACE", "1").args(["run", "true"]).output().expect("run lajush");
        assert_eq!(out.status.code(), Some(0), "run {i}: {}", text(&out.stderr));
        assert!(text(&out.stderr).contains("session-forked"), "run {i} did not fork its worker: {}", text(&out.stderr));
    }
}

#[test]
fn run_uses_the_config_loaded_after_the_fork() {
    let out = lajush().env("LAJUSH_OUTPUT_CAP", "10").args(["run", "seq 1 20"]).output().expect("run lajush");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.contains("bytes cut"), "output was not capped: {stdout}");
}

#[test]
fn run_redacts_secret_shaped_output_by_default_and_not_when_turned_off() {
    let github = format!("ghp_{}", "A1".repeat(18));
    let command = format!("echo {github}");
    let out = lajush().args(["run", &command]).output().expect("run lajush");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "[redacted]\n");
    let out = lajush().env("LAJUSH_REDACT_SECRETS", "off").args(["run", &command]).output().expect("run lajush");
    assert_eq!(text(&out.stdout), format!("{github}\n"));
    let out = lajush().args(["run", "--cap", "0", &command]).output().expect("run lajush");
    assert_eq!(text(&out.stdout), format!("{github}\n"));
    let bad = lajush().env("LAJUSH_REDACT_SECRETS", "maybe").args(["run", "echo should-not-print"]).output().expect("run lajush");
    assert_eq!(bad.status.code(), Some(2), "{}", text(&bad.stderr));
    assert!(text(&bad.stderr).contains("LAJUSH_REDACT_SECRETS"), "{}", text(&bad.stderr));
}

/// The eager fork's failure path: a broken config is only read after the
/// worker has forked, so the run must still fail with the old status
/// (2), print none of the command's output, and not hang on the worker
/// it started — dropping the session ends that worker.
#[test]
fn run_with_a_broken_config_exits_2_without_running_the_command() {
    let start = std::time::Instant::now();
    let out = lajush().env("LAJUSH_OUTPUT_CAP", "lots").args(["run", "echo should-not-print"]).output().expect("run lajush");
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "", "the command must not run: {}", text(&out.stdout));
    assert!(start.elapsed() < std::time::Duration::from_secs(10), "the failed run hung: {:?}", start.elapsed());
}

/// `--file` is read before the worker forks and before the config is
/// checked, so an unreadable file keeps its old status (125) even when
/// the config is broken too.
#[test]
fn run_with_an_unreadable_file_exits_125_even_with_a_broken_config() {
    let dir = std::env::temp_dir().join(format!("lajush_cli_missing_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let missing = dir.join("command.sh");
    let start = std::time::Instant::now();
    let out = lajush().env("LAJUSH_OUTPUT_CAP", "lots").args(["run", "--file", missing.to_str().unwrap()]).output().expect("run lajush");
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "");
    assert!(start.elapsed() < std::time::Duration::from_secs(10), "the failed run hung: {:?}", start.elapsed());
}

/// A busy loop still times out on time through the forked worker: the
/// worker's runtime has two threads now (audit D-2), and a command that
/// never ends must not stall the timeout. (The session-level guard is
/// `a_single_forked_session_times_out_a_busy_loop`; this one runs the
/// real single-threaded binary, so the fork backend is exercised too.)
#[test]
#[cfg(target_os = "linux")]
fn run_times_out_a_busy_loop_through_the_forked_worker() {
    let start = std::time::Instant::now();
    let out = run_with(&["run", "--timeout-ms", "1000", "echo before; while :; do :; done"], None);
    assert_eq!(out.status.code(), Some(124), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "before\n");
    assert!(start.elapsed() < std::time::Duration::from_secs(3), "{:?}", start.elapsed());
}

/// A descendant that starts a session of its own must not survive the
/// run. The descendant is a direct child of the worker (it calls setsid
/// itself, then execs `sleep`), so the teardown scan must run while the
/// worker is still there to find it through its parent — ending the
/// worker first would reparent it to init, out of reach. The run is
/// ended by a timeout (the sleep would run 30 s); the descendant's pid
/// is recorded before teardown, and it must be gone afterwards.
#[test]
#[cfg(target_os = "linux")]
fn run_kills_a_nested_session_descendant() {
    let dir = std::env::temp_dir().join(format!("lajush_cli_nested_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("desc.pid");
    let command = format!(
        "python3 -c 'import os; open(\"{}\", \"w\").write(str(os.getpid())); os.setsid(); os.execvp(\"sleep\", [\"sleep\", \"30\"])'",
        pid_file.display()
    );
    let out = run_with(&["run", "--timeout-ms", "500", &command], None);
    assert_eq!(out.status.code(), Some(124), "{}", text(&out.stderr));
    let pid: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().expect("descendant pid recorded");
    // The descendant must be gone: poll briefly for init to reap it.
    let gone = (0..30).any(|_| {
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        false
    });
    assert!(gone, "nested-session descendant {pid} survived the run");
    let _ = std::fs::remove_dir_all(dir);
}

/// #21: the outer host must not silently drop a failed write to its own
/// stdout/stderr. `/dev/full` fails every write with ENOSPC: `run` (both
/// cap paths, and past the cap), `run_batch` and the help/version texts
/// exit 2 with a message on stderr, as the 0.0.8 baseline did.
#[cfg(unix)]
#[test]
fn host_write_failures_to_dev_full_are_reported_with_status_2() {
    fn stdout_full(args: &[&str]) -> std::process::Output {
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        lajush()
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(full))
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("run lajush")
    }
    for args in [
        &["run", "seq 1 100000"][..],
        &["run", "--cap", "0", "seq 1 100000"][..],
        &["run", "echo hi"][..],
        &["run_batch", "echo hi"][..],
        &["--version"][..],
        &["--help"][..],
        &["run", "--help"][..],
        &["run_batch", "--help"][..],
        &["mcp", "--help"][..],
    ] {
        let out = stdout_full(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", text(&out.stderr));
        let err = text(&out.stderr);
        assert!(err.contains("error writing standard output"), "{args:?}: {err}");
        assert!(err.contains("No space left on device"), "{args:?}: {err}");
    }
    // stderr alone failing: status 2, stdout still delivered.
    for args in [&["run", "echo out; echo err >&2"][..], &["run", "--cap", "0", "echo out; echo err >&2"][..]] {
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        let out = lajush()
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::from(full))
            .output()
            .expect("run lajush");
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(text(&out.stdout), "out\n", "{args:?}");
    }
    // Both streams failing: still 2, no panic, no hang.
    let full_out = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
    let full_err = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
    let out = lajush()
        .args(["run", "echo out; echo err >&2"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(full_out))
        .stderr(std::process::Stdio::from(full_err))
        .output()
        .expect("run lajush");
    assert_eq!(out.status.code(), Some(2));
}

/// #21: a closed stdout pipe ends `run`/`run_batch`/help with 141
/// (128+SIGPIPE), quietly, and stops the worker early instead of letting
/// a huge producer run to completion behind a reader that is gone.
#[test]
fn host_broken_pipe_ends_with_141_and_stops_the_worker_early() {
    fn closed_stdout(args: &[&str]) -> (Option<i32>, String, std::time::Duration) {
        let start = std::time::Instant::now();
        let mut child = lajush()
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run lajush");
        drop(child.stdout.take());
        let out = child.wait_with_output().expect("wait lajush");
        (out.status.code(), text(&out.stderr), start.elapsed())
    }
    // Output far past any pipe buffer, so the write meets the closed pipe
    // however the startup races the drop.
    let (code, err, _) = closed_stdout(&["run", "--cap", "0", "seq 1 100000"]);
    assert_eq!((code, err.as_str()), (Some(141), ""));
    let (code, err, _) = closed_stdout(&["run", "--cap", "200000", "seq 1 100000"]);
    assert_eq!((code, err.as_str()), (Some(141), ""));
    // Small outputs race the drop: the child may write into the
    // pipe buffer and exit 0 before the read end closes, or meet
    // the closed pipe and exit 141. Either is correct; anything
    // else is not. The large cases above pin 141 deterministically.
    let (code, _, _) = closed_stdout(&["run_batch", "echo hi"]);
    assert!(matches!(code, Some(0) | Some(141)), "run_batch: {code:?}");
    let (code, _, _) = closed_stdout(&["--version"]);
    assert!(matches!(code, Some(0) | Some(141)), "--version: {code:?}");
    // Early stop: 200M lines cannot finish in the bound if the worker is
    // left running behind the closed pipe, on either cap path.
    for args in [&["run", "--cap", "0", "seq 1 200000000"][..], &["run", "seq 1 200000000"][..]] {
        let (code, err, elapsed) = closed_stdout(args);
        assert_eq!(code, Some(141), "{args:?}: {err}");
        assert!(elapsed < std::time::Duration::from_secs(10), "{args:?} took {elapsed:?}: worker not stopped early");
    }
}

/// On Windows a child exit code over 255 is reported as itself, not
/// as 1: the launcher shim returns the versioned child's whole
/// status (#25).
#[test]
#[cfg(windows)]
fn a_windows_child_exit_over_255_is_reported_as_itself() {
    let dir = std::env::temp_dir().join(format!("lajush_exit300_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let bin = dir.join("bin");
    let root = dir.join("lib").join("lajush");
    let version = root.join("v0.0.9");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&version).unwrap();
    let launcher = bin.join("lajush.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_lajush"), &launcher).unwrap();
    // The versioned child is cmd.exe under the program's name, so its
    // exit code is the one the shim must hand back unchanged.
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let cmd = std::path::Path::new(&system_root).join("System32").join("cmd.exe");
    std::fs::copy(&cmd, version.join("lajush.exe")).unwrap();
    std::fs::write(root.join("current"), "v0.0.9").unwrap();
    for code in [256, 300] {
        let out = Command::new(&launcher).args(["/C", &format!("exit {code}")]).output().expect("run the launcher");
        assert_eq!(out.status.code(), Some(code), "child exit {code} is reported as itself");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
