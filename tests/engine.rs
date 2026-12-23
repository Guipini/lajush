//! End-to-end checks of the bash engine through `lajush run`.
//!
//! Every test runs the real binary with PATH limited to the Windows system
//! folders, the way an agent launches it: no Git Bash or other GNU tools can
//! stand in for a missing built-in. Each run has its own deadline, because
//! `lajush run` has no timeout of its own yet.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(30);

struct Out {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

#[cfg(windows)]
fn system_path() -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    format!(r"{root}\System32;{root}")
}

/// The system's own programs.
#[cfg(unix)]
fn system_path() -> String {
    "/usr/bin:/bin".into()
}

/// A program of the system's own that echoes its arguments, and the line end
/// it writes: `cmd /c echo` (CRLF) on Windows, `/bin/echo` elsewhere.
fn system_echo() -> (&'static str, &'static str) {
    if cfg!(windows) { ("cmd /c echo", "\r\n") } else { ("/bin/echo", "\n") }
}

/// A program on the system's PATH that lajush does not provide itself.
const SYSTEM_PROGRAM: &str = if cfg!(windows) { "cmd" } else { "getent" };

/// Runs the lajush binary with `args` in `dir`, killing it at the deadline.
fn lajush_in(dir: &Path, args: &[&str]) -> Out {
    lajush_env(dir, args, &[])
}

/// Like [`lajush_in`], with extra environment variables.
fn lajush_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Out {
    let raw = lajush_raw(dir, args, env, None);
    Out {
        code: raw.code,
        stdout: String::from_utf8_lossy(&raw.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&raw.stderr).into_owned(),
    }
}

/// Exit status and exact output bytes of one run.
struct RawOut {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs the lajush binary with `args` in `dir`, feeding `stdin` if given
/// (else the null device), killing it at the deadline.
fn lajush_raw(dir: &Path, args: &[&str], env: &[(&str, &str)], stdin: Option<&[u8]>) -> RawOut {
    let mut child = Command::new(env!("CARGO_BIN_EXE_lajush"))
        .args(args)
        .current_dir(dir)
        .envs(env.iter().copied())
        .env("PATH", system_path())
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn lajush");
    let feeder = stdin.map(|bytes| {
        let mut w = child.stdin.take().unwrap();
        let bytes = bytes.to_vec();
        std::thread::spawn(move || {
            let _ = w.write_all(&bytes);
        })
    });
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let to = std::thread::spawn(move || {
        let mut b = Vec::new();
        so.read_to_end(&mut b).ok();
        b
    });
    let te = std::thread::spawn(move || {
        let mut b = Vec::new();
        se.read_to_end(&mut b).ok();
        b
    });
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().expect("wait") {
            break st;
        }
        if start.elapsed() > DEADLINE {
            child.kill().ok();
            panic!("lajush {args:?} did not finish within {DEADLINE:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if let Some(f) = feeder {
        f.join().unwrap();
    }
    RawOut { code: status.code(), stdout: to.join().unwrap(), stderr: te.join().unwrap() }
}

/// A fresh temporary directory, removed when dropped.
struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fresh_dir(name: &str) -> TempDir {
    let d = std::env::temp_dir().join(format!("lajush_test_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    TempDir(d)
}

fn run(name: &str, cmd: &str) -> Out {
    lajush_in(&fresh_dir(name), &["run", cmd])
}

/// `C:\dir\f` as Git Bash writes it: `/c/dir/f`.
#[cfg(windows)]
fn msys(p: &Path) -> String {
    let s = p.to_str().unwrap().replace('\\', "/");
    let (drive, rest) = s.split_once(':').unwrap();
    format!("/{}{rest}", drive.to_ascii_lowercase())
}

/// A path written the MSYS way (`/c/dir`) names that drive, as in Git Bash, wherever the
/// shell itself uses a path: files read, globs (shown as written), `cd`, tests, programs.
#[cfg(windows)]
#[test]
fn msys_drive_paths_name_windows_drives() {
    let d = fresh_dir("msys");
    std::fs::write(d.join("a.txt"), "A\n").unwrap();
    std::fs::create_dir(d.join("sub")).unwrap();
    let m = msys(&d);
    let o = lajush_in(&d, &["run", &format!("cat {m}/a.txt; echo {m}/*.txt; [ -d /c ] && echo drive; cd {m}/sub && pwd -W")]);
    let sub = d.join("sub").to_str().unwrap().replace('\\', "/");
    assert_eq!((o.code, o.stdout), (Some(0), format!("A\n{m}/a.txt\ndrive\n{sub}\n")), "stderr: {}", o.stderr);
}

/// Started without its launcher, git still finds the shell that aliases and hooks run in, with `MSYSTEM` set or not.
#[cfg(windows)]
#[test]
fn git_runs_aliases_without_its_launcher() {
    let alias = r#""$LAUNCHER" -c alias.found='!command -v sh >/dev/null && echo found' found"#;
    let path = std::env::var_os("PATH").unwrap();
    let launcher =
        std::env::split_paths(&path).find(|d| d.ends_with("cmd") && d.join("git.exe").is_file()).expect("Git for Windows on PATH");
    let command = format!("{alias}; MSYSTEM=MINGW64 {alias}");
    let o = lajush_env(&fresh_dir("git_direct"), &["run", &command], &[("LAUNCHER", launcher.join("git.exe").to_str().unwrap())]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "found\nfound\n"), "stderr: {}", o.stderr);
}

#[test]
fn bash_control_flow_runs() {
    let o = run("for", "for i in 1 2 3; do echo n$i; done");
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "n1\nn2\nn3\n"), "stderr: {}", o.stderr);
}

/// A Windows program gets only its standard streams, so a descriptor above 2
/// that the shell holds open must not stop it from starting.
#[test]
fn programs_start_while_a_descriptor_above_2_is_open() {
    let (echo, nl) = system_echo();
    let o = run("fd3_open", &format!("exec 3>&2; {echo} X; echo $?; {echo} Y 3>/dev/null"));
    assert_eq!((o.code, o.stdout), (Some(0), format!("X{nl}0\nY{nl}")), "stderr: {}", o.stderr);
}

/// bash 5.2 reads a `case` pattern's `)` inside `$(...)` as the pattern's end.
#[test]
fn case_runs_inside_command_substitution() {
    let o = run("case_in_subst", "x=$(case a in a) echo A;; esac); echo \"[$x]\"");
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "[A]\n"), "stderr: {}", o.stderr);
}

/// bash 5.2 keeps a backslash that ends the command text as a backslash.
#[test]
fn a_trailing_backslash_is_literal() {
    let o = run("trailing_backslash", "echo a\\");
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "a\\\n"), "stderr: {}", o.stderr);
}

/// bash 5.2 ends `$(...)` when its output closes: a background job whose
/// output goes elsewhere does not hold it open.
#[test]
fn command_substitution_does_not_wait_for_a_detached_background_job() {
    let start = Instant::now();
    let o = run("subst_background", "x=$(sleep 20 >/dev/null 2>&1 &); echo done");
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "done\n"), "stderr: {}", o.stderr);
    assert!(start.elapsed() < Duration::from_secs(10), "took {:?}", start.elapsed());
}

#[test]
fn gnu_names_resolve_to_bundled_commands_not_system32() {
    let o = run("gnu_names", "type -t sort expand seq cat ls head");
    assert_eq!(o.stdout, "builtin\n".repeat(6), "stderr: {}", o.stderr);
}

#[test]
fn skip_listed_names_stay_native() {
    let o = run("native_names", "type -t whoami hostname more");
    assert_eq!(o.stdout, "file\n".repeat(3), "stderr: {}", o.stderr);
}

#[test]
fn bundled_sort_has_gnu_flags() {
    let o = run("sort", r"printf 'a\nc\nb\n' | sort -r");
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "c\nb\na\n"), "stderr: {}", o.stderr);
}

#[test]
fn bundled_commands_work_mid_pipeline() {
    let o = run("pipeline", "seq 5 | sort -r | head -n 2");
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "5\n4\n"), "stderr: {}", o.stderr);
}

#[test]
fn pipeline_ends_when_reader_exits_early() {
    let o = run("yes_head", "yes | head -n 1");
    assert_eq!(o.stdout, "y\n", "stderr: {}", o.stderr);
}

#[test]
fn redirect_writes_into_shell_working_dir() {
    let d = fresh_dir("redirect");
    let o = lajush_in(&d, &["run", "seq 3 > out.txt && cat out.txt"]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "1\n2\n3\n"), "stderr: {}", o.stderr);
    assert_eq!(std::fs::read_to_string(d.join("out.txt")).unwrap(), "1\n2\n3\n");
}

#[test]
fn cd_applies_to_later_commands() {
    let d = fresh_dir("cd");
    std::fs::create_dir(d.join("sub")).unwrap();
    std::fs::write(d.join("sub").join("f.txt"), "hello\n").unwrap();
    let o = lajush_in(&d, &["run", "cd sub && cat f.txt"]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "hello\n"), "stderr: {}", o.stderr);
}

#[test]
fn windows_paths_work_with_forward_slashes_and_quoted_backslashes() {
    let d = fresh_dir("winpath");
    let f = d.join("f.txt");
    std::fs::write(&f, "content\n").unwrap();
    let back = f.to_string_lossy().into_owned();
    let fwd = back.replace('\\', "/");
    for cmd in [format!("cat {fwd}"), format!("cat '{back}'")] {
        let o = lajush_in(&d, &["run", &cmd]);
        assert_eq!((o.code, o.stdout.as_str()), (Some(0), "content\n"), "{cmd}: stderr {}", o.stderr);
    }
}

#[cfg(windows)]
#[test]
fn unquoted_windows_paths_work() {
    let d = fresh_dir("winpath_unquoted");
    std::fs::create_dir(d.join("sub")).unwrap();
    std::fs::create_dir(d.join("dir")).unwrap();
    std::fs::write(d.join("sub").join("f.txt"), "SUB\n").unwrap();
    std::fs::write(d.join("dir").join("f.txt"), "DIR\n").unwrap();
    std::fs::write(d.join("dir").join("g.txt"), "G\n").unwrap();
    std::fs::write(d.join("build.cmd"), "@echo BUILD-RAN\r\n").unwrap();
    std::fs::create_dir_all(d.join("node_modules").join("@types")).unwrap();
    std::fs::write(d.join("node_modules").join("@types").join("x.d.ts"), "TYPES\n").unwrap();
    let abs = d.to_string_lossy().into_owned();
    for (cmd, expected) in [
        (format!(r"cat {abs}\sub\f.txt"), "SUB\n"),
        (r"cat sub\f.txt".to_string(), "SUB\n"),
        (r"cmd /c .\build.cmd".to_string(), "BUILD-RAN\r\n"),
        (format!(r"cmd /c type {abs}\dir\f.txt"), "DIR\n"),
        (format!(r"cd {abs}\dir\ && cat f.txt"), "DIR\n"),
        (r"cat node_modules\@types\x.d.ts".to_string(), "TYPES\n"),
        (r"[[ a.b =~ a\.b ]] && echo yes || echo no".to_string(), "yes\n"),
        (r"case a.b in a\.b) echo yes;; *) echo no;; esac".to_string(), "yes\n"),
        (r"case axb in a\.b) echo yes;; *) echo no;; esac".to_string(), "no\n"),
    ] {
        let o = lajush_in(&d, &["run", &cmd]);
        assert_eq!((o.code, o.stdout.as_str()), (Some(0), expected), "{cmd}: stderr {}", o.stderr);
    }
    let o = lajush_in(&d, &["run", &format!(r"ls {abs}\dir\*.txt")]);
    assert_eq!(o.code, Some(0), "stderr {}", o.stderr);
    assert!(o.stdout.contains("f.txt") && o.stdout.contains("g.txt") && o.stdout.lines().count() == 2, "{:?}", o.stdout);
}

#[test]
fn backslash_before_a_command_name_runs_the_command() {
    for script in [r"\echo hi", r"\builtin echo hi", "cat <<\\EOF\nhi\nEOF"] {
        let o = run("backslash_cmd", script);
        assert_eq!((o.code, o.stdout.as_str()), (Some(0), "hi\n"), "{script}: stderr {}", o.stderr);
    }
}

#[test]
fn escaped_backslashes_keep_bash_meaning() {
    let o = run("tr_cr", r"printf 'a\r\n' | tr -d \\r | wc -c");
    assert_eq!((o.code, o.stdout.trim()), (Some(0), "2"), "stderr: {}", o.stderr);
}

#[cfg(windows)]
#[test]
fn variable_followed_by_windows_path_works() {
    let d = fresh_dir("winpath_var");
    std::fs::create_dir(d.join("sub")).unwrap();
    std::fs::write(d.join("sub").join("f.txt"), "VAR\n").unwrap();
    let abs = d.to_string_lossy().into_owned();
    let o = lajush_env(&d, &["run", r"cat $LAJUSH_TEST_DIR\sub\f.txt"], &[("LAJUSH_TEST_DIR", &abs)]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "VAR\n"), "stderr: {}", o.stderr);
}

#[cfg(windows)]
#[test]
fn windows_paths_inside_command_substitution_work() {
    let d = fresh_dir("winpath_cmdsub");
    std::fs::create_dir(d.join("sub")).unwrap();
    std::fs::write(d.join("sub").join("f.txt"), "SUB\n").unwrap();
    for (cmd, expected) in [
        (r"echo $(cat sub\f.txt)", "SUB\n"),
        (r#"echo "$(cat sub\f.txt)""#, "SUB\n"),
        (r#"echo "got: $(cat sub\f.txt)""#, "got: SUB\n"),
        (r"x=$(cat sub\f.txt); echo $x", "SUB\n"),
        (r"echo $(echo $(cat sub\f.txt))", "SUB\n"),
    ] {
        let o = lajush_in(&d, &["run", cmd]);
        assert_eq!((o.code, o.stdout.as_str()), (Some(0), expected), "{cmd}: stderr {}", o.stderr);
    }
    // A heredoc body is written exactly as typed.
    let o = lajush_in(&d, &["run", "cat > s.sh <<'EOF'\necho $(cat sub\\f.txt)\nEOF"]);
    assert_eq!(o.code, Some(0), "stderr {}", o.stderr);
    assert_eq!(std::fs::read(d.join("s.sh")).unwrap(), b"echo $(cat sub\\f.txt)\n");
    // So is a heredoc inside a substitution, as in `git commit -m "$(cat <<'EOF' …)"`.
    let o = lajush_in(&d, &["run", "printf %s \"$(cat <<'EOF'\nFix sub\\f.txt\nEOF\n)\""]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "Fix sub\\f.txt"), "stderr {}", o.stderr);
}

#[test]
fn write_to_unquoted_windows_path_lands_in_the_right_place() {
    let d = fresh_dir("winpath_write");
    let target = d.join("out.txt");
    let o = lajush_in(&d, &["run", &format!("echo hi > {}", target.to_string_lossy())]);
    assert_eq!(o.code, Some(0), "stderr {}", o.stderr);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "hi\n");
    let names: Vec<_> = std::fs::read_dir(&*d).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, vec![std::ffi::OsString::from("out.txt")], "no mangled extra file");
}

#[test]
fn arguments_with_spaces_survive_the_relaunch() {
    let d = fresh_dir("spaces");
    let o = lajush_in(&d, &["run", "seq 2 > 'a b.txt' && cat 'a b.txt'"]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "1\n2\n"), "stderr: {}", o.stderr);
    assert!(d.join("a b.txt").exists());
}

#[test]
fn failing_bundled_command_reports_on_stderr_under_its_own_name() {
    let o = run("ls_fail", "ls C:/no/such/dir");
    assert_eq!(o.code, Some(2));
    assert_eq!(o.stdout, "");
    assert!(o.stderr.starts_with("ls: cannot access 'C:/no/such/dir': No such file or directory"), "stderr: {:?}", o.stderr);
}

#[test]
fn exit_status_passes_through() {
    assert_eq!(run("exit7", "exit 7").code, Some(7));
}

#[test]
fn syntax_error_is_reported_not_panicked() {
    let o = run("syntax", "if then");
    assert_eq!(o.code, Some(2));
    assert!(!o.stderr.is_empty());
    assert!(!o.stderr.contains("panicked"), "{:?}", o.stderr);
    assert!(!o.stderr.contains("usage:"), "came from the CLI, not the engine: {:?}", o.stderr);
}

#[test]
fn unknown_command_exits_127_naming_it() {
    let o = run("unknown", "nosuch_cmd_xyz");
    assert_eq!(o.code, Some(127));
    assert!(o.stderr.contains("nosuch_cmd_xyz"), "{:?}", o.stderr);
}

#[test]
fn run_without_command_prints_usage() {
    let o = lajush_in(&fresh_dir("run_noarg"), &["run"]);
    assert_eq!(o.code, Some(2));
    assert!(o.stderr.contains("usage: lajush"));
}

#[test]
fn bundled_name_as_first_argument_runs_that_command() {
    let o = lajush_in(&fresh_dir("busybox"), &["seq", "2"]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "1\n2\n"), "{:?}", o.stderr);
}

/// Runs each script in `dir` and returns every one whose exit status, stdout
/// or stderr differs from the expected, with what it gave instead.
fn mismatches(dir: &Path, cases: &[(&str, &str)]) -> Vec<String> {
    cases
        .iter()
        .filter_map(|&(script, want)| {
            let o = lajush_in(dir, &["run", script]);
            let got = (o.code, o.stdout.as_str(), o.stderr.as_str());
            (got != (Some(0), want, "")).then(|| format!("{script}\n  want: {want:?}\n  got:  {got:?}"))
        })
        .collect()
}

/// One awk script in `dir`: the shell around it succeeds, stdout is
/// exactly `want_stdout` (the script echoes awk's own status into it),
/// and stderr is empty, or holds every one of `want_stderr`.
#[cfg(unix)]
fn awk_case(dir: &Path, script: &str, want_stdout: &str, want_stderr: &[&str]) {
    let o = lajush_in(dir, &["run", script]);
    assert_eq!(o.code, Some(0), "{script}\nstdout: {:?}\nstderr: {:?}", o.stdout, o.stderr);
    assert_eq!(o.stdout, want_stdout, "{script}\nstderr: {:?}", o.stderr);
    if want_stderr.is_empty() {
        assert_eq!(o.stderr, "", "{script}");
    }
    for want in want_stderr {
        assert!(o.stderr.contains(want), "{script}\nwant stderr to hold {want:?}\ngot: {:?}", o.stderr);
    }
}

/// One awk script in `dir`, with stderr exactly `want_stderr`: for
/// the messages whose whole prefix is known, so a location that
/// should not be there (or a second warning) fails the test.
#[cfg(unix)]
fn awk_case_exact(dir: &Path, script: &str, want_stdout: &str, want_stderr: &str) {
    let o = lajush_in(dir, &["run", script]);
    assert_eq!(o.code, Some(0), "{script}\nstdout: {:?}\nstderr: {:?}", o.stdout, o.stderr);
    assert_eq!(o.stdout, want_stdout, "{script}\nstderr: {:?}", o.stderr);
    assert_eq!(o.stderr, want_stderr, "{script}");
}

/// `/dev/null`, `/dev/stdin` and `/dev/fd/N` (the name `<(…)` passes) name the
/// null device and the shell's descriptors wherever a built-in reads or
/// writes a file operand, as in bash. Expected answers are GNU's, from Git
/// Bash 5.2 with its coreutils, grep, sed and gawk (`uniq /dev/stdin`, which
/// MSYS cannot open, from Linux).
#[test]
fn dev_files_name_the_null_device_and_shell_descriptors() {
    let d = fresh_dir("devfiles");
    std::fs::write(d.join("f.txt"), "x\n").unwrap();
    let bad = mismatches(
        &d,
        &[
            ("cat /dev/null; echo $?", "0\n"),
            ("head /dev/null; tail /dev/null; echo $?", "0\n"),
            ("wc /dev/null", "      0       0       0 /dev/null\n"),
            ("wc -l /dev/null f.txt", "      0 /dev/null\n      1 f.txt\n      1 total\n"),
            ("grep -c x /dev/null; echo $?", "0\n1\n"),
            ("grep x f.txt /dev/null", "f.txt:x\n"),
            ("sort /dev/null; uniq /dev/null; cut -c1 /dev/null; sed p /dev/null; awk 1 /dev/null; echo $?", "0\n"),
            ("echo hi | cat /dev/stdin", "hi\n"),
            ("head -c 3 /dev/zero | od -An -tx1", " 00 00 00\n"),
            ("head -c 70000 /dev/urandom | wc -c; head -c 9 /dev/random | wc -c", "70000\n9\n"),
            ("echo hi | cat - /dev/stdin", "hi\n"),
            ("echo hi | head -1 /dev/stdin; echo hi | tail -1 /dev/stdin", "hi\nhi\n"),
            ("echo hi | wc -l /dev/stdin", "1 /dev/stdin\n"),
            ("echo hi | grep -c h /dev/stdin", "1\n"),
            ("echo hi | sort /dev/stdin; echo hi | uniq /dev/stdin; echo hi | cut -c1 /dev/stdin", "hi\nhi\nh\n"),
            ("cat <(echo hi)", "hi\n"),
            (r"head -1 <(printf 'a\nb\n'); tail -1 <(printf 'a\nb\n')", "a\nb\n"),
            (r"grep -c . <(printf 'a\nb\n')", "2\n"),
            ("grep -H a <(echo a)", "/dev/fd/63:a\n"),
            (r"wc -l <(printf 'a\nb\n')", "2 /dev/fd/63\n"),
            (r"sort <(printf 'b\na\n'); uniq <(printf 'a\na\n'); cut -c1 <(echo hi)", "a\nb\na\nh\n"),
            ("sed -n p <(echo hi); awk 1 <(echo hi)", "hi\nhi\n"),
            ("cat f.txt <(echo y) f.txt", "x\ny\nx\n"),
            ("grep -f /dev/null f.txt; echo $?", "1\n"),
            ("sed -f /dev/null f.txt; awk -f /dev/null f.txt; echo $?", "x\n0\n"),
            ("grep -f <(echo x) f.txt", "x\n"),
            ("sort -o /dev/null f.txt; echo $?", "0\n"),
            ("uniq f.txt /dev/null; echo $?", "0\n"),
            ("sed -n 'w /dev/null' f.txt; echo $?", "0\n"),
            (r#"awk '{print > "/dev/null"}' f.txt; echo $?"#, "0\n"),
        ],
    );
    assert!(bad.is_empty(), "{} of 28 differ:\n{}", bad.len(), bad.join("\n"));
}

/// The field fast paths (F23) keep gawk's answers: a field read as a number
/// (`field_num`), a field printed straight from the record (`print_field`),
/// and whole digit strings added up without the float parser
/// (`looks_numeric`). Expected answers are gawk's on the same files.
#[test]
fn awk_field_fast_paths_keep_gawk_answers() {
    let d = fresh_dir("awk_fast_paths");
    std::fs::write(
        d.join("nums.txt"),
        "1 2 3 4 5 6 7 8 9 10 11 12 13\n10 20 30 40 50 60 70 80 90 100 110 120 130\n-5 -4 -3 -2 -1 0 1 2 3 4 5 6 7\n1.5 2.5 3.5 4.5 5.5 6.5 7.5 8.5 9.5 10.5 11.5 12.5 13.5\n",
    )
    .unwrap();
    std::fs::write(d.join("colon.txt"), "1:2:3\n10:20:30\n").unwrap();
    std::fs::write(d.join("big.txt"), "123456789012345678 1\n1234567890123456789 1\n").unwrap();
    let bad = mismatches(
        &d,
        &[
            ("awk '{s+=$11} END{print s}' nums.txt", "137.5\n"),
            ("awk '{print $1,$5,$13}' nums.txt", "1 5 13\n10 50 130\n-5 -1 7\n1.5 5.5 13.5\n"),
            ("awk '{s+=$2+$3} END{print s}' nums.txt", "54\n"),
            ("awk '{$11++; print $11}' nums.txt", "12\n111\n6\n12.5\n"),
            ("awk '{$11+=100; print $11}' nums.txt", "111\n210\n105\n111.5\n"),
            ("awk '{s+=$99} END{print s}' nums.txt", "0\n"),
            ("awk '{s+=$0} END{print s}' nums.txt", "7.5\n"),
            ("awk '{$2=99; print $1,$2,$3}' nums.txt", "1 99 3\n10 99 30\n-5 99 -3\n1.5 99 3.5\n"),
            ("awk -F: '{s+=$3} END{print s}' colon.txt", "33\n"),
            ("awk -F: '{print $1,$3}' colon.txt", "1 3\n10 30\n"),
            ("awk '{print $1}' big.txt", "123456789012345678\n1234567890123456789\n"),
            ("awk '{s+=$1} END{print s}' big.txt", "1358024679135802368\n"),
        ],
    );
    assert!(bad.is_empty(), "{} of 12 differ:\n{}", bad.len(), bad.join("\n"));
}

/// A partial field split (F23) keeps gawk's answers: a record is split
/// only as far as the field asked for, `NF` still forces the whole split,
/// a set field still rebuilds `$0`, and changing `FS` after a record was
/// read still splits it with the old `FS`. Expected answers are gawk's on
/// the same files.
#[test]
fn awk_partial_split_keeps_gawk_answers() {
    let d = fresh_dir("awk_partial_split");
    std::fs::write(
        d.join("nums.txt"),
        "1 2 3 4 5 6 7 8 9 10 11 12 13\n10 20 30 40 50 60 70 80 90 100 110 120 130\n-5 -4 -3 -2 -1 0 1 2 3 4 5 6 7\n1.5 2.5 3.5 4.5 5.5 6.5 7.5 8.5 9.5 10.5 11.5 12.5 13.5\n",
    )
    .unwrap();
    std::fs::write(d.join("utf8.txt"), "a bé c\nd e f\n").unwrap();
    let bad = mismatches(
        &d,
        &[
            // Only the first field is ever asked for: the rest of the
            // record must never be scanned, but the answers stay gawk's.
            ("awk '{s+=$1} END{print s}' nums.txt", "7.5\n"),
            ("awk '{print $1}' nums.txt", "1\n10\n-5\n1.5\n"),
            // The last field needs the whole split; `NF` forces it too.
            ("awk '{s+=$13} END{print s}' nums.txt", "163.5\n"),
            ("awk '{s+=$11; n=NF} END{print s, n}' nums.txt", "137.5 13\n"),
            ("awk '{print $NF}' nums.txt", "13\n130\n7\n13.5\n"),
            // A set field rebuilds `$0` from the full split.
            ("awk '{$1=99; print $1,$2,$13}' nums.txt", "99 2 13\n99 20 130\n99 -4 7\n99 2.5 13.5\n"),
            (
                "awk '{$11++; print $0}' nums.txt",
                "1 2 3 4 5 6 7 8 9 10 12 12 13\n10 20 30 40 50 60 70 80 90 100 111 120 130\n-5 -4 -3 -2 -1 0 1 2 3 4 6 6 7\n1.5 2.5 3.5 4.5 5.5 6.5 7.5 8.5 9.5 10.5 12.5 12.5 13.5\n",
            ),
            // `FS` changed after the first record was read: that record
            // still splits on the old `FS`; later records on the new one.
            ("awk 'NR==1{FS=\":\"} {print $2}' nums.txt", "2\n\n\n\n"),
            // A printed field that is not ASCII goes through the encode
            // path, not the ASCII fast path, and keeps its bytes.
            ("awk '{print $2}' utf8.txt", "bé\ne\n"),
            // One print after another, fields of different lengths: the
            // reused print buffer must not carry a longer line over.
            ("awk '{print $13, $1}' nums.txt", "13 1\n130 10\n7 -5\n13.5 1.5\n"),
            // A redirected non-ASCII print goes through the encode path.
            ("awk '{print $2 > \"o.txt\"}' utf8.txt; cat o.txt", "bé\ne\n"),
            // A print inside a function, between two prints: the reused
            // buffer belongs to the outer print, not the inner one.
            ("awk 'function f(){print \"in\"} {print $1; f(); print $2}' nums.txt", "1\nin\n2\n10\nin\n20\n-5\nin\n-4\n1.5\nin\n2.5\n"),
        ],
    );
    assert!(bad.is_empty(), "{} of 12 differ:\n{}", bad.len(), bad.join("\n"));
}

/// A one-character `FS` (or `split` separator) follows gawk's case
/// rules: a one-ASCII-character separator is literal, so `IGNORECASE`
/// neither changes its fields nor splits the record again when toggled
/// — before the first field, or after a partial split has stopped at
/// `$1`. A separator gawk reaches through its regex path — a multibyte
/// character, or an ASCII character in paragraph mode, where the
/// separator is `(c)|\n` — obeys `IGNORECASE` as a regex separator
/// does; those splits are made whole at the first field access and
/// never resumed, so a later toggle cannot redo or duplicate them.
/// The ASCII toggle
/// cases are the regression test for the duplicated fields a resumed
/// split once produced (`NF` 5 where gawk says 3). Expected answers
/// are gawk's on the same files (`LC_CTYPE=C.UTF-8` for the multibyte
/// cases).
#[test]
fn awk_one_character_separator_case_follows_gawk() {
    let d = fresh_dir("awk_char_icase");
    std::fs::write(d.join("char.txt"), "1a2A3a4\n5A6a7\n").unwrap();
    std::fs::write(d.join("utf8char.txt"), "1é2É3é4\n").unwrap();
    std::fs::write(d.join("para.txt"), "1a2\n3A4\n\n5a6\n").unwrap();
    std::fs::write(d.join("nums.txt"), "1 2 3\n10 20 30\n").unwrap();
    std::fs::write(d.join("short.txt"), "a b c\n\nx y\n").unwrap();
    let bad = mismatches(
        &d,
        &[
            // The same fields with `IGNORECASE` off and on: only the
            // literal `a` separates, never `A`.
            ("awk 'BEGIN{FS=\"a\"} {print NF,$1,$2,$3}' char.txt", "3 1 2A3 4\n2 5A6 7 \n"),
            ("awk 'BEGIN{FS=\"a\"; IGNORECASE=1} {print NF,$1,$2,$3}' char.txt", "3 1 2A3 4\n2 5A6 7 \n"),
            // Toggled on after `$1` stopped the split part-way: the
            // rest of the record splits as it began, and the next
            // record too. This is the `NF` 5 against 3 reproducer.
            ("awk 'BEGIN{FS=\"a\"} {x=$1; IGNORECASE=1; print $3,NF}' char.txt", "4 3\n 2\n"),
            ("awk 'BEGIN{FS=\"a\"} {x=$1; IGNORECASE=1; print x,NF,$2,$3}' char.txt", "1 3 2A3 4\n5A6 2 7 \n"),
            // And toggled off after `$1`, having started on.
            ("awk 'BEGIN{FS=\"a\"; IGNORECASE=1} {x=$1; IGNORECASE=0; print x,NF,$2,$3}' char.txt", "1 3 2A3 4\n5A6 2 7 \n"),
            // Toggled either way before any field is read.
            ("awk 'BEGIN{FS=\"a\"} {IGNORECASE=1; print NF,$2}' char.txt", "3 2A3\n2 7\n"),
            ("awk 'BEGIN{FS=\"a\"; IGNORECASE=1} {IGNORECASE=0; print NF,$2}' char.txt", "3 2A3\n2 7\n"),
            // An upper-case ASCII separator is just as literal.
            ("awk 'BEGIN{FS=\"A\"; IGNORECASE=1} {print NF,$1,$2}' char.txt", "2 1a2 3a4\n2 5 6a7\n"),
            // A separator of more bytes than one, and toggling after
            // `$1` there: the whole split is made at the first field,
            // and the toggle does not remake it.
            ("awk 'BEGIN{FS=\"é\"} {print NF,$1,$2,$3}' utf8char.txt", "3 1 2É3 4\n"),
            ("awk 'BEGIN{FS=\"é\"} {x=$1; IGNORECASE=1; print x,NF,$2,$3}' utf8char.txt", "1 3 2É3 4\n"),
            // With `IGNORECASE` on from the start, the multibyte
            // separator obeys it as gawk's regex path does, upper-case
            // separator and all; toggling it off after `$1` does not
            // remake the whole split made at that first access.
            ("awk 'BEGIN{FS=\"é\"; IGNORECASE=1} {print NF,$1,$2,$3,$4}' utf8char.txt", "4 1 2 3 4\n"),
            ("awk 'BEGIN{FS=\"É\"; IGNORECASE=1} {print NF,$1,$2,$3,$4}' utf8char.txt", "4 1 2 3 4\n"),
            ("awk 'BEGIN{FS=\"é\"; IGNORECASE=1} {x=$1; IGNORECASE=0; print x,NF,$2,$3,$4}' utf8char.txt", "1 4 2 3 4\n"),
            // `split` with a one-ASCII-character string separator, named
            // or taken from `FS`, is literal too, separators and all.
            ("awk 'BEGIN{IGNORECASE=1; n=split(\"1a2A3a4\",a,\"a\"); print n,a[1],a[2],a[3]}'", "3 1 2A3 4\n"),
            ("awk 'BEGIN{FS=\"a\"; IGNORECASE=1; n=split(\"1a2A3\",b); print n,b[2]}'", "2 2A3\n"),
            ("awk 'BEGIN{IGNORECASE=1; n=split(\"1a2A3\",a,\"a\",s); print n,s[1],s[2]}'", "2 a \n"),
            // A multibyte `split` separator obeys `IGNORECASE`, and the
            // separators array keeps the character actually matched.
            ("awk 'BEGIN{IGNORECASE=1; n=split(\"1é2É3é4\",a,\"é\",s); print n,a[1],a[2],a[3],a[4],s[1],s[2],s[3]}'", "4 1 2 3 4 é É é\n"),
            // A regular-expression separator still obeys `IGNORECASE`,
            // in `split` and as `FS`.
            ("awk 'BEGIN{IGNORECASE=1; n=split(\"1a2A3a4\",a,/[a]/); print n,a[2],a[3],a[4]}'", "4 2 3 4\n"),
            ("awk 'BEGIN{IGNORECASE=1; n=split(\"1a2A3a4\",a,\"[a]\"); print n,a[2],a[3],a[4]}'", "4 2 3 4\n"),
            ("awk 'BEGIN{FS=\"[a]\"; IGNORECASE=1} {print NF,$1,$2,$3,$4}' char.txt", "4 1 2 3 4\n3 5 6 7 \n"),
            // The whitespace and empty separators are untouched.
            ("awk 'BEGIN{FS=\" \"; IGNORECASE=1} {print NF,$2}' nums.txt", "3 2\n3 20\n"),
            ("awk 'BEGIN{FS=\"\"; IGNORECASE=1} {print NF,$1,$2}' short.txt", "5 a  \n0  \n3 x  \n"),
            // Paragraph mode still splits at newlines as well, and a
            // toggle after `$1` does not remake that split either.
            ("awk 'BEGIN{RS=\"\"; FS=\"a\"} {print NR,NF,$1,$2,$3}' para.txt", "1 3 1 2 3A4\n2 2 5 6 \n"),
            ("awk 'BEGIN{RS=\"\"; FS=\"a\"} {x=$1; IGNORECASE=1; print NR,x,NF,$2,$3}' para.txt", "1 1 3 2 3A4\n2 5 2 6 \n"),
            // In paragraph mode the separator is `(a)|\n`, a regex path,
            // so `IGNORECASE` on from the start splits at `A` too;
            // toggling it off after `$1` does not remake that split.
            ("awk 'BEGIN{RS=\"\"; FS=\"a\"; IGNORECASE=1} {print NR,NF,$1,$2,$3,$4}' para.txt", "1 4 1 2 3 4\n2 2 5 6  \n"),
            (
                "awk 'BEGIN{RS=\"\"; FS=\"a\"; IGNORECASE=1} {x=$1; IGNORECASE=0; print NR,x,NF,$2,$3,$4}' para.txt",
                "1 1 4 2 3 4\n2 5 2 6  \n",
            ),
            // Paragraph mode does not leak into `split`: its default
            // separator stays the literal ASCII `a`, newline and all.
            ("awk 'BEGIN{RS=\"\"; FS=\"a\"; IGNORECASE=1; n=split(\"1a2\\n3A4\",b); print n,b[1],b[2]}'", "2 1 2\n3A4\n"),
        ],
    );
    assert!(bad.is_empty(), "{} of 27 differ:\n{}", bad.len(), bad.join("\n"));
}

/// Paragraph mode's extra newline separator (#19) applies only to a
/// one-ASCII-character `FS`, as gawk 5.2.1 actually behaves: a
/// multibyte character separator and any regexp separator (multibyte
/// or ASCII) split only where they match, so a newline inside a field
/// stays in that field. The gawk manual states the rule for a single
/// character against a null or regexp `FS`; the multibyte literal is
/// gawk's observed behaviour (`LC_CTYPE=C.UTF-8`). `IGNORECASE` still
/// governs the multibyte and regexp separators, and the ASCII
/// paragraph separator still splits at newlines and obeys it too.
#[test]
fn awk_paragraph_newline_separator_follows_gawk() {
    let d = fresh_dir("awk_para_fs");
    std::fs::write(d.join("para.txt"), "aéb\ncÉd\n\neé\nf\n").unwrap();
    std::fs::write(d.join("ascii.txt"), "axb\ncxd\n\n").unwrap();
    std::fs::write(d.join("xy.txt"), "axyb\ncxyd\n\n").unwrap();
    std::fs::write(d.join("a.txt"), "1a2\n3A4\n\n").unwrap();
    let bad = mismatches(
        &d,
        &[
            // A multibyte character separator: no newline split, with
            // `IGNORECASE` off or on, either case of separator.
            ("awk 'BEGIN{RS=\"\"; FS=\"é\"} {print NR,NF,$1,$2,$3}' para.txt", "1 2 a b\ncÉd \n2 2 e \nf \n"),
            ("awk 'BEGIN{RS=\"\"; FS=\"é\"; IGNORECASE=1} {print NR,NF,$1,$2,$3,$4}' para.txt", "1 3 a b\nc d \n2 2 e \nf  \n"),
            ("awk 'BEGIN{RS=\"\"; FS=\"É\"; IGNORECASE=1} {print NR,NF,$1,$2,$3,$4}' para.txt", "1 3 a b\nc d \n2 2 e \nf  \n"),
            // A regexp separator naming the multibyte character: the
            // same, `IGNORECASE` included.
            ("awk 'BEGIN{RS=\"\"; FS=\"[é]\"} {print NR,NF,$1,$2,$3}' para.txt", "1 2 a b\ncÉd \n2 2 e \nf \n"),
            ("awk 'BEGIN{RS=\"\"; FS=\"[é]\"; IGNORECASE=1} {print NR,NF,$1,$2,$3,$4}' para.txt", "1 3 a b\nc d \n2 2 e \nf  \n"),
            // A one-ASCII-character separator keeps the newline split.
            ("awk 'BEGIN{RS=\"\"; FS=\"x\"} {print NR,NF,$1,$2,$3,$4}' ascii.txt", "1 4 a b c d\n"),
            ("awk 'BEGIN{RS=\"\"; FS=\"a\"} {print NR,NF,$1,$2,$3}' a.txt", "1 3 1 2 3A4\n"),
            ("awk 'BEGIN{RS=\"\"; FS=\"a\"; IGNORECASE=1} {print NR,NF,$1,$2,$3,$4}' a.txt", "1 4 1 2 3 4\n"),
            // An ASCII regexp separator gets no newline split either.
            ("awk 'BEGIN{RS=\"\"; FS=\"[x]\"} {print NR,NF,$1,$2,$3}' ascii.txt", "1 3 a b\nc d\n"),
            ("awk 'BEGIN{RS=\"\"; FS=\"xy\"} {print NR,NF,$1,$2,$3}' xy.txt", "1 3 a b\nc d\n"),
            ("awk 'BEGIN{RS=\"\"; FS=\"[a]\"} {print NR,NF,$1,$2}' a.txt", "1 2 1 2\n3A4\n"),
            ("awk 'BEGIN{RS=\"\"; FS=\"[a]\"; IGNORECASE=1} {print NR,NF,$1,$2,$3}' a.txt", "1 3 1 2\n3 4\n"),
            // A set field rebuilds `$0` from the fields as split: the
            // newline that stayed inside `$2` goes with it.
            ("awk 'BEGIN{RS=\"\"; FS=\"é\"} {$2=\"Z\"; print $0,NF}' para.txt", "a Z 2\ne Z 2\n"),
            ("awk 'BEGIN{RS=\"\"; FS=\"[x]\"} {$2=\"Z\"; print $0,NF}' ascii.txt", "a Z d 3\n"),
            // Paragraph mode does not leak into `split`.
            ("awk 'BEGIN{RS=\"\"; FS=\"é\"; n=split(\"aéb\\ncéd\",b); print n,b[2]}'", "3 b\nc\n"),
            ("awk 'BEGIN{RS=\"\"; FS=\"[x]\"; n=split(\"axb\\ncxd\",b); print n,b[2]}'", "3 b\nc\n"),
        ],
    );
    assert!(bad.is_empty(), "{} of 16 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `BEGINFILE` runs for every command-line input file, opened or not
/// (#20): gawk 5.2.1 attempts the open first, sets `ERRNO` and
/// `PROCINFO["errno"]` from the result (clearing both on success,
/// whether or not a `BEGINFILE` rule exists), clears `$0` and the
/// fields, then runs `BEGINFILE`. `nextfile` there skips the file:
/// a file that opened still gets its `ENDFILE`, a file that did not
/// gets neither `ENDFILE` nor the fatal or directory warning.
/// Without `nextfile`, a cannot-open file is the usual fatal after
/// `BEGINFILE`, and a directory is warned about and skipped; the
/// decision rests on the saved open result, not on `ERRNO` as
/// `BEGINFILE` may have left it. Unix only: the cases lean on POSIX
/// error texts and errno values. Expected answers are gawk's.
#[cfg(unix)]
#[test]
fn awk_beginfile_runs_before_cannot_open_fatal() {
    let d = fresh_dir("awk_beginfile");
    std::fs::write(d.join("ok.txt"), "hello\n").unwrap();
    std::fs::write(d.join("ok2.txt"), "a b c\n").unwrap();
    std::fs::create_dir(d.join("dir")).unwrap();
    // A missing file: `BEGINFILE` first, with `ERRNO` set, then the
    // fatal; no `ENDFILE`, no `END`.
    awk_case(
        &d,
        r#"awk 'BEGINFILE{print "BF",FILENAME,ERRNO,PROCINFO["errno"]} {print} ENDFILE{print "EF",FILENAME} END{print "END"}' missing.txt; echo rc=$?"#,
        "BF missing.txt No such file or directory 2\nrc=2\n",
        &["fatal: cannot open file `missing.txt' for reading: No such file or directory"],
    );
    // `nextfile` in `BEGINFILE` skips a missing file and a directory
    // alike: no fatal, no warning, no `ENDFILE` for either.
    awk_case(
        &d,
        r#"awk 'BEGINFILE{print "BF",FILENAME,ERRNO; if (ERRNO != "") nextfile} {print} ENDFILE{print "EF",FILENAME} END{print "END"}' missing.txt ok.txt; echo rc=$?"#,
        "BF missing.txt No such file or directory\nBF ok.txt \nhello\nEF ok.txt\nEND\nrc=0\n",
        &[],
    );
    awk_case(
        &d,
        r#"awk 'BEGINFILE{print "BF",FILENAME,ERRNO; if (ERRNO != "") nextfile} {print} ENDFILE{print "EF",FILENAME} END{print "END"}' dir ok.txt; echo rc=$?"#,
        "BF dir Is a directory\nBF ok.txt \nhello\nEF ok.txt\nEND\nrc=0\n",
        &[],
    );
    // A directory without `nextfile`: `BEGINFILE`, then the warning,
    // and the next file runs; no `ENDFILE` for the directory.
    awk_case(
        &d,
        r#"awk 'BEGINFILE{print "BF",FILENAME,ERRNO} {print} ENDFILE{print "EF",FILENAME} END{print "END"}' dir ok.txt; echo rc=$?"#,
        "BF dir Is a directory\nBF ok.txt \nhello\nEF ok.txt\nEND\nrc=0\n",
        &["warning: command line argument `dir' is a directory: skipped"],
    );
    // A directory alone leaves its `ERRNO` standing into `END`.
    awk_case(
        &d,
        r#"awk 'BEGIN{ERRNO="s"} {print} END{print "END",ERRNO,PROCINFO["errno"]}' dir; echo rc=$?"#,
        "END Is a directory 21\nrc=0\n",
        &["warning: command line argument `dir' is a directory: skipped"],
    );
    // `exit` in `BEGINFILE` of a missing file: `END` runs, no fatal.
    awk_case(
        &d,
        r#"awk 'BEGINFILE{print "BF",ERRNO; exit 7} {print} END{print "END"}' missing.txt ok.txt; echo rc=$?"#,
        "BF No such file or directory\nEND\nrc=7\n",
        &[],
    );
    // `nextfile` in `BEGINFILE` of a file that opened: its
    // `ENDFILE` runs and the next file is processed, stdin included.
    awk_case(
        &d,
        r#"awk 'BEGINFILE{print "BF",FILENAME; nextfile} {print} ENDFILE{print "EF",FILENAME} END{print "END"}' ok.txt ok2.txt; echo rc=$?"#,
        "BF ok.txt\nEF ok.txt\nBF ok2.txt\nEF ok2.txt\nEND\nrc=0\n",
        &[],
    );
    awk_case(
        &d,
        r#"printf 'hi\n' | awk 'BEGINFILE{print "BF",FILENAME; nextfile} {print} ENDFILE{print "EF",FILENAME} END{print "END"}'; echo rc=$?"#,
        "BF -\nEF -\nEND\nrc=0\n",
        &[],
    );
    // A successful open clears a preset `ERRNO` and errno even with
    // no `BEGINFILE` rule at all.
    awk_case(
        &d,
        r#"awk 'BEGIN{ERRNO="sentinel"; PROCINFO["errno"]=99} {print "["ERRNO"]",PROCINFO["errno"]}' ok.txt; echo rc=$?"#,
        "[] 0\nrc=0\n",
        &[],
    );
    // `$0`, the fields and `ERRNO` are cleared before `BEGINFILE`
    // of the second file too; `ENDFILE` still sees the last record.
    awk_case(
        &d,
        r#"awk 'BEGINFILE{print "BF",FILENAME,"["$0"]",NF,"["ERRNO"]"} {print} ENDFILE{print "EF",FILENAME,NF}' ok2.txt ok.txt; echo rc=$?"#,
        "BF ok2.txt [] 0 []\na b c\nEF ok2.txt 3\nBF ok.txt [] 0 []\nhello\nEF ok.txt 1\nrc=0\n",
        &[],
    );
    // Assignments between files take effect before the next
    // `BEGINFILE`, which still runs for the missing file after one.
    awk_case(
        &d,
        r#"awk 'BEGINFILE{print "BF",FILENAME,x,ERRNO} {print x,$0} ENDFILE{print "EF",FILENAME}' x=1 ok.txt x=2 missing.txt; echo rc=$?"#,
        "BF ok.txt 1 \n1 hello\nEF ok.txt\nBF missing.txt 2 No such file or directory\nrc=2\n",
        &["fatal: cannot open file `missing.txt' for reading: No such file or directory"],
    );
    // Clearing `ERRNO` in `BEGINFILE` does not save the file: the
    // saved open result decides, and the fatal still follows.
    awk_case(
        &d,
        r#"awk 'BEGINFILE{ERRNO=""; print "BF cleared"} {print} END{print "END"}' missing.txt; echo rc=$?"#,
        "BF cleared\nrc=2\n",
        &["fatal: cannot open file `missing.txt' for reading: No such file or directory"],
    );
    // A main-input `getline` in `BEGIN` reaches the same
    // `BEGINFILE`-then-fatal path.
    awk_case(
        &d,
        r#"awk 'BEGIN{print getline; print "after"} BEGINFILE{print "BF",FILENAME,ERRNO} END{print "END"}' missing.txt; echo rc=$?"#,
        "BF missing.txt No such file or directory\nrc=2\n",
        &["fatal: cannot open file `missing.txt' for reading: No such file or directory"],
    );
    // An empty argument is not a file: no `BEGINFILE` for it.
    awk_case(
        &d,
        r#"awk 'BEGINFILE{print "BF",FILENAME} {print} ENDFILE{print "EF",FILENAME}' '' ok.txt; echo rc=$?"#,
        "BF ok.txt\nhello\nEF ok.txt\nrc=0\n",
        &[],
    );
    // `nextfile` is not allowed in `ENDFILE` at all, directly or
    // through a function call.
    awk_case(
        &d,
        r#"awk '{print} ENDFILE{print "EF"; nextfile} END{print "END"}' ok.txt; echo rc=$?"#,
        "rc=1\n",
        &["`nextfile' used in ENDFILE action"],
    );
    awk_case(
        &d,
        r#"awk 'function f(){nextfile} {print} ENDFILE{print "EF"; f()} END{print "END"}' ok.txt; echo rc=$?"#,
        "hello\nEF\nrc=2\n",
        &["fatal: `nextfile' cannot be called from a `ENDFILE' rule"],
    );
}

/// A redirected print (F23) keeps gawk's answers: an ASCII line is written
/// without the raw-bytes encode, a repeated target is found without a
/// fresh name string, and the redirect file is buffered like standard
/// output — none of which may change what lands where, in what order, or
/// when `close`/`fflush` take effect. Expected answers are gawk's on the
/// same files.
#[test]
fn awk_redirected_print_keeps_gawk_answers() {
    let d = fresh_dir("awk_redirected_print");
    std::fs::write(d.join("nums.txt"), "1 2 3 4 5 6 7 8 9 10 11 12 13\n10 20 30 40 50 60 70 80 90 100 110 120 130\n").unwrap();
    std::fs::write(d.join("utf8.txt"), "a bé c\nd e f\n").unwrap();
    let bad = mismatches(
        &d,
        &[
            // Several fields to one file, record after record: the same
            // open output is reused, not truncated again.
            ("awk '{print $1,$5,$13 > \"o.txt\"}' nums.txt; cat o.txt", "1 5 13\n10 50 130\n"),
            // Custom `OFS` and `ORS` on a redirected print.
            ("awk 'BEGIN{OFS=\"-\"; ORS=\";\\n\"} {print $1,$3 > \"o.txt\"}' nums.txt; cat o.txt", "1-3;\n10-30;\n"),
            // `ORS` changed while an argument is evaluated: the new
            // `ORS` ends that very line.
            ("awk 'function f(){ORS=\"X\\n\"; return $2} {print $1, f(), $3}' nums.txt", "1 2 3X\n10 20 30X\n"),
            // A target computed per record opens each file it names.
            ("awk '{print $1 > (\"o\" NR \".txt\")}' nums.txt; cat o1.txt o2.txt", "1\n10\n"),
            // Append to a file already open for writing appends.
            ("awk '{print $1 > \"o.txt\"; print $2 >> \"o.txt\"}' nums.txt; cat o.txt", "1\n2\n10\n20\n"),
            // After `close`, `>` truncates again and `>>` appends.
            ("awk 'BEGIN{print \"a\" > \"o.txt\"; close(\"o.txt\"); print \"b\" > \"o.txt\"}'; cat o.txt", "b\n"),
            ("awk 'BEGIN{print \"a\" > \"o.txt\"; close(\"o.txt\"); print \"b\" >> \"o.txt\"}'; cat o.txt", "a\nb\n"),
            // A field past `NF` is empty between its separators.
            ("awk '{print $1,$99,$3 > \"o.txt\"}' nums.txt; cat o.txt", "1  3\n10  30\n"),
            // A set field, numeric and string, and the rebuilt `$0`.
            ("awk '{$2=1.5; print $1,$2,$3 > \"o.txt\"}' nums.txt; cat o.txt", "1 1.5 3\n10 1.5 30\n"),
            (
                "awk '{$2=\"x y\"; print $0 > \"o.txt\"}' nums.txt; cat o.txt",
                "1 x y 3 4 5 6 7 8 9 10 11 12 13\n10 x y 30 40 50 60 70 80 90 100 110 120 130\n",
            ),
            // Non-ASCII fields still go through the encode path.
            ("awk '{print $1,$2,$3 > \"o.txt\"}' utf8.txt; cat o.txt", "a bé c\nd e f\n"),
            // `printf` to a file.
            ("awk '{printf \"%s-%d\\n\", $2, $1 > \"o.txt\"}' nums.txt; cat o.txt", "2-1\n20-10\n"),
            // The target is evaluated after the arguments, once a print:
            // its side effect happens, and the line still lands in the
            // file it names.
            ("awk 'function t(){print \"side\"; return \"o.txt\"} {print $1 > t()}' nums.txt; cat o.txt", "side\nside\n1\n10\n"),
            // An assignment among the arguments, then `$0` rebuilt.
            (
                "awk '{print $2, ($2=99), $0}' nums.txt",
                "2 99 1 99 3 4 5 6 7 8 9 10 11 12 13\n20 99 10 99 30 40 50 60 70 80 90 100 110 120 130\n",
            ),
            // `fflush` on the open file, then more of the same file.
            ("awk 'BEGIN{print \"a\" > \"o.txt\"; fflush(\"o.txt\"); print \"b\" > \"o.txt\"}'; cat o.txt", "a\nb\n"),
            // A pipe is gathered until it is closed.
            ("awk 'BEGIN{print \"x\" | \"cat\"; close(\"cat\"); print \"y\"}'", "x\ny\n"),
            // `/dev/stdout` is standard output, not a file of that name.
            ("awk '{print $1 > \"/dev/stdout\"}' nums.txt", "1\n10\n"),
        ],
    );
    assert!(bad.is_empty(), "{} of 17 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `close` and `fflush` of names that are missing, open for reading,
/// or the standard streams, and a redirection that cannot be opened
/// under `PROCINFO["NONFATAL"]`: gawk's returns, `ERRNO` and warnings.
/// Unix only: the cases lean on POSIX error texts, descriptor clones
/// for the standard names and `cat`/`echo` pipes, none of which
/// Windows answers the same way. Expected answers are gawk 5.2.1's.
#[cfg(unix)]
#[test]
fn awk_close_fflush_missing_input_and_nonfatal_open() {
    let d = fresh_dir("awk_close_fflush");
    std::fs::write(d.join("in.txt"), "hello\n").unwrap();
    awk_case(
        &d,
        r#"awk 'BEGIN{print close("/nope"), ERRNO, PROCINFO["errno"]}'"#,
        "-1 close of redirection that was never opened 0\n",
        &[],
    );
    awk_case(
        &d,
        r#"awk 'BEGIN{print "a" > "o.txt"; print close("o.txt"); print close("o.txt"), ERRNO}'"#,
        "0\n-1 close of redirection that was never opened\n",
        &[],
    );
    // A missing `fflush` warns and leaves `ERRNO` as it was.
    awk_case(
        &d,
        r#"awk 'BEGIN{ERRNO="prev"; print fflush("/nope"); print ERRNO}'"#,
        "-1\nprev\n",
        &["fflush: `/nope' is not an open file, pipe or co-process"],
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{getline v < "in.txt"; print v; ERRNO="prev"; print fflush("in.txt"), ERRNO; print close("in.txt"); getline v < "in.txt"; print v}'"#,
        "hello\n-1 prev\n0\nhello\n",
        "awk: cmd. line:1: warning: fflush: cannot flush: file `in.txt' opened for reading, not writing\n",
    );
    // An input command is a pipe in that warning, not a file.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{"echo hi" | getline v; print v; print fflush("echo hi"); print close("echo hi")}'"#,
        "hi\n-1\n0\n",
        "awk: cmd. line:1: warning: fflush: cannot flush: pipe `echo hi' opened for reading, not writing\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print fflush("/dev/stdin"); print fflush("-")}'"#,
        "-1\n-1\n",
        "awk: cmd. line:1: warning: fflush: `/dev/stdin' is not an open file, pipe or co-process\nawk: cmd. line:1: warning: fflush: `-' is not an open file, pipe or co-process\n",
    );
    // The standard names were never opened until a print redirects
    // to them; then each is its own entry, `-` apart from
    // `/dev/stdout`, closing with 0 and reopening on the next print.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print close("/dev/stdout"), ERRNO; print close("-"), ERRNO; print close("/dev/stderr"), ERRNO}'"#,
        "-1 close of redirection that was never opened\n-1 close of redirection that was never opened\n-1 close of redirection that was never opened\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "a" > "/dev/stdout"; print fflush("/dev/stdout"); print close("/dev/stdout"); print "b" > "/dev/stdout"; print close("/dev/stdout")}'"#,
        "a\n0\n0\nb\n0\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "a" > "-"; print fflush("-"); print "b" > "/dev/stdout"; print close("-"); print close("/dev/stdout"); print "done"}'"#,
        "a\n0\nb\n0\n0\ndone\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print close("/dev/stderr"), ERRNO; print "one" > "/dev/stderr"; print close("/dev/stderr"); print "two" > "/dev/stderr"; print fflush("/dev/stderr"); print close("/dev/stderr"); print "done"}'"#,
        "-1 close of redirection that was never opened\n0\n0\n0\ndone\n",
        "one\ntwo\n",
    );
    // Plain output and the standard entries keep printed order.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "a"; print "b" > "/dev/stdout"; print "c"; print "d" > "-"; print "e" > "/dev/stderr"; print "f"}'"#,
        "a\nb\nc\nd\nf\n",
        "e\n",
    );
    // Closing a standard entry successfully leaves `ERRNO` standing.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{close("/nope"); print "a" > "/dev/stdout"; print close("/dev/stdout"), ERRNO}'"#,
        "a\n0 close of redirection that was never opened\n",
        "",
    );
    // A pipe's status is its command's, explicit or implicit.
    awk_case(&d, r#"awk 'BEGIN{printf "" | "exit 3"; print close("exit 3")}'"#, "3\n", &[]);
    awk_case(&d, r#"awk 'BEGIN{printf "" | "exit 3"}'; echo rc=$?"#, "rc=0\n", &[]);
    awk_case(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-fflush-close.txt"; print fflush("cat > pipe-fflush-close.txt"); print close("cat > pipe-fflush-close.txt")}'; cat pipe-fflush-close.txt"#,
        "0\n0\ny\n",
        &[],
    );
    // `ERRNO` stands through successful prints, flushes and a
    // successful file or input `close`.
    awk_case(
        &d,
        r#"awk 'BEGIN{close("/nope"); print "x" > "o.txt"; fflush("o.txt"); print ERRNO}'"#,
        "close of redirection that was never opened\n",
        &[],
    );
    awk_case(
        &d,
        r#"awk 'BEGIN{close("/nope"); print "x" > "o.txt"; print close("o.txt"), ERRNO, PROCINFO["errno"]}'"#,
        "0 close of redirection that was never opened 0\n",
        &[],
    );
    awk_case(
        &d,
        r#"awk 'BEGIN{close("/nope"); getline v < "in.txt"; print close("in.txt"), ERRNO}'"#,
        "0 close of redirection that was never opened\n",
        &[],
    );
    // A pipe or input command ending nonzero clears `ERRNO`; ending
    // with 0 leaves it standing.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{close("/nope"); printf "" | "exit 3"; print close("exit 3"), "[" ERRNO "]", PROCINFO["errno"]}'"#,
        "3 [] 0\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{close("/nope"); print "y" | "cat"; print close("cat"), ERRNO}'"#,
        "y\n0 close of redirection that was never opened\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{close("/nope"); "echo hi; exit 3" | getline v; print v; print close("echo hi; exit 3"), "[" ERRNO "]"}'"#,
        "hi\n3 []\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{close("/nope"); "echo hi" | getline v; print v; print close("echo hi"), ERRNO}'"#,
        "hi\n0 close of redirection that was never opened\n",
        "",
    );
    // A redirection that cannot be opened: fatal, unless `NONFATAL`
    // exists, globally or for that name, whatever its value.
    awk_case(
        &d,
        r#"awk 'BEGIN{print "x" > "no-dir/o.txt"; print "after"}'; echo rc=$?"#,
        "rc=2\n",
        &["cannot redirect to `no-dir/o.txt': No such file or directory"],
    );
    awk_case(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=0; print "x" > "no-dir/o.txt"; print ERRNO, (PROCINFO["errno"] != 0)}'; echo rc=$?"#,
        "No such file or directory 1\nrc=0\n",
        &[],
    );
    awk_case(
        &d,
        r#"awk 'BEGIN{PROCINFO["no-dir/o.txt","NONFATAL"]=""; print "x" > "no-dir/o.txt"; print ERRNO}'; echo rc=$?"#,
        "No such file or directory\nrc=0\n",
        &[],
    );
    // That failed redirection never opened: `close` says so, with
    // `errno` 0; `fflush` warns it is not open and leaves `ERRNO`;
    // `fflush()` ignores it. Only printing to it again reports the
    // opening error.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "no-dir/o.txt"; print ERRNO; print close("no-dir/o.txt"), ERRNO, PROCINFO["errno"]; print fflush("no-dir/o.txt"), ERRNO; ERRNO="prev"; print fflush(), ERRNO; print "y" > "no-dir/o.txt"; print ERRNO}'"#,
        "No such file or directory\n-1 close of redirection that was never opened 0\n-1 close of redirection that was never opened\n0 prev\nNo such file or directory\n",
        "awk: cmd. line:1: warning: fflush: `no-dir/o.txt' is not an open file, pipe or co-process\n",
    );
    // The same with the policy deleted since: `close` and `fflush`
    // still do not report the opening error, the next print is
    // fatal with it.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "no-dir/o.txt"; delete PROCINFO["NONFATAL"]; print fflush("no-dir/o.txt"), ERRNO; print close("no-dir/o.txt"), ERRNO; print "y" > "no-dir/o.txt"; print "after"}'; echo rc=$?"#,
        "-1 No such file or directory\n-1 close of redirection that was never opened\nrc=2\n",
        "awk: cmd. line:1: warning: fflush: `no-dir/o.txt' is not an open file, pipe or co-process\nawk: cmd. line:1: fatal: cannot redirect to `no-dir/o.txt': No such file or directory\n",
    );
    // A failed open leaves no entry: the next print tries again, so
    // making the directory since lets it succeed, the dropped print
    // is gone, and `ERRNO` from the failure stands through the
    // successful print. A new failure reports its own cause.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "retry/o.txt"; print ERRNO; system("mkdir retry"); print "y" > "retry/o.txt"; print ERRNO; print close("retry/o.txt")}'; cat retry/o.txt"#,
        "No such file or directory\nNo such file or directory\n0\ny\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "no-dir/o.txt"; print ERRNO, PROCINFO["errno"]; print "x" > "in.txt/o.txt"; print ERRNO, PROCINFO["errno"]}'"#,
        "No such file or directory 2\nNot a directory 20\n",
        "",
    );
    // `/dev/fd/1` and `/dev/fd/2` are standard-stream entries under
    // those names: stdout interleaving keeps printed order,
    // stderr writes through ahead of buffered stdout when the
    // streams merge, and `close` and `fflush` name them as
    // written. With no entry they were
    // never opened.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "a"; print "b" > "/dev/fd/1"; print "c"; print fflush("/dev/fd/1"); print close("/dev/fd/1"); print "d"}'"#,
        "a\nb\nc\n0\n0\nd\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "a"; print "b" > "/dev/fd/2"; print "c"; print fflush("/dev/fd/2"); print close("/dev/fd/2"); print "d"}' 2>&1"#,
        "b\na\nc\n0\n0\nd\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print close("/dev/fd/1"), ERRNO; print close("/dev/fd/2"), ERRNO; print fflush("/dev/fd/1"); print fflush("/dev/fd/2")}'"#,
        "-1 close of redirection that was never opened\n-1 close of redirection that was never opened\n-1\n-1\n",
        "awk: cmd. line:1: warning: fflush: `/dev/fd/1' is not an open file, pipe or co-process\nawk: cmd. line:1: warning: fflush: `/dev/fd/2' is not an open file, pipe or co-process\n",
    );
    // Nothing is flushed before a `getline` command: buffered plain
    // output printed before it comes after the command's own, a
    // redirection the command reads is still empty, and a
    // standard-error entry, writing through, is already out.
    awk_case_exact(&d, r#"awk 'BEGIN{print "a"; "echo cmd >&2" | getline v; print "b"}' 2>&1"#, "cmd\na\nb\n", "");
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "a" > "seen.txt"; "cat seen.txt" | getline v; print "[" v "]"; print "b" > "seen.txt"; close("seen.txt")}'; cat seen.txt"#,
        "[]\na\nb\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "a" > "/dev/stderr"; "echo cmd >&2" | getline v; print "b" > "/dev/stderr"}' 2>&1"#,
        "a\ncmd\nb\n",
        "",
    );
    // A `getline` that cannot open its file is -1 with `ERRNO` and
    // `PROCINFO["errno"]` set, and tries again next time.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print getline v < "nope.txt", ERRNO, PROCINFO["errno"]; print getline v < "nope.txt", ERRNO}'"#,
        "-1 No such file or directory 2\n-1 No such file or directory\n",
        "",
    );
    std::fs::create_dir_all(d.join("subdir")).unwrap();
    awk_case_exact(&d, r#"awk 'BEGIN{print getline v < "subdir", ERRNO, PROCINFO["errno"]}'"#, "-1 Is a directory 21\n", "");
}

/// A file and a pipe with the same name are separate redirections
/// (#17), as are an input file and an input pipe, and an output and
/// an input: identity is (name, direction, pipe-or-file), `>` and
/// `>>` sharing the file side. `close` and `fflush` by name alone
/// take the most recently opened entry of that name, whatever its
/// kind, and reusing an older entry does not move it. Expected
/// answers are gawk 5.2.1's; the shell's own words for a command it
/// cannot run are lajush's. Unix only, as the cases lean on POSIX
/// statuses (126/127) and device names.
#[cfg(unix)]
#[test]
fn awk_same_name_file_and_pipe_coexist() {
    let d = fresh_dir("awk_same_name");
    // File first, then pipe: the first `close` is the pipe's (its
    // status 3, its output), the second the file's.
    awk_case_exact(
        &d,
        r#"rm -f 'cat; exit 3'; awk 'BEGIN{n="cat; exit 3"; print "x" > n; print "y" | n; print close(n); print close(n); print close(n)}'; cat 'cat; exit 3'"#,
        "y\n3\n0\n-1\nx\n",
        "",
    );
    // Pipe first, then file: the closes swap, the answers do not.
    // The pipe writes to a file here: its output to standard
    // output would race the first close's print, as a running
    // command's output may, unbuffered pipe output included.
    awk_case_exact(
        &d,
        r#"rm -f 'cat > pipe-out.txt; exit 3' pipe-out.txt; awk 'BEGIN{n="cat > pipe-out.txt; exit 3"; print "y" | n; print "x" > n; print close(n); print close(n); print close(n)}'; cat 'cat > pipe-out.txt; exit 3' pipe-out.txt"#,
        "0\n3\n-1\nx\ny\n",
        "",
    );
    // Reusing both older entries moves neither: the pipe, opened
    // second, still closes first.
    awk_case_exact(
        &d,
        r#"rm -f 'cat; exit 3'; awk 'BEGIN{n="cat; exit 3"; print "x" > n; print "y" | n; print "x2" > n; print "y2" | n; print close(n); print close(n)}'; cat 'cat; exit 3'"#,
        "y\ny2\n3\n0\nx\nx2\n",
        "",
    );
    // Append is the file side: `>>` before and after the pipe is
    // one file entry, closed after the pipe.
    awk_case_exact(
        &d,
        r#"rm -f 'cat; exit 3'; awk 'BEGIN{n="cat; exit 3"; print "a" >> n; print "y" | n; print "b" >> n; print close(n); print close(n)}'; cat 'cat; exit 3'"#,
        "y\n3\n0\na\nb\n",
        "",
    );
    // Closing the pipe and reopening it puts the new pipe on top;
    // printing to the still-open file does not move the file.
    // The pipe writes to a file, as above, so its output cannot
    // race the close prints.
    awk_case_exact(
        &d,
        r#"rm -f 'cat >> pipe-out.txt; exit 3' pipe-out.txt; awk 'BEGIN{n="cat >> pipe-out.txt; exit 3"; print "x" > n; print "y1" | n; print close(n); print "y2" | n; print "x2" > n; print close(n); print close(n)}'; cat 'cat >> pipe-out.txt; exit 3' pipe-out.txt"#,
        "3\n3\n0\nx\nx2\ny1\ny2\n",
        "",
    );
    // Finalisation runs and flushes both, in either opening order.
    awk_case_exact(
        &d,
        r#"rm -f 'cat; exit 3'; awk 'BEGIN{n="cat; exit 3"; print "x" > n; print "y" | n}'; cat 'cat; exit 3'"#,
        "y\nx\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"rm -f 'cat; exit 3'; awk 'BEGIN{n="cat; exit 3"; print "y" | n; print "x" > n}'; cat 'cat; exit 3'"#,
        "y\nx\n",
        "",
    );
    // The standard names are the file side: a pipe of the same
    // name is a command the shell cannot run (126, or 127 for
    // `-`), and the entry closes with 0, in LIFO order.
    awk_case(
        &d,
        r#"awk 'BEGIN{print "a" > "/dev/stdout"; printf "" | "/dev/stdout"; print close("/dev/stdout"); print close("/dev/stdout"); print close("/dev/stdout")}'"#,
        "a\n126\n0\n-1\n",
        &["Permission denied"],
    );
    awk_case(
        &d,
        r#"awk 'BEGIN{printf "" | "/dev/stdout"; print "a" > "/dev/stdout"; print close("/dev/stdout"); print close("/dev/stdout")}'"#,
        "a\n0\n126\n",
        &["Permission denied"],
    );
    awk_case(
        &d,
        r#"awk 'BEGIN{print "a" > "-"; printf "" | "-"; print close("-"); print close("-")}'"#,
        "a\n127\n0\n",
        &["command not found"],
    );
    awk_case(
        &d,
        r#"awk 'BEGIN{print "a" > "/dev/stderr"; printf "" | "/dev/stderr"; print close("/dev/stderr"); print close("/dev/stderr")}'"#,
        "126\n0\n",
        &["a\n", "Permission denied"],
    );
    // An input file and an input pipe of one name coexist, both
    // orders, each reading its own source.
    awk_case_exact(
        &d,
        r#"printf 'fileline\n' > 'echo cmdline'; awk 'BEGIN{n="echo cmdline"; print (getline a < n), a; print (n | getline b), b; print close(n); print close(n); print close(n)}'"#,
        "1 fileline\n1 cmdline\n0\n0\n-1\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"printf 'fileline\n' > 'echo cmdline'; awk 'BEGIN{n="echo cmdline"; print (n | getline b), b; print (getline a < n), a; print close(n); print close(n)}'"#,
        "1 cmdline\n1 fileline\n0\n0\n",
        "",
    );
    // An input opened after an output pipe shadows it for
    // `fflush` and `close`, even at EOF: EOF is not a close.
    awk_case_exact(
        &d,
        r#"printf 'in\n' > 'cat > pipe-out.txt; exit 3'; rm -f pipe-out.txt; awk 'BEGIN{n="cat > pipe-out.txt; exit 3"; print "y" | n; getline a < n; print getline a < n; print fflush(n); print close(n); print close(n)}'; cat pipe-out.txt"#,
        "0\n-1\n0\n3\ny\n",
        "awk: cmd. line:1: warning: fflush: cannot flush: file `cat > pipe-out.txt; exit 3' opened for reading, not writing\n",
    );
    // A file that cannot be opened leaves no entry behind to
    // shadow the pipe of the same name.
    std::fs::create_dir_all(d.join("exit 3")).unwrap();
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; n="exit 3"; printf "" | n; print "x" > n; print ERRNO; print close(n); print close(n)}'"#,
        "Is a directory\n3\n-1\n",
        "",
    );
    // `getline < "-"` is an input entry of that name, apart from
    // an output entry and from `/dev/stdin`: `fflush` and `close`
    // take whichever was opened last.
    awk_case_exact(
        &d,
        r#"printf 'l1\n' | awk 'BEGIN{print "out" > "-"; getline a < "-"; print a; print fflush("-"); print close("-"); print close("-")}'"#,
        "out\nl1\n-1\n0\n0\n",
        "awk: cmd. line:1: warning: fflush: cannot flush: file `-' opened for reading, not writing\n",
    );
    awk_case_exact(
        &d,
        r#"printf 'l1\n' | awk 'BEGIN{getline a < "-"; print a; print "out" > "-"; print fflush("-"); print close("-"); print close("-")}'"#,
        "l1\nout\n0\n0\n0\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"printf 'l1\nl2\n' | awk 'BEGIN{getline a < "-"; getline b < "/dev/stdin"; print a; print close("/dev/stdin"); print close("-"); print close("-")}'"#,
        "l1\n0\n0\n-1\n",
        "",
    );
    // `fflush` takes the newest entry too, and a failed `fflush`
    // neither pops it nor falls back to the older one: the second
    // `fflush` meets the standing indicator and returns 0, and the
    // closes still come file-then-pipe. Guarded on `/dev/full`
    // existing, not on Unix alone.
    if Path::new("/dev/full").exists() {
        awk_case(
            &d,
            r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; printf "" | "/dev/full"; print "x" > "/dev/full"; print fflush("/dev/full"); print fflush("/dev/full"); print close("/dev/full"); print close("/dev/full")}'"#,
            "-1\n0\n0\n126\n",
            &["Permission denied"],
        );
        // File first: opening the pipe flushes the file (the
        // warning, `ERRNO` set), then `fflush` is the pipe's 0 and
        // `ERRNO` stands; the closes come pipe-then-file.
        awk_case(
            &d,
            r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; printf "" | "/dev/full"; print fflush("/dev/full"), ERRNO; print close("/dev/full"); print close("/dev/full")}'"#,
            "0 No space left on device\n126\n0\n",
            &["file flush of `/dev/full' failed", "Permission denied"],
        );
    }
}

/// An output pipe streams (#15): the command starts when the pipe
/// opens, prints write through unbuffered as gawk's `RED_NOBUF`
/// has it, `fflush` (named, of everything, and before `system()`)
/// reports write errors, and `close` gives the command EOF, waits
/// for it and returns its status, the write error and the status
/// kept apart. A reader that exits early is a fatal `Broken pipe`
/// in the print, or `-1` and `ERRNO` under `NONFATAL` with the
/// close still returning the command's status. Expected answers
/// are gawk 5.2.1's. Unix only for the exact wording and file
/// side effects; the portable core below runs
/// everywhere.
#[cfg(unix)]
#[test]
fn awk_pipe_output_streams_and_reports_broken_pipe() {
    let d = fresh_dir("awk_pipe_stream");
    // The reproducer: fatal during the print, marker never runs.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{for(i=0;i<20000;i++) print i | "head -c 10"; print "close=" close("head -c 10"); print "marker"}'; echo rc=$?"#,
        "0\n1\n2\n3\n4\nrc=2\n",
        "awk: cmd. line:1: fatal: print to \"head -c 10\" failed: Broken pipe\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{for(i=0;i<20000;i++) printf "%d\n", i | "head -c 10"; print "marker"}'; echo rc=$?"#,
        "0\n1\n2\n3\n4\nrc=2\n",
        "awk: cmd. line:1: fatal: printf to \"head -c 10\" failed: Broken pipe\n",
    );
    // Under `NONFATAL` the flush reports the error and the close
    // still returns the command's own status, `ERRNO` cleared.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; for(i=0;i<20000;i++) print i | "head -c 10"; print "fflush=" fflush("head -c 10"), "ERRNO=" ERRNO; print "close=" close("head -c 10"), "ERRNO2=" ERRNO; print "marker"}'"#,
        "0\n1\n2\n3\n4\nfflush=-1 ERRNO=Broken pipe\nclose=0 ERRNO2=\nmarker\n",
        "",
    );
    // `fflush()` flushes pipes too, wording the failure a pipe
    // flush; a standing indicator with nothing buffered is left
    // for finalisation, which is fatal once the policy is gone.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; for(i=0;i<20000;i++) print i | "head -c 10"; print "ffall=" fflush(), ERRNO; print "close=" close("head -c 10"), ERRNO}'"#,
        "0\n1\n2\n3\n4\nffall=-1 Broken pipe\nclose=0 \n",
        "awk: cmd. line:1: warning: pipe flush of `head -c 10' failed: Broken pipe\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; for(i=0;i<20000;i++) print i | "head -c 10"; print "ff=" fflush("head -c 10"), ERRNO; delete PROCINFO["NONFATAL"]; print "ffall=" fflush(); print "marker"}'; echo rc=$?"#,
        "0\n1\n2\n3\n4\nff=-1 Broken pipe\nffall=0\nmarker\nrc=2\n",
        "awk: fatal: flush to \"head -c 10\" failed: reason unknown\n",
    );
    // Closing with the policy gone and nothing buffered is fatal
    // `reason unknown`; closing with bytes still buffered meets
    // the real error, nonfatally or not.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; for(i=0;i<20000;i++) print i | "head -c 10"; print "ff=" fflush("head -c 10"), ERRNO; delete PROCINFO["NONFATAL"]; print "close=" close("head -c 10"); print "marker"}'; echo rc=$?"#,
        "0\n1\n2\n3\n4\nff=-1 Broken pipe\nrc=2\n",
        "awk: cmd. line:1: fatal: flush to \"head -c 10\" failed: reason unknown\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; for(i=0;i<20000;i++) print i | "head -c 10"; print "close=" close("head -c 10"), ERRNO}'"#,
        "0\n1\n2\n3\n4\nclose=0 Broken pipe\n",
        "",
    );
    // The command runs from the first print: its side effect is
    // there before the close, and a named flush, `fflush()` and
    // `system()` each make the data itself available. The poll
    // only allows the command its scheduling; the close is still
    // after the data is seen.
    awk_case_exact(
        &d,
        r#"rm -f side.txt; awk 'BEGIN{print "x" | "cat > side.txt"; system("i=0; while [ $i -lt 50 ] && [ ! -f side.txt ]; do i=$((i+1)); sleep 0.1; done; ls side.txt"); print "close=" close("cat > side.txt")}'; cat side.txt"#,
        "side.txt\nclose=0\nx\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"rm -f side.txt; awk 'BEGIN{print "hello" | "cat > side.txt"; print "ff=" fflush("cat > side.txt"); system("i=0; while [ $i -lt 50 ] && ! grep -q hello side.txt 2>/dev/null; do i=$((i+1)); sleep 0.1; done; cat side.txt"); close("cat > side.txt")}'"#,
        "ff=0\nhello\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"rm -f side.txt; awk 'BEGIN{print "x" | "cat > side.txt"; print "ff=" fflush(); system("i=0; while [ $i -lt 50 ] && ! grep -q x side.txt 2>/dev/null; do i=$((i+1)); sleep 0.1; done; cat side.txt"); print "close=" close("cat > side.txt")}'"#,
        "ff=0\nx\nclose=0\n",
        "",
    );
    // The child's status is its own channel, an EOF-waiting child
    // closes without deadlock, several pipes stay open together,
    // and a closed pipe reopens as a new command.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" | "cat >/dev/null; exit 7"; print "close=" close("cat >/dev/null; exit 7")}'"#,
        "close=7\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"rm -f eof.txt; awk 'BEGIN{print "x" | "cat > eof.txt"; print "close=" close("cat > eof.txt")}'; cat eof.txt"#,
        "close=0\nx\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"rm -f m1.txt m2.txt; awk 'BEGIN{print "a" | "cat > m1.txt"; print "b" | "cat > m2.txt"; print close("cat > m1.txt"), close("cat > m2.txt")}'; cat m1.txt m2.txt"#,
        "0 0\na\nb\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"rm -f r.txt; awk 'BEGIN{print "a" | "cat > r.txt"; close("cat > r.txt"); print "b" | "cat > r.txt"; close("cat > r.txt")}'; cat r.txt"#,
        "b\n",
        "",
    );
    // Implicit finish flushes, gives EOF and waits, status ignored.
    awk_case_exact(&d, r#"rm -f fin.txt; awk 'BEGIN{print "x" | "cat > fin.txt"}'; cat fin.txt"#, "x\n", "");
    // Pipe output is unbuffered, as gawk's `RED_NOBUF` has it: the
    // data is with the command before any flush, `system()` or
    // close, so a small print to a command that exits at once is
    // already in the pipe when it goes and the close returns its
    // status instead of meeting a buffered flush's broken pipe.
    awk_case_exact(
        &d,
        r#": > vis.txt; awk 'BEGIN{printf "hello" | "cat > vis.txt"; for(i=0;i<3000000;i++); n=(getline line < "vis.txt"); print "n=" n, "line=" line; close("cat > vis.txt")}'"#,
        "n=1 line=hello\n",
        "",
    );
    awk_case_exact(&d, r#"awk 'BEGIN{printf "" | "exit 3"; print "close=" close("exit 3")}'"#, "close=3\n", "");
}

/// The portable core of #15, Windows included: a reader that exits
/// early makes the print fatal with `Broken pipe` normalised, and
/// under `NONFATAL` the named flush is `-1` with `ERRNO` set while
/// the close returns the command's status.
#[test]
fn awk_pipe_broken_pipe_is_reported_everywhere() {
    let d = fresh_dir("awk_pipe_broken");
    let o = lajush_in(&d, &["run", r#"awk 'BEGIN{for(i=0;i<20000;i++) print i | "head -c 10"; print "marker"}'; echo rc=$?"#]);
    assert_eq!(o.code, Some(0), "stdout: {:?}\nstderr: {:?}", o.stdout, o.stderr);
    assert_eq!(o.stdout, "0\n1\n2\n3\n4\nrc=2\n", "stderr: {:?}", o.stderr);
    assert!(o.stderr.contains("fatal: print to \"head -c 10\" failed: Broken pipe"), "stderr: {:?}", o.stderr);
    let o = lajush_in(
        &d,
        &[
            "run",
            r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; for(i=0;i<20000;i++) print i | "head -c 10"; print "fflush=" fflush("head -c 10"), "ERRNO=" ERRNO; print "close=" close("head -c 10"); print "marker"}'"#,
        ],
    );
    assert_eq!(o.code, Some(0), "stdout: {:?}\nstderr: {:?}", o.stdout, o.stderr);
    assert_eq!(o.stdout, "0\n1\n2\n3\n4\nfflush=-1 ERRNO=Broken pipe\nclose=0\nmarker\n", "stderr: {:?}", o.stderr);
    assert_eq!(o.stderr, "");
}

/// A redirected print that cannot be flushed to `/dev/full` is fatal
/// however the flush is reached. Opening a pipe flushes everything
/// already open first, so a pipe behind a fatal flush is never
/// created; closing a pipe flushes no file again. Finalisation's
/// fatal has no program location; a fatal in the program does.
/// Expected answers are gawk 5.2.1's, apart from the buffer
/// boundary.
#[cfg(unix)]
#[test]
fn awk_dev_full_flush_failures_are_fatal() {
    let d = fresh_dir("awk_dev_full");
    let flush = "awk: fatal: flush to \"/dev/full\" failed: No space left on device\n";
    let located_flush = "awk: cmd. line:1: fatal: flush to \"/dev/full\" failed: No space left on device\n";
    let located_file_flush = "awk: cmd. line:1: fatal: file flush of `/dev/full' failed: No space left on device\n";
    awk_case_exact(&d, r#"awk 'BEGIN{print "x" > "/dev/full"}'; echo rc=$?"#, "rc=2\n", flush);
    awk_case_exact(&d, r#"awk 'BEGIN{exit} END{print "x" > "/dev/full"}'; echo rc=$?"#, "rc=2\n", flush);
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/full"; close("/dev/full"); print "after"} END{print "end"}'; echo rc=$?"#,
        "rc=2\n",
        located_flush,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/full"; print fflush("/dev/full"); print "after"} END{print "end"}'; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: fflush: cannot flush file `/dev/full': No space left on device\n",
    );
    awk_case_exact(&d, r#"awk 'BEGIN{print "x" > "/dev/full"; print fflush()}'; echo rc=$?"#, "rc=2\n", located_file_flush);
    awk_case_exact(&d, r#"awk 'BEGIN{print "x" > "/dev/full"; print fflush("")}'; echo rc=$?"#, "rc=2\n", located_file_flush);
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/full"; print system("echo ran"); print "after"}'; echo rc=$?"#,
        "rc=2\n",
        located_file_flush,
    );
    awk_case_exact(&d, r#"awk 'BEGIN{print "x" >> "/dev/full"}'; echo rc=$?"#, "rc=2\n", flush);
    awk_case_exact(&d, r#"awk 'BEGIN{printf "x\n" > "/dev/full"}'; echo rc=$?"#, "rc=2\n", flush);
    // A fatal finalisation replaces an explicit exit code.
    awk_case_exact(&d, r#"awk 'BEGIN{print "x" > "/dev/full"; exit 42}'; echo rc=$?"#, "rc=2\n", flush);
    awk_case_exact(&d, r#"awk 'BEGIN{exit 42} END{print "x" > "/dev/full"}'; echo rc=$?"#, "rc=2\n", flush);
    // Good files either side of the bad one are complete.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "a" > "good1.txt"; print "x" > "/dev/full"; print "b" > "good2.txt"}'; echo rc=$?; cat good1.txt good2.txt"#,
        "rc=2\na\nb\n",
        flush,
    );
    // Flushing a standard stream does not flush the redirection.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/full"; print fflush("/dev/stdout"); print fflush("/dev/stderr"); print "marker"}'; echo rc=$?"#,
        "0\n0\nmarker\nrc=2\n",
        flush,
    );
    // A `getline` command does not flush it either: the command runs
    // and its output is read before the fatal at the end.
    awk_case_exact(&d, r#"awk 'BEGIN{print "x" > "/dev/full"; "echo hi" | getline v; print v}'; echo rc=$?"#, "hi\nrc=2\n", flush);
    // Opening a pipe flushes everything already open. A bad file
    // opened after the pipe does not stop it, and closing the pipe
    // flushes no file again: the pipe runs, the program carries on,
    // and the fatal waits for the end, worded `flush to`.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-after.txt"; print "x" > "/dev/full"; print close("cat > pipe-after.txt"); print "after"}'; echo rc=$?; cat pipe-after.txt"#,
        "0\nafter\nrc=2\ny\n",
        flush,
    );
    // A good file opened after the pipe is not flushed before it
    // runs; one opened before it is flushed as the pipe opens, so
    // the pipe's command already sees it. The late command waits
    // for the file to exist before reading it: without the wait it
    // can run before the next statement creates the file at all
    // and report `No such file or directory`, a scheduling race
    // gawk has too. With it, the read still happens while `close`
    // waits and the buffered `a` cannot have been flushed yet.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "while [ ! -f good-late.txt ]; do sleep 0.01; done; cat good-late.txt > pipe-seen.txt; cat > /dev/null"; print "a" > "good-late.txt"; close("while [ ! -f good-late.txt ]; do sleep 0.01; done; cat good-late.txt > pipe-seen.txt; cat > /dev/null"); print "after"}'; echo rc=$?; cat pipe-seen.txt; echo ---; cat good-late.txt"#,
        "after\nrc=0\n---\na\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "a" > "good-early.txt"; print "y" | "cat good-early.txt > pipe-seen2.txt; cat > /dev/null"; close("cat good-early.txt > pipe-seen2.txt; cat > /dev/null"); print "after"}'; echo rc=$?; cat pipe-seen2.txt"#,
        "after\nrc=0\na\n",
        "",
    );
    // A bad file already open when a pipe would open: the pipe-open
    // flush is fatal, located and worded `file flush of`, the pipe
    // is never created or run, and no later statement runs. Good
    // output opened before it still flushes.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "a" > "good-before.txt"; print "x" > "/dev/full"; print "y" | "cat > pipe1.txt"; print "b" > "good-after.txt"; print "after"}'; echo rc=$?; cat good-before.txt; cat good-after.txt pipe1.txt 2>/dev/null; echo done"#,
        "rc=2\na\ndone\n",
        located_file_flush,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/full"; print "y" | "cat > pipe-finish.txt"; print "a" > "good-finish.txt"}'; echo rc=$?; cat good-finish.txt pipe-finish.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        located_file_flush,
    );
    // The same however the fatal would have been reached later:
    // it is the pipe-open flush that stops the program, so the
    // `system`, `fflush` and `close` after it never run.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/full"; print "y" | "cat > pipe-system.txt"; print system("echo ran"); print "after"}'; echo rc=$?; cat pipe-system.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        located_file_flush,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/full"; print "y" | "cat > pipe-fflush.txt"; print fflush("/dev/full"); print "after"}'; echo rc=$?; cat pipe-fflush.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        located_file_flush,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/full"; print "y" | "cat > pipe-close.txt"; close("/dev/full"); print "after"}'; echo rc=$?; cat pipe-close.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        located_file_flush,
    );
    // A pipe before the bad file, left open to the end: it runs,
    // the bad file is `flush to` without a location, and good
    // output either side is complete.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-finish2.txt"; print "x" > "/dev/full"; print "a" > "good-finish2.txt"}'; echo rc=$?; cat pipe-finish2.txt good-finish2.txt"#,
        "rc=2\ny\na\n",
        flush,
    );
    // A fatal in the program with the pipe opened first: cleanup
    // runs the pipe and the original located message stands.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-system2.txt"; print "x" > "/dev/full"; print system("echo ran"); print "after"}'; echo rc=$?; cat pipe-system2.txt"#,
        "rc=2\ny\n",
        located_file_flush,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-fflush2.txt"; print "x" > "/dev/full"; print fflush("/dev/full"); print "after"}'; echo rc=$?; cat pipe-fflush2.txt"#,
        "rc=2\ny\n",
        "awk: cmd. line:1: fatal: fflush: cannot flush file `/dev/full': No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-close2.txt"; print "x" > "/dev/full"; close("/dev/full"); print "after"}'; echo rc=$?; cat pipe-close2.txt"#,
        "rc=2\ny\n",
        located_flush,
    );
    // Printing again to a pipe already open flushes nothing: a bad
    // file opened since does not stop the second print, the close,
    // or the statements after it.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-close-again.txt"; print "x" > "/dev/full"; print "z" | "cat > pipe-close-again.txt"; print "after"; print close("cat > pipe-close-again.txt"); print "done"}'; echo rc=$?; cat pipe-close-again.txt"#,
        "after\n0\ndone\nrc=2\ny\nz\n",
        flush,
    );
    awk_case_exact(&d, r#"awk 'BEGIN{print "a"; print "y" | "cat"; print "b"}'"#, "a\ny\nb\n", "");
    awk_case_exact(&d, r#"awk 'BEGIN{print "y" | "cat"; print "b"}'"#, "y\nb\n", "");
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-close-b.txt"; print "b"; print close("cat > pipe-close-b.txt"); print "c"}'; cat pipe-close-b.txt"#,
        "b\n0\nc\ny\n",
        "",
    );
    awk_case_exact(&d, r#"awk 'BEGIN{print "a" | "cat"; print "b" | "sed s/b/B/"}'"#, "a\nB\n", "");
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-stdout-x.txt"; print "x" > "/dev/stdout"}'; cat pipe-stdout-x.txt"#,
        "x\ny\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-stdout-z.txt"; printf "" > "/dev/stdout"; print "z"}'; cat pipe-stdout-z.txt"#,
        "z\ny\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "-"; print "y" | "cat > pipe-dash-z.txt"; printf "" > "/dev/stdout"; print "z"}'; cat pipe-dash-z.txt"#,
        "x\nz\ny\n",
        "",
    );
    awk_case_exact(&d, r#"awk 'BEGIN{printf "" > "/dev/stdout"; print "y" | "cat"; print "z"}'"#, "y\nz\n", "");
    // The pipe-open flush words plain output and a standard-output
    // entry as standard output, not as a file flush, and the pipe
    // is never created.
    let located_stdout_flush = "awk: cmd. line:1: fatal: fflush: cannot flush standard output: No space left on device\n";
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "y" | "cat > pipe-plain.txt"; print "after"}' >/dev/full; echo rc=$?; cat pipe-plain.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        located_stdout_flush,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print "y" | "cat > pipe-entry2.txt"; print "after"}' >/dev/full; echo rc=$?; cat pipe-entry2.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        located_stdout_flush,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "-"; print "y" | "cat > pipe-dash.txt"; print "after"}' >/dev/full; echo rc=$?; cat pipe-dash.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        located_stdout_flush,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/fd/1"; print "y" | "cat > pipe-fd1.txt"; print "after"}' >/dev/full; echo rc=$?; cat pipe-fd1.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        located_stdout_flush,
    );
    // A bad file opened before a pipe but only written after it:
    // the pipe-open flush had nothing to fail, so at the end the
    // pipe still runs and the file is `flush to`, not `file flush
    // of`, with no pipe held back.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{printf "" > "/dev/full"; print "y" | "cat > pipe-early.txt"; print "x" > "/dev/full"; print "after"}'; echo rc=$?; cat pipe-early.txt"#,
        "after\nrc=2\ny\n",
        flush,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-late.txt"; print "after"; print "x" > "/dev/full"}'; echo rc=$?; cat pipe-late.txt"#,
        "after\nrc=2\ny\n",
        flush,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{printf "" > "/dev/full"; print "y" | "cat > pipe-order.txt"; print "after"; printf "%70000s", "" > "/dev/full"}'; echo rc=$?; cat pipe-order.txt"#,
        "after\nrc=2\ny\n",
        "awk: cmd. line:1: fatal: printf to \"/dev/full\" failed: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y1" | "cat > pipe-two-1.txt"; printf "" > "/dev/full"; print "y2" | "sed s/y/Y/ > pipe-two-2.txt"; print "x" > "/dev/full"; print "after"}'; echo rc=$?; cat pipe-two-1.txt pipe-two-2.txt"#,
        "after\nrc=2\ny1\nY2\n",
        flush,
    );
}

/// Byte totals around the 64 KiB buffer, written to `/dev/full` in
/// one `printf` and in many small prints: up to 65535 bytes are held
/// and fail at the final flush, 65536 or more go straight through
/// and fail in the `printf` itself. None of them is silently
/// dropped. This boundary is ours, not gawk's: gawk's stdio buffers
/// 4 KiB and would fail far earlier, and a multi-argument `print`
/// there is several writes where ours is one chunk. Keeping 64 KiB
/// and one chunk is the F23 performance decision; the error is
/// still reported, with gawk's wording, only its timing and the
/// output's visibility deviate. The sizes below therefore pin our
/// buffer (8191..65537 and cumulative crossings), never gawk's
/// 4095/4096.
#[cfg(unix)]
#[test]
fn awk_dev_full_boundaries_are_not_dropped() {
    let d = fresh_dir("awk_dev_full_bounds");
    let flush = "awk: fatal: flush to \"/dev/full\" failed: No space left on device\n";
    let printf_failed = "awk: cmd. line:1: fatal: printf to \"/dev/full\" failed: No space left on device\n";
    for size in [8191, 8192, 8193, 65535] {
        awk_case_exact(&d, &format!(r#"awk 'BEGIN{{printf "%{size}s", "" > "/dev/full"}}'; echo rc=$?"#), "rc=2\n", flush);
    }
    for size in [65536, 65537] {
        awk_case_exact(&d, &format!(r#"awk 'BEGIN{{printf "%{size}s", "" > "/dev/full"}}'; echo rc=$?"#), "rc=2\n", printf_failed);
    }
    // Cumulative prints crossing our buffer: a `printf` that
    // crosses it is worded as `printf`, a `print` as `print`, both
    // with a colon. Under gawk's 4 KiB stdio buffer every one of
    // these would already have failed in an earlier statement.
    awk_case_exact(&d, r#"awk 'BEGIN{printf "%8192s", "" > "/dev/full"; print "x" > "/dev/full"}'; echo rc=$?"#, "rc=2\n", flush);
    awk_case_exact(&d, r#"awk 'BEGIN{for (i = 0; i < 9; i++) printf "%8192s", "" > "/dev/full"}'; echo rc=$?"#, "rc=2\n", printf_failed);
    awk_case_exact(&d, r#"awk 'BEGIN{for (i = 0; i < 32768; i++) print "x" > "/dev/full"}'; echo rc=$?"#, "rc=2\n", flush);
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{for (i = 0; i < 40000; i++) print "x" > "/dev/full"}'; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: print to \"/dev/full\" failed: No space left on device\n",
    );
}

/// `PROCINFO["NONFATAL"]` on `/dev/full`: existence, not truthiness,
/// read when the error happens, per file through the current
/// `SUBSEP`. Expected answers are gawk 5.2.1's.
#[cfg(unix)]
#[test]
fn awk_nonfatal_dev_full() {
    let d = fresh_dir("awk_nonfatal_full");
    let warning = "awk: cmd. line:1: warning: file flush of `/dev/full' failed: No space left on device\n";
    awk_case_exact(&d, r#"awk 'BEGIN{PROCINFO["NONFATAL"]=0; print "x" > "/dev/full"}'; echo rc=$?"#, "rc=0\n", "");
    awk_case_exact(&d, r#"awk 'BEGIN{PROCINFO["/dev/full","NONFATAL"]=""; print "x" > "/dev/full"}'; echo rc=$?"#, "rc=0\n", "");
    awk_case_exact(&d, r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; exit 42}'; echo rc=$?"#, "rc=42\n", "");
    // Set after the file was opened, it governs the close; deleted
    // after it was opened, the close is fatal again.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/full"; PROCINFO["NONFATAL"]=1; print close("/dev/full"), ERRNO, PROCINFO["errno"]}'; echo rc=$?"#,
        "0 No space left on device 28\nrc=0\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; delete PROCINFO["NONFATAL"]; print close("/dev/full")}'; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: flush to \"/dev/full\" failed: No space left on device\n",
    );
    // The per-file key is joined with the `SUBSEP` of the moment.
    awk_case_exact(&d, r#"awk 'BEGIN{SUBSEP=":"; PROCINFO["/dev/full:NONFATAL"]=1; print "x" > "/dev/full"}'; echo rc=$?"#, "rc=0\n", "");
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/full","NONFATAL"]=1; print "x" > "/dev/full"; SUBSEP=":"; print close("/dev/full")}'; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: flush to \"/dev/full\" failed: No space left on device\n",
    );
    // A failed nonfatal `fflush` discards the buffer: a second
    // `fflush` succeeds with `ERRNO` standing, and the close after
    // it succeeds and clears `ERRNO`.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; print fflush("/dev/full"), ERRNO, PROCINFO["errno"]; print fflush("/dev/full"), ERRNO; print close("/dev/full"), "[" ERRNO "]", PROCINFO["errno"]}'; echo rc=$?"#,
        "-1 No space left on device 28\n0 No space left on device\n0 [] 0\nrc=0\n",
        "",
    );
    // Many small prints crossing the buffer: the crossing print's
    // error is discarded with the buffer, the prints after it
    // succeed and clear `ERRNO`, and what is left buffered fails
    // the `fflush` and is discarded for the close.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; for (i = 0; i < 40000; i++) print "x" > "/dev/full"; print "[" ERRNO "]"; print fflush("/dev/full"), ERRNO; print close("/dev/full"), "[" ERRNO "]", PROCINFO["errno"]}'; echo rc=$?"#,
        "[]\n-1 No space left on device\n0 [] 0\nrc=0\n",
        "",
    );
    // A large write failing nonfatally, then a print that succeeds:
    // `ERRNO` clears, and the buffered print fails the close
    // nonfatally in its turn.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; printf "%70000s", "" > "/dev/full"; print ERRNO; print "x" > "/dev/full"; print "[" ERRNO "]"; print close("/dev/full"), ERRNO}'; echo rc=$?"#,
        "No space left on device\n[]\n0 No space left on device\nrc=0\n",
        "",
    );
    // Flushing everything, `system()` and opening a pipe warn, set
    // `ERRNO`, and carry on; closing that pipe flushes no file
    // again, so it adds no second warning.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; print fflush(), ERRNO}'; echo rc=$?"#,
        "-1 No space left on device\nrc=0\n",
        warning,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; print system("echo ran"), ERRNO}'; echo rc=$?"#,
        "ran\n0 No space left on device\nrc=0\n",
        warning,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; print "y" | "cat > pipe2.txt"; print close("cat > pipe2.txt"), ERRNO}'; echo rc=$?; cat pipe2.txt"#,
        "0 No space left on device\nrc=0\ny\n",
        warning,
    );
    // A print that succeeds after a discarded nonfatal flush error
    // clears `ERRNO`, as after a discarded write error.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; print fflush("/dev/full"), ERRNO; print "y" > "/dev/full"; print "[" ERRNO "]"; print close("/dev/full"), ERRNO}'; echo rc=$?"#,
        "-1 No space left on device\n[]\n0 No space left on device\nrc=0\n",
        "",
    );
    // Opened after the pipe, the bad file is not flushed when the
    // pipe closes: no warning, and finalisation is silent.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "y" | "cat > pipe-nonfatal-after.txt"; print "x" > "/dev/full"; print close("cat > pipe-nonfatal-after.txt"), "[" ERRNO "]"; print "after"}'; echo rc=$?; cat pipe-nonfatal-after.txt"#,
        "0 []\nafter\nrc=0\ny\n",
        "",
    );
    // The buffer is discarded but the indicator stands: deleting
    // the policy after a nonfatal failure makes the next print and
    // printf fatal located, an explicit close fatal located, and
    // finalisation fatal unlocated, all `reason unknown`.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; print fflush("/dev/full") > "status.txt"; delete PROCINFO["NONFATAL"]; print "y" > "/dev/full"; print "after"}'; echo rc=$?; cat status.txt"#,
        "rc=2\n-1\n",
        "awk: cmd. line:1: fatal: print to \"/dev/full\" failed: reason unknown\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; printf "%70000s", "" > "/dev/full"; delete PROCINFO["NONFATAL"]; printf "y\n" > "/dev/full"; print "after"}'; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: printf to \"/dev/full\" failed: reason unknown\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; print fflush("/dev/full") > "status.txt"; delete PROCINFO["NONFATAL"]; print close("/dev/full"); print "after"}'; echo rc=$?; cat status.txt"#,
        "rc=2\n-1\n",
        "awk: cmd. line:1: fatal: flush to \"/dev/full\" failed: reason unknown\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; print fflush("/dev/full") > "status.txt"; delete PROCINFO["NONFATAL"]}'; echo rc=$?; cat status.txt"#,
        "rc=2\n-1\n",
        "awk: fatal: flush to \"/dev/full\" failed: reason unknown\n",
    );
    // But `fflush`, `fflush()`, `system()` and an explicit pipe
    // close after the policy is deleted still run and return, the
    // pipe runs, and only finalisation is fatal.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; print fflush("/dev/full") > "status.txt"; delete PROCINFO["NONFATAL"]; print fflush("/dev/full") > "status.txt"; print fflush() > "status.txt"; print system("echo ran") > "status.txt"; print "y" | "cat"; print close("cat") > "status.txt"; print "after"}'; echo rc=$?; cat status.txt"#,
        "ran\ny\nafter\nrc=2\n-1\n0\n0\n0\n0\n",
        "awk: fatal: flush to \"/dev/full\" failed: reason unknown\n",
    );
    // Putting the policy back before a print, a close or the end
    // resolves the indicator and clears `ERRNO`.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; fflush("/dev/full"); delete PROCINFO["NONFATAL"]; PROCINFO["NONFATAL"]=1; print "y" > "/dev/full"; print "[" ERRNO "]"; print close("/dev/full"), ERRNO}'; echo rc=$?"#,
        "[]\n0 No space left on device\nrc=0\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; fflush("/dev/full"); delete PROCINFO["NONFATAL"]; PROCINFO["NONFATAL"]=1; print close("/dev/full"), "[" ERRNO "]"}'; echo rc=$?"#,
        "0 []\nrc=0\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/full"; fflush("/dev/full"); delete PROCINFO["NONFATAL"]; PROCINFO["NONFATAL"]=1}'; echo rc=$?"#,
        "rc=0\n",
        "",
    );
    // Plain output's indicator with the policy deleted: a new print
    // is fatal located, finalisation with no new data is silent.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x"; print fflush("/dev/stdout") > "status.txt"; delete PROCINFO["NONFATAL"]; print "y"; print "after" > "status.txt"}' >/dev/full; echo rc=$?; cat status.txt"#,
        "rc=2\n1\n",
        "awk: cmd. line:1: warning: error writing standard output: No space left on device\nawk: cmd. line:1: fatal: print to \"standard output\" failed: reason unknown\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x"; print fflush("/dev/stdout") > "status.txt"; delete PROCINFO["NONFATAL"]}' >/dev/full; echo rc=$?; cat status.txt"#,
        "rc=0\n1\n",
        "awk: cmd. line:1: warning: error writing standard output: No space left on device\n",
    );
    // A standard-output entry failing the pipe-open flush
    // nonfatally warns as standard output and the pipe still runs.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stdout","NONFATAL"]=1; print "x" > "/dev/stdout"; print "y" | "cat > pipe-nonfatal-entry.txt"; print ERRNO > "status.txt"}' >/dev/full; echo rc=$?; cat status.txt pipe-nonfatal-entry.txt"#,
        "rc=0\nNo space left on device\ny\n",
        "awk: cmd. line:1: warning: error writing standard output: No space left on device\n",
    );
}

/// Standard output and error on `/dev/full`: a small plain output
/// warns at the end, even under `NONFATAL`, a named flush or a
/// large write is fatal, a `/dev/stdout`, `-`, `/dev/fd/1`,
/// `/dev/stderr` or `/dev/fd/2` redirection is its own entry under
/// that exact name, standard error writing through at once, and
/// `NONFATAL` silences an entry by its exact name. Expected answers
/// are gawk 5.2.1's, apart from the 64 KiB buffer boundary.
#[cfg(unix)]
#[test]
fn awk_stdout_stderr_dev_full() {
    let d = fresh_dir("awk_stdout_full");
    let warning = "awk: warning: error writing standard output: No space left on device\n";
    awk_case_exact(&d, r#"awk 'BEGIN{print "x"}' >/dev/full; echo rc=$?"#, "rc=1\n", warning);
    awk_case_exact(&d, r#"awk 'BEGIN{print "x"; exit 42}' >/dev/full; echo rc=$?"#, "rc=42\n", warning);
    awk_case_exact(&d, r#"awk 'BEGIN{print "x"; exit 0}' >/dev/full; echo rc=$?"#, "rc=0\n", warning);
    // Plain output under `NONFATAL` still warns at the end and
    // sets status 1, or keeps an explicit exit code; an entry
    // under `NONFATAL` is silent instead (below).
    awk_case_exact(&d, r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x"}' >/dev/full; echo rc=$?"#, "rc=1\n", warning);
    awk_case_exact(&d, r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x"; exit 42}' >/dev/full; echo rc=$?"#, "rc=42\n", warning);
    awk_case_exact(&d, r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/stdout"}' >/dev/full; echo rc=$?"#, "rc=0\n", "");
    awk_case_exact(&d, r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "-"}' >/dev/full; echo rc=$?"#, "rc=0\n", "");
    // A fatal flush of plain output is reported once: cleanup does
    // not add the finalisation warning after it.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print fflush("/dev/stdout"); print "after"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: fflush: cannot flush standard output: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print fflush(); print "after"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: fflush: cannot flush standard output: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print system("echo ran"); print "after"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: fflush: cannot flush standard output: No space left on device\n",
    );
    // Nonfatal plain output: a named `fflush` warns and returns 1,
    // `fflush()` warns and returns -1, the buffer is discarded so
    // the next flush succeeds with `ERRNO` standing, and a
    // successful print after it clears `ERRNO`. What is then left
    // buffered still warns at the end with status 1, policy or
    // not; the indicator alone, with nothing new behind it, is
    // silent there.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stdout","NONFATAL"]=1; print "x"; print fflush("/dev/stdout") > "/dev/stderr"; print ERRNO > "/dev/stderr"; print fflush("/dev/stdout") > "/dev/stderr"; print ERRNO > "/dev/stderr"; close("/dev/stderr"); print "y"; print "[" ERRNO "]" > "errno.txt"}' >/dev/full; echo rc=$?; cat errno.txt"#,
        "rc=1\n[]\n",
        "awk: cmd. line:1: warning: error writing standard output: No space left on device\n1\nNo space left on device\n0\nNo space left on device\nawk: warning: error writing standard output: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x"; print fflush() > "/dev/stderr"; print ERRNO > "/dev/stderr"; print fflush() > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "awk: cmd. line:1: warning: error writing standard output: No space left on device\n-1\nNo space left on device\n0\n",
    );
    // The buffer boundary on plain output, and `print` against
    // `printf` wording for a write that fails in the statement.
    awk_case_exact(&d, r#"awk 'BEGIN{printf "%65535s", ""}' >/dev/full; echo rc=$?"#, "rc=1\n", warning);
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{printf "%65536s", ""}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: printf to \"standard output\" failed: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{for (i = 0; i < 40000; i++) print "x"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: print to \"standard output\" failed: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; printf "%70000s", ""; print ERRNO > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "No space left on device\n",
    );
    // Closing a pipe flushes plain output first, best effort and
    // silent. The pipe opens first and plain `x` is printed after
    // the pipe-open, so the explicit close to `/dev/full` is
    // silent: it returns the pipe's 0 with no warning, no `ERRNO`
    // and no final warning, policy or not.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-stdout.txt"; print "x"; print close("cat > pipe-stdout.txt") > "errno.txt"; print "[" ERRNO "]" > "errno.txt"}' >/dev/full; echo rc=$?; cat errno.txt pipe-stdout.txt"#,
        "rc=0\n0\n[]\ny\n",
        "",
    );
    // A standard-output entry is not plain output. The pipe opens
    // first and the entry is printed after it, so the explicit
    // close flushes the entry silently: it returns the pipe's 0,
    // `ERRNO` stays empty and the pipe's output stands, but the
    // entry's failure is not resolved — finalisation is fatal
    // `reason unknown`. Under `NONFATAL` for the entry's exact
    // name the same close is silent all the way to the end.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipe-entry.txt"; print "x" > "/dev/stdout"; print close("cat > pipe-entry.txt") > "errno.txt"; print "[" ERRNO "]" > "errno.txt"}' >/dev/full; echo rc=$?; cat errno.txt pipe-entry.txt"#,
        "rc=2\n0\n[]\ny\n",
        "awk: fatal: flush to \"/dev/stdout\" failed: reason unknown\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stdout","NONFATAL"]=1; print "y" | "cat > pipe-entry-nonfatal.txt"; print "x" > "/dev/stdout"; print close("cat > pipe-entry-nonfatal.txt") > "errno-nonfatal.txt"; print "[" ERRNO "]" > "errno-nonfatal.txt"}' >/dev/full; echo rc=$?; cat errno-nonfatal.txt pipe-entry-nonfatal.txt"#,
        "rc=0\n0\n[]\ny\n",
        "",
    );
    // Plain output and a bad redirection failing together at the
    // end: the fatal stands alone, no standard-output warning.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "y" > "/dev/full"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: fatal: flush to \"/dev/full\" failed: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "y" > "/dev/full"; exit 42}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: fatal: flush to \"/dev/full\" failed: No space left on device\n",
    );
    // A redirection to a standard name is an entry of its own: its
    // final flush is fatal as a file's, not the plain warning, and
    // a named flush or close words it as a file too.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: fatal: flush to \"/dev/stdout\" failed: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "-"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: fatal: flush to \"-\" failed: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print fflush("/dev/stdout"); print "after"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: fflush: cannot flush file `/dev/stdout': No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "-"; print fflush("-"); print "after"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: fflush: cannot flush file `-': No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; close("/dev/stdout"); print "after"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: flush to \"/dev/stdout\" failed: reason unknown\n",
    );
    // The `NONFATAL` key is the exact name: `-` is not
    // `/dev/stdout`, for the entry or for plain output.
    awk_case_exact(&d, r#"awk 'BEGIN{PROCINFO["-","NONFATAL"]=1; print "x" > "-"}' >/dev/full; echo rc=$?"#, "rc=0\n", "");
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stdout","NONFATAL"]=1; print "x" > "-"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: fatal: flush to \"-\" failed: No space left on device\n",
    );
    awk_case_exact(&d, r#"awk 'BEGIN{PROCINFO["-","NONFATAL"]=1; print "x"}' >/dev/full; echo rc=$?"#, "rc=1\n", warning);
    // Standard error with no entry is unbuffered: its `fflush` is 0
    // even to `/dev/full`. With an entry it writes through, so the
    // print itself fails and the next statement does not run; the
    // fatal message goes to the failed stream, so only the status
    // and the missing next statement show it. `/dev/fd/2` is the
    // same entry under its own name, `NONFATAL` key included.
    awk_case_exact(&d, r#"awk 'BEGIN{print fflush("/dev/stderr")}' 2>/dev/full; echo rc=$?"#, "0\nrc=0\n", "");
    awk_case_exact(&d, r#"awk 'BEGIN{print "x" > "/dev/stderr"; print "after"}' 2>/dev/full; echo rc=$?"#, "rc=2\n", "");
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stderr"; close("/dev/stderr"); print "after"}' 2>/dev/full; echo rc=$?"#,
        "rc=2\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stderr"; print fflush("/dev/stderr"); print "after"}' 2>/dev/full; echo rc=$?"#,
        "rc=2\n",
        "",
    );
    awk_case_exact(&d, r#"awk 'BEGIN{printf "%70000s", "" > "/dev/stderr"; print "after"}' 2>/dev/full; echo rc=$?"#, "rc=2\n", "");
    // Under `NONFATAL` the failure is reported in `ERRNO` at once,
    // and the close then succeeds and clears it.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stderr","NONFATAL"]=1; print "x" > "/dev/stderr"; print ERRNO; print close("/dev/stderr"), "[" ERRNO "]"}' 2>/dev/full; echo rc=$?"#,
        "No space left on device\n0 []\nrc=0\n",
        "",
    );
    awk_case_exact(&d, r#"awk 'BEGIN{print "x" > "/dev/fd/2"; print "after"}' 2>/dev/full; echo rc=$?"#, "rc=2\n", "");
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/fd/2","NONFATAL"]=1; print "x" > "/dev/fd/2"; print ERRNO; print close("/dev/fd/2"), "[" ERRNO "]"}' 2>/dev/full; echo rc=$?"#,
        "No space left on device\n0 []\nrc=0\n",
        "",
    );
    // `/dev/fd/1` is a standard-output entry under its own name:
    // its final flush is fatal as that file, and only its exact
    // `NONFATAL` key silences it.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/fd/1"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: fatal: flush to \"/dev/fd/1\" failed: No space left on device\n",
    );
    awk_case_exact(&d, r#"awk 'BEGIN{PROCINFO["/dev/fd/1","NONFATAL"]=1; print "x" > "/dev/fd/1"}' >/dev/full; echo rc=$?"#, "rc=0\n", "");
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stdout","NONFATAL"]=1; print "x" > "/dev/fd/1"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: fatal: flush to \"/dev/fd/1\" failed: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stderr","NONFATAL"]=1; printf "%70000s", "" > "/dev/stderr"; print ERRNO}' 2>/dev/full; echo rc=$?"#,
        "No space left on device\nrc=0\n",
        "",
    );

    // That exact key does not cover `fflush()` or `system()`:
    // both flush as plain standard output, whose keys are the
    // global one, `-` and `/dev/stdout`, never `/dev/fd/1`.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/fd/1","NONFATAL"]=1; print "x" > "/dev/fd/1"; print fflush() > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: fflush: cannot flush standard output: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/fd/1","NONFATAL"]=1; print "x" > "/dev/fd/1"; print system("echo ran") > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: fflush: cannot flush standard output: No space left on device\n",
    );
    // Two standard-output entries open at once share the buffer
    // in program order, and closing one flushes it for both.
    awk_case_exact(&d, r#"awk 'BEGIN{print "x" > "-"; print "y" > "/dev/fd/1"; print "z"}'"#, "x\ny\nz\n", "");
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "-"; print "y" > "/dev/stdout"; print close("-"); print "z" > "/dev/stdout"; print close("/dev/stdout"); print "done"}'"#,
        "x\ny\n0\nz\n0\ndone\n",
        "",
    );
    // At the end each resolves the shared failure under its own
    // exact policy, last opened first: one policy alone is not
    // enough, whichever entry it names.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/fd/1","NONFATAL"]=1; print "x" > "-"; print "y" > "/dev/fd/1"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: fatal: flush to \"-\" failed: reason unknown\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["-","NONFATAL"]=1; print "x" > "-"; print "y" > "/dev/fd/1"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: fatal: flush to \"/dev/fd/1\" failed: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["-","NONFATAL"]=1; PROCINFO["/dev/fd/1","NONFATAL"]=1; print "x" > "-"; print "y" > "/dev/fd/1"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "",
    );
    // The same when both were opened before a pipe, so their
    // resolution waits until after it has run.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/fd/1","NONFATAL"]=1; printf "" > "-"; printf "" > "/dev/fd/1"; print "y" | "cat > pipe-two-entries.txt"; print "z"}' >/dev/full; echo rc=$?; cat pipe-two-entries.txt"#,
        "rc=2\ny\n",
        "awk: fatal: flush to \"-\" failed: reason unknown\n",
    );

    // Named flush and close of `/dev/fd/1` word it as that file.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/fd/1"; print fflush("/dev/fd/1"); print "after"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: fflush: cannot flush file `/dev/fd/1': No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/fd/1"; close("/dev/fd/1"); print "after"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: flush to \"/dev/fd/1\" failed: reason unknown\n",
    );
}

/// Standard output or error with its descriptor closed
/// (`1>&-`, `2>&-`, #18): a `/dev/stdout`, `-` or `/dev/fd/1`
/// entry still opens over the stream, so a small print is
/// buffered, the next statement and `END` run, `ERRNO` stays
/// empty under `NONFATAL`, and finalisation's flush is fatal
/// `EBADF` with status 2, replacing an explicit exit; a named
/// `fflush` or `close` meets it where it stands instead, and
/// reopening after a nonfatal close buffers again. Plain
/// output warns `EBADF` at the end with status 1. A
/// `/dev/stderr` or `/dev/fd/2` entry writes through, so its
/// print fails in the statement and `ERRNO` is set at once
/// under `NONFATAL`. Expected answers are gawk 5.2.1's, apart
/// from the 64 KiB buffer boundary.
#[cfg(unix)]
#[test]
fn awk_stdout_stderr_fd_closed() {
    let d = fresh_dir("awk_fd_closed");
    let badfd = "Bad file descriptor";
    for name in ["/dev/stdout", "-", "/dev/fd/1"] {
        awk_case_exact(
            &d,
            &format!(r#"awk 'BEGIN{{print "x" > "{name}"; print "after" > "/dev/stderr"}}' 1>&-; echo rc=$?"#),
            "rc=2\n",
            &format!("after\nawk: fatal: flush to \"{name}\" failed: {badfd}\n"),
        );
        awk_case_exact(
            &d,
            &format!(
                r#"awk 'BEGIN{{PROCINFO["NONFATAL"]=1; print "x" > "{name}"; print "errno=[" ERRNO "]" > "/dev/stderr"}}' 1>&-; echo rc=$?"#
            ),
            "rc=0\n",
            "errno=[]\n",
        );
    }
    // Append opens the same entry as `>`.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" >> "/dev/stdout"; print "after" > "/dev/stderr"}' 1>&-; echo rc=$?"#,
        "rc=2\n",
        &format!("after\nawk: fatal: flush to \"/dev/stdout\" failed: {badfd}\n"),
    );
    // `END` runs before the final flush, and the fatal replaces
    // an explicit exit code.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"} END{print "end" > "/dev/stderr"}' </dev/null 1>&-; echo rc=$?"#,
        "rc=2\n",
        &format!("end\nawk: fatal: flush to \"/dev/stdout\" failed: {badfd}\n"),
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; exit 42}' 1>&-; echo rc=$?"#,
        "rc=2\n",
        &format!("awk: fatal: flush to \"/dev/stdout\" failed: {badfd}\n"),
    );
    // A named flush or close meets the closed descriptor where
    // it stands; under the exact policy the flush returns -1
    // with `ERRNO` set, the close 0 with it cleared, and the
    // entry then reopens and buffers again.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print fflush("/dev/stdout") > "/dev/stderr"; print "after" > "/dev/stderr"}' 1>&-; echo rc=$?"#,
        "rc=2\n",
        &format!("awk: cmd. line:1: fatal: fflush: cannot flush file `/dev/stdout': {badfd}\n"),
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print close("/dev/stdout") > "/dev/stderr"; print "after" > "/dev/stderr"}' 1>&-; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: fatal: flush to \"/dev/stdout\" failed: reason unknown\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stdout","NONFATAL"]=1; print "x" > "/dev/stdout"; print "ff=" fflush("/dev/stdout") " errno=[" ERRNO "]" > "/dev/stderr"}' 1>&-; echo rc=$?"#,
        "rc=0\n",
        &format!("ff=-1 errno=[{badfd}]\n"),
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/stdout"; print "close=" close("/dev/stdout") > "/dev/stderr"; print "y" > "/dev/stdout"; print "errno=[" ERRNO "]" > "/dev/stderr"}' 1>&-; echo rc=$?"#,
        "rc=0\n",
        "close=0\nerrno=[]\n",
    );
    // With no entry open, a named flush of plain output with
    // nothing buffered is 0 and a close is -1, closed or not.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "ff=" fflush("/dev/stdout") > "/dev/stderr"; print "close=" close("/dev/stdout") " errno=[" ERRNO "]" > "/dev/stderr"}' 1>&-; echo rc=$?"#,
        "rc=0\n",
        "ff=0\nclose=-1 errno=[close of redirection that was never opened]\n",
    );
    awk_case_exact(&d, r#"awk 'BEGIN{print "ff=" fflush() > "/dev/stderr"}' 1>&-; echo rc=$?"#, "rc=0\n", "ff=0\n");
    // Past the buffer, the print itself meets the closed
    // descriptor and the next statement does not run; under
    // `NONFATAL` `ERRNO` is set in the statement.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{printf "%70000s", "" > "/dev/stdout"; print "after" > "/dev/stderr"}' 1>&-; echo rc=$?"#,
        "rc=2\n",
        &format!("awk: cmd. line:1: fatal: printf to \"/dev/stdout\" failed: {badfd}\n"),
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; printf "%70000s", "" > "/dev/stdout"; print "errno=[" ERRNO "]" > "/dev/stderr"}' 1>&-; echo rc=$?"#,
        "rc=0\n",
        &format!("errno=[{badfd}]\n"),
    );
    // Plain output: the next statement runs, then the warning
    // and status 1, `EBADF` named as gawk names it.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "after" > "/dev/stderr"}' 1>&-; echo rc=$?"#,
        "rc=1\n",
        &format!("after\nawk: warning: error writing standard output: {badfd}\n"),
    );
    // Standard error closed writes through: the print fails in
    // its statement for either name, so `after` never prints
    // and only the status shows it, the fatal going to the
    // closed stream. Under `NONFATAL` `ERRNO` is set at once
    // and the close then succeeds and clears it.
    for name in ["/dev/stderr", "/dev/fd/2"] {
        awk_case_exact(&d, &format!(r#"awk 'BEGIN{{print "x" > "{name}"; print "after"}}' 2>&-; echo rc=$?"#), "rc=2\n", "");
        awk_case_exact(
            &d,
            &format!(
                r#"awk 'BEGIN{{PROCINFO["{name}","NONFATAL"]=1; print "x" > "{name}"; print "errno=[" ERRNO "]"; print close("{name}"), "[" ERRNO "]"}}' 2>&-; echo rc=$?"#
            ),
            &format!("errno=[{badfd}]\n0 []\nrc=0\n"),
            "",
        );
    }
    awk_case_exact(&d, r#"awk 'BEGIN{print "x" >> "/dev/stderr"; print "after"}' 2>&-; echo rc=$?"#, "rc=2\n", "");
}

/// Standard input with its descriptor closed (`0<&-`, #36):
/// `getline` from `/dev/stdin`, `-` or `/dev/fd/0`, and plain
/// `getline`, return -1 with `ERRNO` the `EBADF` text and
/// `PROCINFO["errno"]` 9, status 0, the next statement running,
/// as gawk 5.2.1 has it. A second `getline` of the same name (or
/// plain again, with no further operand) is EOF 0 with `ERRNO`
/// standing, while a different alias still meets the closed
/// descriptor and fails -1 in its turn. `NONFATAL`, per-name and
/// global, changes nothing. Closing the failed entry succeeds
/// and a later `getline` of it is EOF. The main input instead
/// is fatal `EBADF` with status 2, unless `ENDFILE` rules stand,
/// when the file ends there, `ERRNO` set for the rule, and the
/// next operand still reads. A plain `getline` error likewise
/// ends the current main file (`ENDFILE` runs) and the next
/// operand reads on. Open stdin is unchanged: a line is 1 with
/// `ERRNO` empty, EOF is 0 with `ERRNO` empty.
#[cfg(unix)]
#[test]
fn awk_stdin_fd_closed_getline_ebadf() {
    let d = fresh_dir("awk_stdin_fd_closed");
    let badfd = "Bad file descriptor";
    for name in ["/dev/stdin", "-", "/dev/fd/0"] {
        awk_case_exact(
            &d,
            &format!(
                r#"awk 'BEGIN{{r=(getline x < "{name}"); r2=(getline x < "{name}"); print "r=" r " r2=" r2 " ERRNO=[" ERRNO "] errno=" PROCINFO["errno"] > "/dev/stderr"}}' 0<&-; echo rc=$?"#
            ),
            "rc=0\n",
            &format!("r=-1 r2=0 ERRNO=[{badfd}] errno=9\n"),
        );
        awk_case_exact(
            &d,
            &format!(
                r#"awk 'BEGIN{{PROCINFO["{name}","NONFATAL"]=1; r=(getline x < "{name}"); print "r=" r " ERRNO=[" ERRNO "]" > "/dev/stderr"}}' 0<&-; echo rc=$?"#
            ),
            "rc=0\n",
            &format!("r=-1 ERRNO=[{badfd}]\n"),
        );
    }
    // Plain `getline`: -1, then EOF, `END` still runs.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{r=(getline x); r2=(getline x); print "r=" r " r2=" r2 " ERRNO=[" ERRNO "] errno=" PROCINFO["errno"] > "/dev/stderr"} {print} END{print "end" > "/dev/stderr"}' 0<&-; echo rc=$?"#,
        "rc=0\n",
        &format!("r=-1 r2=0 ERRNO=[{badfd}] errno=9\nend\n"),
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; r=(getline x); print "r=" r " ERRNO=[" ERRNO "]" > "/dev/stderr"}' 0<&-; echo rc=$?"#,
        "rc=0\n",
        &format!("r=-1 ERRNO=[{badfd}]\n"),
    );
    // Each alias meets the closed descriptor in its own turn.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{r=(getline x < "/dev/stdin"); r2=(getline y < "-"); r3=(getline z < "/dev/fd/0"); r4=(getline w); print "r=" r " r2=" r2 " r3=" r3 " r4=" r4 " ERRNO=[" ERRNO "]" > "/dev/stderr"}' 0<&-; echo rc=$?"#,
        "rc=0\n",
        &format!("r=-1 r2=-1 r3=-1 r4=-1 ERRNO=[{badfd}]\n"),
    );
    // Closing the failed entry succeeds; reading it again is EOF
    // with `ERRNO` standing.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{r=(getline x < "/dev/stdin"); c=close("/dev/stdin"); r2=(getline y < "/dev/stdin"); print "r=" r " c=" c " r2=" r2 " ERRNO=[" ERRNO "]" > "/dev/stderr"}' 0<&-; echo rc=$?"#,
        "rc=0\n",
        &format!("r=-1 c=0 r2=0 ERRNO=[{badfd}]\n"),
    );
    // The main input is fatal, by operand name and with none;
    // `BEGINFILE` sees an empty `ERRNO` first.
    for operand in ["-", "/dev/stdin", "/dev/fd/0"] {
        awk_case_exact(
            &d,
            &format!(
                r#"awk 'BEGINFILE{{print "bf ERRNO=[" ERRNO "]" > "/dev/stderr"}} {{print}} END{{print "end" > "/dev/stderr"}}' {operand} 0<&-; echo rc=$?"#
            ),
            "rc=2\n",
            &format!("bf ERRNO=[]\nawk: cmd. line:1: fatal: error reading input file `{operand}': {badfd}\n"),
        );
    }
    awk_case_exact(
        &d,
        r#"awk '{print} END{print "end" > "/dev/stderr"}' 0<&-; echo rc=$?"#,
        "rc=2\n",
        &format!("awk: fatal: error reading input file `-': {badfd}\n"),
    );
    // With `ENDFILE` rules the main read error ends the file
    // instead: `ERRNO` is set for the rule, the next operand
    // reads, and the status is 0.
    awk_case_exact(
        &d,
        r#"printf 'q\n' > q.txt; awk '{print "main " FILENAME ":" $0} ENDFILE{print "ef " FILENAME " ERRNO=[" ERRNO "]" > "/dev/stderr"} END{print "end" > "/dev/stderr"}' - q.txt 0<&-; echo rc=$?"#,
        "main q.txt:q\nrc=0\n",
        &format!("ef - ERRNO=[{badfd}]\nef q.txt ERRNO=[]\nend\n"),
    );
    // A plain `getline` error ends the current main file the
    // same way, and the next operand is what reads next.
    awk_case_exact(
        &d,
        r#"printf 'q\n' > q.txt; awk 'BEGIN{r=(getline x); r2=(getline y); print "r=" r " r2=" r2 " y=" y " ERRNO=[" ERRNO "]" > "/dev/stderr"} {print} ENDFILE{print "ef " FILENAME > "/dev/stderr"} END{print "end" > "/dev/stderr"}' - q.txt 0<&-; echo rc=$?"#,
        "rc=0\n",
        "ef -\nr=-1 r2=1 y=q ERRNO=[]\nef q.txt\nend\n",
    );
    // Open stdin guards: a real line, and EOF on an empty one,
    // keep an empty `ERRNO` for every alias and plain.
    for name in ["/dev/stdin", "-", "/dev/fd/0"] {
        awk_case_exact(
            &d,
            &format!(
                r#"printf 'hello\n' | awk 'BEGIN{{r=(getline x < "{name}"); print "r=" r " x=" x " ERRNO=[" ERRNO "]"}}'; printf '' | awk 'BEGIN{{r=(getline x < "{name}"); print "r=" r " ERRNO=[" ERRNO "]"}}'"#
            ),
            "r=1 x=hello ERRNO=[]\nr=0 ERRNO=[]\n",
            "",
        );
    }
    awk_case_exact(
        &d,
        r#"printf 'hello\n' | awk 'BEGIN{r=(getline x); print "r=" r " x=" x " ERRNO=[" ERRNO "]"}'; printf '' | awk 'BEGIN{r=(getline x); print "r=" r " ERRNO=[" ERRNO "]"}'"#,
        "r=1 x=hello ERRNO=[]\nr=0 ERRNO=[]\n",
        "",
    );
}

/// A diagnostic that itself fails to write leaves standard
/// error's indicator standing, whether it was a parse warning
/// before the program started or the directory warning while
/// operands are read: closing the entry is then fatal, or 0
/// with `ERRNO` cleared under its policy, and with no entry
/// open the next print there is fatal instead. The warning's
/// own text and order are unchanged. Expected answers are
/// gawk 5.2.1's.
#[cfg(unix)]
#[test]
fn awk_failed_diagnostic_stands_on_stderr() {
    let d = fresh_dir("awk_failed_diagnostic");
    // The escape warning itself, unchanged, when it can write.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{x = "\q"; print x}'"#,
        "q\n",
        "awk: cmd. line:1: warning: escape sequence `\\q' treated as plain `q'\n",
    );
    // To `/dev/full` it stands: the close in `END` is fatal
    // before its result can be printed.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{printf "" > "/dev/stderr"; x = "\q"} END{print close("/dev/stderr") > "rc.txt"}' 2>/dev/full; echo rc=$?; cat rc.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stderr","NONFATAL"]=1; printf "" > "/dev/stderr"; x = "\q"} END{print close("/dev/stderr"), "[" ERRNO "]" > "rc2.txt"}' 2>/dev/full; echo rc=$?; cat rc2.txt"#,
        "rc=0\n0 []\n",
        "",
    );
    // No entry open when it failed: opening one by printing
    // there meets the standing indicator first.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{x = "\q"; print "hi" > "/dev/stderr"; print "after" > "after.txt"}' 2>/dev/full; echo rc=$?; cat after.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        "",
    );
    // The directory warning, read after `BEGIN` opened the
    // entry, stands the same way.
    std::fs::create_dir_all(d.join("subdir")).unwrap();
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{printf "" > "/dev/stderr"} END{print close("/dev/stderr") > "rc3.txt"}' subdir 2>/dev/full; echo rc=$?; cat rc3.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stderr","NONFATAL"]=1; printf "" > "/dev/stderr"} END{print close("/dev/stderr"), "[" ERRNO "]" > "rc4.txt"}' subdir 2>/dev/full; echo rc=$?; cat rc4.txt"#,
        "rc=0\n0 []\n",
        "",
    );
}

/// Finalisation's prefix drops the program location but keeps the
/// input file and record, for its warning and its fatal alike.
#[cfg(unix)]
#[test]
fn awk_finish_prefix_keeps_filename_and_fnr() {
    let d = fresh_dir("awk_finish_prefix");
    std::fs::write(d.join("in.txt"), "one\ntwo\n").unwrap();
    awk_case_exact(
        &d,
        r#"awk '{print "x"}' in.txt >/dev/full; echo rc=$?"#,
        "rc=1\n",
        "awk: (FILENAME=in.txt FNR=2) warning: error writing standard output: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk '{print "x" > "/dev/full"}' in.txt; echo rc=$?"#,
        "rc=2\n",
        "awk: (FILENAME=in.txt FNR=2) fatal: flush to \"/dev/full\" failed: No space left on device\n",
    );
    // No record read: no file part either.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/full"}' in.txt; echo rc=$?"#,
        "rc=2\n",
        "awk: fatal: flush to \"/dev/full\" failed: No space left on device\n",
    );
}

/// A standard-output entry on a broken pipe: a large print
/// meets the closed reader in the statement and dies with 141,
/// so the next statement and any `END` rule never run. Small
/// prints are covered by the fake-writer unit tests instead: a
/// small flush fits the pipe before `head -c 1` can close it,
/// and `head -c 0` still races the producer's first flush.
#[cfg(unix)]
#[test]
fn awk_stdout_entry_broken_pipe() {
    let d = fresh_dir("awk_entry_broken_pipe");
    for (i, name) in ["/dev/stdout", "-", "/dev/fd/1"].iter().enumerate() {
        awk_case_exact(
            &d,
            &format!(
                r#"awk 'BEGIN{{printf "%70000s", "" > "{name}"; print "after" > "marker{i}.txt"}}' | head -c 1 >/dev/null; echo rc=${{PIPESTATUS[0]}}; cat marker{i}.txt 2>/dev/null; echo done"#
            ),
            "rc=141\ndone\n",
            "",
        );
    }
    // Plain output on a broken pipe stops where it stands too:
    // the statement after the large print does not run.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{printf "%70000s", ""; print "after" > "marker2.txt"}' | head -c 1 >/dev/null; echo rc=${PIPESTATUS[0]}; cat marker2.txt 2>/dev/null; echo done"#,
        "rc=141\ndone\n",
        "",
    );
    // Nor does an `END` rule after the large print.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{printf "%70000s", ""} END{print "end" > "end-marker.txt"}' | head -c 1 >/dev/null; echo rc=${PIPESTATUS[0]}; cat end-marker.txt 2>/dev/null; echo done"#,
        "rc=141\ndone\n",
        "",
    );
}

/// Moving between plain output, a standard-output entry, standard
/// error and a file is not a flush: the shared standard-output
/// buffer stands until an explicit flush, a close or the end, so
/// standard error jumps ahead of it when the streams merge, and a
/// `/dev/full` failure is reported once, at the end, as a plain
/// warning or an entry fatal according to what is still open.
/// Expected answers are gawk 5.2.1's.
#[cfg(unix)]
#[test]
fn awk_stdout_transition_is_not_a_flush() {
    let d = fresh_dir("awk_stdout_transition");
    let warning = "e\nafter\nawk: warning: error writing standard output: No space left on device\n";
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "e" > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=1\n",
        warning,
    );
    for name in ["/dev/stdout", "-", "/dev/fd/1"] {
        awk_case_exact(
            &d,
            &format!(
                r#"awk 'BEGIN{{print "x" > "{name}"; print "e" > "/dev/stderr"; print "after" > "/dev/stderr"}}' >/dev/full; echo rc=$?"#
            ),
            "rc=2\n",
            &format!("e\nafter\nawk: fatal: flush to \"{name}\" failed: No space left on device\n"),
        );
    }
    // Repeated transitions report once, whichever side wrote first.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "e" > "/dev/stderr"; print "y"; print "f" > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=1\n",
        "e\nf\nafter\nawk: warning: error writing standard output: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print "e" > "/dev/stderr"; print "y" > "/dev/stdout"; print "f" > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "e\nf\nafter\nawk: fatal: flush to \"/dev/stdout\" failed: No space left on device\n",
    );
    // A file in between flushes nothing either; its own output stands.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "y" > "o.txt"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?; cat o.txt"#,
        "rc=1\ny\n",
        "after\nawk: warning: error writing standard output: No space left on device\n",
    );
    // Merged, unbuffered standard error jumps the shared buffer,
    // whose plain and entry writes keep program order inside it.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "A"; print "B" > "/dev/stderr"; print "C" > "/dev/stdout"; print "D" > "/dev/stderr"; print "E"}' 2>&1; echo rc=$?"#,
        "B\nD\nA\nC\nE\nrc=0\n",
        "",
    );
    // Explicit flushes after a transition keep their own wording:
    // `fflush()`, `system()` and opening a pipe name standard
    // output, a named entry flush names the file, and closing the
    // entry loses the errno.
    let located_stdout = "e\nawk: cmd. line:1: fatal: fflush: cannot flush standard output: No space left on device\n";
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "e" > "/dev/stderr"; fflush(); print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        located_stdout,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print "e" > "/dev/stderr"; fflush(); print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        located_stdout,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print "e" > "/dev/stderr"; fflush("/dev/stdout"); print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "e\nawk: cmd. line:1: fatal: fflush: cannot flush file `/dev/stdout': No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print "e" > "/dev/stderr"; close("/dev/stdout"); print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "e\nawk: cmd. line:1: fatal: flush to \"/dev/stdout\" failed: reason unknown\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "e" > "/dev/stderr"; system("echo sys"); print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        located_stdout,
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print "e" > "/dev/stderr"; print "y" | "cat > p.txt"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?; cat p.txt 2>/dev/null; echo done"#,
        "rc=2\ndone\n",
        located_stdout,
    );
    // Closing something else flushes standard output silently:
    // plain output is then resolved, an open entry's failure
    // stands for the end as `reason unknown`.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "y" > "o2.txt"; close("o2.txt"); print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "after\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print "y" > "o3.txt"; close("o3.txt"); print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "after\nawk: fatal: flush to \"/dev/stdout\" failed: reason unknown\n",
    );
    // Closing a standard-error entry or an input does the same
    // silent flush first, with the same plain/entry split.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "e" > "/dev/stderr"; print close("/dev/stderr") > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "e\n0\nafter\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print "e" > "/dev/stderr"; print close("/dev/stderr") > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "e\n0\nafter\nawk: fatal: flush to \"/dev/stdout\" failed: reason unknown\n",
    );
    std::fs::write(d.join("in.txt"), "one\n").unwrap();
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{getline v < "in.txt"; print "x"; print close("in.txt") > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "0\nafter\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{getline v < "in.txt"; print "x" > "/dev/stdout"; print close("in.txt") > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "0\nafter\nawk: fatal: flush to \"/dev/stdout\" failed: reason unknown\n",
    );
}

/// A broken pipe on standard output: a large or cumulative
/// write that meets it in the statement dies with 141 at once,
/// `NONFATAL` or not, and the next statement does not run.
/// Small buffered writes, whose flush can fit the pipe before
/// the reader closes, are covered deterministically by the
/// fake-writer unit tests. Expected answers are gawk 5.2.1's,
/// with 141 for its SIGPIPE death.
#[cfg(unix)]
#[test]
fn awk_stdout_broken_pipe_timing() {
    let d = fresh_dir("awk_stdout_broken_pipe");
    // Large and cumulative writes, plain and entry, with and
    // without `NONFATAL`: the next statement does not run.
    for (i, prog) in [
        r#"printf "%70000s", """#,
        r#"printf "%70000s", "" > "/dev/stdout""#,
        r#"printf "%70000s", "" > "-""#,
        r#"for (i = 0; i < 100000; i++) print "x""#,
        r#"for (i = 0; i < 100000; i++) print "x" > "/dev/stdout""#,
        r#"PROCINFO["NONFATAL"]=1; printf "%70000s", """#,
        r#"PROCINFO["NONFATAL"]=1; printf "%70000s", "" > "/dev/stdout""#,
    ]
    .iter()
    .enumerate()
    {
        awk_case_exact(
            &d,
            &format!(
                r#"awk 'BEGIN{{{prog}; print "after" > "marker{i}.txt"}}' | head -c 1 >/dev/null; echo rc=${{PIPESTATUS[0]}}; cat marker{i}.txt 2>/dev/null; echo done"#
            ),
            "rc=141\ndone\n",
            "",
        );
    }
    // A pipe already open still runs with what it gathered,
    // while a file still open loses its buffer and neither the
    // next statement nor `END` runs. A small entry opened
    // after a pipe meeting it at the end, and `fflush()`,
    // `system()` and opening another pipe meeting it with a
    // pipe already open, are the fake-writer unit tests: a
    // small flush here would race the reader closing.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "y" | "cat > pipeout.txt"; print "F" > "fileout.txt"; printf "%70000s", ""; print "after" > "after.txt"} END{print "E" > "end.txt"}' | head -c 1 >/dev/null; echo rc=${PIPESTATUS[0]}; cat pipeout.txt; echo ---; cat fileout.txt after.txt end.txt 2>/dev/null; echo done"#,
        "rc=141\ny\n---\ndone\n",
        "",
    );
}

/// Plain output and standard-output entries share one error
/// indicator under `NONFATAL`: a fault reported through one side
/// is cleared by a successful write through the other, the end is
/// silent while an entry stands open and warns once only plain
/// output remains, and the policy is read by exact name for an
/// entry and by `-` or `/dev/stdout` for plain output. Expected
/// answers are gawk 5.2.1's.
#[cfg(unix)]
#[test]
fn awk_shared_stdout_nonfatal_indicator() {
    let d = fresh_dir("awk_shared_stdout_nonfatal");
    // Entry fault, then plain writes: silent, `ERRNO` cleared.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "hi" > "/dev/stdout"; print fflush("/dev/stdout") > "/dev/stderr"; print "a"; print "b"; print "[" ERRNO "]" > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "-1\n[]\nafter\n",
    );
    // Closing the entry leaves plain output to warn at the end;
    // reopening it silences the end again.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "hi" > "/dev/stdout"; fflush("/dev/stdout"); close("/dev/stdout"); print "a"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=1\n",
        "after\nawk: warning: error writing standard output: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "hi" > "/dev/stdout"; fflush("/dev/stdout"); close("/dev/stdout"); print "a"; print "b" > "/dev/stdout"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "after\n",
    );
    // Plain fault, then entry writes: silent. Plain writes after
    // a plain fault warn at the end instead.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "hi"; print fflush("/dev/stdout") > "/dev/stderr"; print "a" > "/dev/stdout"; print "b" > "/dev/stdout"; print "[" ERRNO "]" > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "awk: cmd. line:1: warning: error writing standard output: No space left on device\n1\n[]\nafter\n",
    );
    // A large nonfatal write sets `ERRNO`; the next write through
    // either side clears it and the end is silent while an entry
    // is open, a warning for plain output alone.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; printf "%70000s", "" > "/dev/stdout"; print "a"; print "[" ERRNO "]" > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "[]\nafter\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; printf "%70000s", ""; print "a" > "/dev/stdout"; print "[" ERRNO "]" > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "[]\nafter\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; printf "%70000s", ""; print "a"; print "[" ERRNO "]" > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=1\n",
        "[]\nafter\nawk: warning: error writing standard output: No space left on device\n",
    );
    // A transition sets no `ERRNO`: the failure is only met at
    // the end, warning for plain output, silent for an entry.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x"; print "e" > "/dev/stderr"; print "[" ERRNO "]" > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=1\n",
        "e\n[]\nafter\nawk: warning: error writing standard output: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/stdout"; print "e" > "/dev/stderr"; print "[" ERRNO "]" > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "e\n[]\nafter\n",
    );
    // Toggling the policy around a transition: nothing was
    // reported yet, so the policy at the end decides, and a
    // further write is not fatal `reason unknown`.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x"; print "e" > "/dev/stderr"; delete PROCINFO["NONFATAL"]; print "y"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=1\n",
        "e\nafter\nawk: warning: error writing standard output: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["NONFATAL"]=1; print "x" > "/dev/stdout"; print "e" > "/dev/stderr"; delete PROCINFO["NONFATAL"]; print "y" > "/dev/stdout"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "e\nafter\nawk: fatal: flush to \"/dev/stdout\" failed: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x"; print "e" > "/dev/stderr"; PROCINFO["NONFATAL"]=1; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=1\n",
        "e\nafter\nawk: warning: error writing standard output: No space left on device\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{print "x" > "/dev/stdout"; print "e" > "/dev/stderr"; PROCINFO["NONFATAL"]=1; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "e\nafter\n",
    );
    // Per-file policy: `-` covers its entry and plain output
    // after it; `/dev/stdout` covers plain output but not a `-`
    // print behind the fault, which is fatal `reason unknown`.
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["-","NONFATAL"]=1; print "hi" > "-"; print fflush("-") > "/dev/stderr"; print "a"; print "b"; print "[" ERRNO "]" > "/dev/stderr"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=0\n",
        "-1\n[]\nafter\n",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stdout","NONFATAL"]=1; print "hi"; print fflush("/dev/stdout") > "/dev/stderr"; print "a" > "-"; print "after" > "/dev/stderr"}' >/dev/full; echo rc=$?"#,
        "rc=2\n",
        "awk: cmd. line:1: warning: error writing standard output: No space left on device\n1\nawk: cmd. line:1: fatal: print to \"-\" failed: reason unknown\n",
    );
}

/// Standard error's entries share one indicator too: a fault met
/// through `/dev/stderr` under its policy stands for `/dev/fd/2`,
/// whose print behind it is fatal `reason unknown`, and closing
/// the entry clears `ERRNO` without clearing the fault itself.
/// Expected answers are gawk 5.2.1's, with the fatal message lost
/// to the failed stream.
#[cfg(unix)]
#[test]
fn awk_shared_stderr_indicator() {
    let d = fresh_dir("awk_shared_stderr");
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stderr","NONFATAL"]=1; print "x" > "/dev/stderr"; print "[" ERRNO "]"; print "y" > "/dev/fd/2"; print "after"}' 2>/dev/full; echo rc=$?"#,
        "[No space left on device]\nrc=2\n",
        "",
    );
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{PROCINFO["/dev/stderr","NONFATAL"]=1; print "x" > "/dev/stderr"; print close("/dev/stderr"), "[" ERRNO "]"; delete PROCINFO["/dev/stderr","NONFATAL"]; print "y" > "/dev/stderr"; print "after"}' 2>/dev/full; echo rc=$?"#,
        "0 []\nrc=2\n",
        "",
    );
}

/// Pipe output whose reader has closed: the pipe streams (#15),
/// so the broken pipe is fatal in the print, as gawk has it.
#[cfg(unix)]
#[test]
fn awk_pipe_output_broken_pipe_is_fatal() {
    let d = fresh_dir("awk_pipe_broken_pipe");
    awk_case_exact(
        &d,
        r#"awk 'BEGIN{for (i = 0; i < 20000; i++) print i | "head -c 10"; print "close=" close("head -c 10"); print "marker"}'; echo rc=$?"#,
        "0\n1\n2\n3\n4\nrc=2\n",
        "awk: cmd. line:1: fatal: print to \"head -c 10\" failed: Broken pipe\n",
    );
}

/// A `print` whose arguments are all fields of fixed index (F23)
/// splits the record once, up to the largest of them, instead of
/// resuming the split at every argument. Nothing observable may
/// change: the output order, fields past `NF`, `$0` alone or mixed
/// in, a record already split part-way, `NF` before and after, a
/// mutated record, and the redirect target evaluated after the
/// arguments. Anything that is not a fixed field — a dynamic index,
/// an assignment, an increment, a call, `NF` — keeps the old
/// argument-by-argument evaluation. Expected answers are gawk's on
/// the same files.
#[test]
fn awk_fixed_field_print_keeps_gawk_answers() {
    let d = fresh_dir("awk_fixed_field_print");
    std::fs::write(d.join("nums.txt"), "1 2 3 4 5 6 7 8 9 10 11 12 13\n10 20 30 40 50 60 70 80 90 100 110 120 130\n").unwrap();
    std::fs::write(d.join("short.txt"), "a b c\n\nx y\n").unwrap();
    std::fs::write(d.join("colon.txt"), "p:q:r:s\nt:u:v:w\n").unwrap();
    std::fs::write(d.join("char.txt"), "1a2A3a4\n5A6a7\n").unwrap();
    let bad = mismatches(
        &d,
        &[
            // Rising, falling, repeated and out of order.
            ("awk '{print $1,$5,$13}' nums.txt", "1 5 13\n10 50 130\n"),
            ("awk '{print $13,$5,$1}' nums.txt", "13 5 1\n130 50 10\n"),
            ("awk '{print $1,$13,$1,$13}' nums.txt", "1 13 1 13\n10 130 10 130\n"),
            // A low field read first, in the same statement or an
            // earlier print, then a print up to a high one: the
            // stopped split resumes to the largest field asked for.
            ("awk '{x=$1; print $2,$13}' nums.txt", "2 13\n20 130\n"),
            ("awk '{print $1; print $5,$13}' nums.txt", "1\n5 13\n10\n50 130\n"),
            // Past `NF`: a short record, an empty one, a field that
            // does not exist, and an index far past the end.
            ("awk '{print $1,$5,$3}' short.txt", "a  c\n  \nx  \n"),
            ("awk '{print $99,$1}' short.txt", " a\n \n x\n"),
            ("awk '{print $2,$1}' short.txt", "b a\n \ny x\n"),
            ("awk '{print $1,$1000000,$2}' nums.txt", "1  2\n10  20\n"),
            // A fractional index truncates, `$0.9` being `$0`.
            ("awk '{print $1.9,$2.9}' nums.txt", "1 2\n10 20\n"),
            ("awk '{print $0.9,$1}' nums.txt", "1 2 3 4 5 6 7 8 9 10 11 12 13 1\n10 20 30 40 50 60 70 80 90 100 110 120 130 10\n"),
            // `$0` alone, and mixed with fixed fields either way.
            ("awk '{print $0}' nums.txt", "1 2 3 4 5 6 7 8 9 10 11 12 13\n10 20 30 40 50 60 70 80 90 100 110 120 130\n"),
            ("awk '{print $0,$2}' nums.txt", "1 2 3 4 5 6 7 8 9 10 11 12 13 2\n10 20 30 40 50 60 70 80 90 100 110 120 130 20\n"),
            ("awk '{print $2,$0}' nums.txt", "2 1 2 3 4 5 6 7 8 9 10 11 12 13\n20 10 20 30 40 50 60 70 80 90 100 110 120 130\n"),
            ("awk '{print $0,$0}' short.txt", "a b c a b c\n \nx y x y\n"),
            // Not fixed fields: the old evaluation, in order. A
            // dynamic index, an increment in the index, an assignment
            // among the fields, a call that changes a field, `NF`.
            ("awk '{i=2; j=13; print $i,$j}' nums.txt", "2 13\n20 130\n"),
            ("awk '{i=1; print $(i++),$2,i}' nums.txt", "1 2 2\n10 20 2\n"),
            ("awk '{print $1,($2=\"x\"),$3}' nums.txt", "1 x 3\n10 x 30\n"),
            ("awk 'function f(){$2=\"z\"; return $2} {print $1,f(),$2}' nums.txt", "1 z z\n10 z z\n"),
            ("awk '{print $1,NF,$13}' nums.txt", "1 13 13\n10 13 130\n"),
            // `NF` after a partial split, after a fixed-field print
            // that stopped short of the end, and before one.
            ("awk '{x=$1; print NF,$13}' nums.txt", "13 13\n13 130\n"),
            ("awk '{print $1,$5; print NF}' nums.txt", "1 5\n13\n10 50\n13\n"),
            ("awk '{print NF; print $1,$13}' nums.txt", "13\n1 13\n13\n10 130\n"),
            // The record changed before the print: a set field and
            // the rebuilt `$0`, a new `$0` (also after a partial
            // split), `NF` shrunk and grown, a field set past `NF`.
            (
                "awk '{$2=\"x y\"; print $1,$2,$3,$0}' nums.txt",
                "1 x y 3 1 x y 3 4 5 6 7 8 9 10 11 12 13\n10 x y 30 10 x y 30 40 50 60 70 80 90 100 110 120 130\n",
            ),
            ("awk '{$0=\"p q r s\"; print $4,$1,$0}' nums.txt", "s p p q r s\ns p p q r s\n"),
            ("awk '{x=$1; $0=\"p q r\"; print $3,$1}' nums.txt", "r p\nr p\n"),
            ("awk '{NF=2; print $1,$3,$0}' nums.txt", "1  1 2\n10  10 20\n"),
            (
                "awk '{NF=14; print $14,$1,$0}' nums.txt",
                " 1 1 2 3 4 5 6 7 8 9 10 11 12 13 \n 10 10 20 30 40 50 60 70 80 90 100 110 120 130 \n",
            ),
            ("awk '{$15=\"z\"; print $13,$15,$14}' nums.txt", "13 z \n130 z \n"),
            // Redirected: a literal target reused record after
            // record, the same output appended to, and a target
            // computed per record.
            ("awk '{print $13,$1 > \"fx.txt\"}' nums.txt; cat fx.txt", "13 1\n130 10\n"),
            ("awk '{print $5,$1 > \"fx2.txt\"; print $13,$2 >> \"fx2.txt\"}' nums.txt; cat fx2.txt", "5 1\n13 2\n50 10\n130 20\n"),
            ("awk '{print $13,$1 > (\"fx\" NR \".txt\")}' nums.txt; cat fx1.txt fx2.txt", "13 1\n130 10\n"),
            // `OFS` and `ORS` as they stand for the print.
            ("awk 'BEGIN{OFS=\"-\"; ORS=\";\\n\"} {print $3,$1,$2}' nums.txt", "3-1-2;\n30-10-20;\n"),
            // Other separators: one character, each character, and a
            // regular expression, whose split is made whole.
            ("awk 'BEGIN{FS=\":\"} {print $3,$1,$4}' colon.txt", "r p s\nv t w\n"),
            ("awk 'BEGIN{FS=\"\"} {print $5,$1,$3}' short.txt", "c a b\n  \n x y\n"),
            ("awk 'BEGIN{FS=\"[a]\"} {print $4,$1}' char.txt", " 1\n 5A6\n"),
            // Grouped, signed and string indices are not the fixed
            // form, and `printf` is not this print: all as before.
            ("awk '{print ($1),($13)}' nums.txt", "1 13\n10 130\n"),
            ("awk '{print $+1,$2}' nums.txt", "1 2\n10 20\n"),
            ("awk '{print $\"2\",$1}' nums.txt", "2 1\n20 10\n"),
            ("awk '{printf \"%s %s\\n\",$13,$1}' nums.txt", "13 1\n130 10\n"),
            // A raw byte in a printed field, and in a plain string,
            // reaches the redirect file as that byte.
            ("awk 'BEGIN{$0=\"a\\xffb c\"; print $1,$2 > \"sb.txt\"}'; od -An -tx1 sb.txt", " 61 ff 62 20 63 0a\n"),
            ("awk 'BEGIN{print \"a\\xffb\" > \"sb2.txt\"}'; od -An -tx1 sb2.txt", " 61 ff 62 0a\n"),
        ],
    );
    assert!(bad.is_empty(), "{} of 42 differ:\n{}", bad.len(), bad.join("\n"));
}

/// A started program can read `<(…)`: it gets the path of a temporary file
/// holding the command's whole output, removed once the program ends, as
/// Windows programs cannot open `/dev/fd/N`; and `/dev/null` reaches it as
/// `NUL`, as Git Bash passes it. This is lajush's choice, not an
/// oracle answer: Git Bash passes `/proc/<pid>/fd/63`, which a Windows program
/// such as `findstr` cannot open either. Built-ins still read the pipe as it
/// fills.
#[test]
fn started_programs_read_process_substitutions() {
    let d = fresh_dir("psub");
    let temp = fresh_dir("psub_temp");
    let temp_text = temp.to_str().unwrap();
    // A started program of the system's own: findstr on Windows, grep elsewhere.
    #[cfg(windows)]
    let (find, exact, numbered) = ("findstr", "findstr /c:99999", "findstr /n . <(echo a) <(echo b) | cut -d: -f3-");
    #[cfg(unix)]
    let (find, exact, numbered) = ("/usr/bin/grep", "/usr/bin/grep -x 99999", "/usr/bin/grep -n . <(echo a) <(echo b) | cut -d: -f2-");
    let cases = [
        (format!("{find} . <(echo hi)"), "hi\n"),
        (format!("{exact} <(seq 1 100000)"), "99999\n"),
        (numbered.to_owned(), "1:a\n1:b\n"),
        ("cp <(echo hi) out.txt && cat out.txt".to_owned(), "hi\n"),
        ("head -1 <(seq 1 1000000)".to_owned(), "1\n"),
        (format!("seq 1 200000 | {find} . <(echo hi)"), "hi\n"),
        ("paste <(echo a) <(echo b)".to_owned(), "a\tb\n"),
        (format!("{find} x /dev/null; echo $?"), "1\n"),
        (format!("{find} . <(echo hi) & wait"), "hi\n"),
    ];
    let mut bad = Vec::new();
    for (script, want) in &cases {
        let (script, want) = (script.as_str(), *want);
        let o = lajush_env(&d, &["run", script], &[("TMP", temp_text), ("TEMP", temp_text)]);
        if (o.code, o.stdout.as_str(), o.stderr.as_str()) != (Some(0), want, "") {
            bad.push(format!("{script}\n  want: {want:?}\n  got:  {:?}", (o.code, o.stdout, o.stderr)));
        }
    }
    let left: Vec<_> = std::fs::read_dir(&*temp).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(bad.is_empty() && left.is_empty(), "{} of 9 differ:\n{}\nleft in the temporary folder: {left:?}", bad.len(), bad.join("\n"));
}

/// Bytes that are not UTF-8 stay those bytes inside the shell, as in bash:
/// from `$'...'` and `echo -e` to what `echo` and `printf` print. A program
/// run as a process (`basename` here) gets U+FFFD in their place, as today,
/// since a Windows command line is UTF-16 text; so do lajush's own builtins
/// other than `cut` and `tr` (the six others, named on one line here; `cut`
/// takes the bytes for `-d` and `-O`, and `tr` for its sets, checked by their
/// oracle rows), paths, globs, a command run by path and
/// the environment, as today.
#[test]
fn non_utf8_argument_bytes() {
    let d = fresh_dir("non_utf8_args");
    std::fs::write(d.join("no\u{FFFD}.txt"), b"hi\n").unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_lajush"), d.join("p\u{FFFD}.exe")).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_lajush"), d.join("p.exe")).unwrap();
    let f = r"$'no\x80.txt'";
    let builtins = format!("cat {f}; head -1 {f}; tail -1 {f}; grep h {f}; uniq {f}; wc -c {f}");
    let bad = mismatches(
        &d,
        &[
            (r"printf '%s' $'\x80' | od -An -tx1", " 80\n"),
            (r"echo -n $'\x80' | od -An -tx1", " 80\n"),
            (r"echo -e '\x80' | od -An -tx1", " 80 0a\n"),
            (r"printf '%s' $'\xe3\x80a' | od -An -tx1", " e3 80 61\n"),
            (r"printf '%s' $'\xc0\xff' | od -An -tx1", " c0 ff\n"),
            (r#"printf -v x '\x80'; printf '%s' "$x" | od -An -tx1"#, " 80\n"),
            (r#"y=$'\x80'; printf -v x '%s' "$y"; printf '%s' "$x" | od -An -tx1"#, " 80\n"),
            (r#"y=$'\x80'; printf '%s' "${y@E}" | od -An -tx1"#, " 80\n"),
            (r"basename $'a\x80' | od -An -tx1", " 61 ef bf bd 0a\n"),
            (r"basename $'a\xe3\x80' | od -An -tx1", " 61 ef bf bd 0a\n"),
            (builtins.as_str(), "hi\nhi\nhi\nhi\nhi\n3 no\u{FFFD}.txt\n"),
            (r"echo hi > $'o\x80.txt'; cat $'o\x80.txt'", "hi\n"),
            (r"[ -f $'no\x80.txt' ] && echo yes", "yes\n"),
            (r"echo $'no\x80'*.txt", "no\u{FFFD}.txt\n"),
            (r"printf '%s' $'zz\x80'* | od -An -tx1", " 7a 7a 80 2a\n"),
            (r"X=$'a\x80' printenv X | od -An -tx1", " 61 ef bf bd 0a\n"),
            (r"./p.exe run 'echo hi'", "hi\n"),
            (r"./$'p\x80.exe' run 'echo hi'", "hi\n"),
        ],
    );
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    for name in ["echo", "printf"] {
        let o = run("non_utf8_args_help", &format!("help -d {name}"));
        assert!(o.stdout.starts_with(&format!("{name} - ")) && !o.stdout.contains("bundled"), "{name}: {:?}", o.stdout);
    }
}

/// Bytes that are not UTF-8 round-trip through command substitution, here
/// strings, `read` and `mapfile`, as in bash; so do the UTF-8 bytes of the
/// characters the shell uses to stand in for them (`f4 8f ba 80` here).
#[test]
fn non_utf8_round_trips() {
    let d = fresh_dir("non_utf8_trips");
    std::fs::write(d.join("raw.txt"), b"a\x80b\n").unwrap();
    std::fs::write(d.join("stand_in.txt"), b"\xf4\x8f\xba\x80\n").unwrap();
    let bad = mismatches(
        &d,
        &[
            (r#"x=$(echo $'\x80'); printf '%s' "$x" | od -An -tx1"#, " 80\n"),
            (r#"read -r x <<< $'\x80'; printf '%s' "$x" | od -An -tx1"#, " 80\n"),
            (r#"read -r x < raw.txt; printf '%s' "$x" | od -An -tx1"#, " 61 80 62\n"),
            (r#"mapfile -t a < raw.txt; printf '%s' "${a[0]}" | od -An -tx1"#, " 61 80 62\n"),
            (r#"x=$(cat raw.txt); echo "status $?"; printf '%s' "$x" | od -An -tx1"#, "status 0\n 61 80 62\n"),
            (r#"x=$(cat stand_in.txt); printf '%s' "$x" | od -An -tx1"#, " f4 8f ba 80\n"),
            (r#"read -r x < stand_in.txt; printf '%s' "$x" | od -An -tx1"#, " f4 8f ba 80\n"),
        ],
    );
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Commands now built in natively have no bundled copy left to run as
/// `lajush <name>`: the name is unknown there.
#[test]
fn replaced_bundled_copies_are_gone() {
    for name in ["wc", "tail", "uniq", "cut", "tr", "sort", "ls"] {
        let o = lajush_in(&fresh_dir(&format!("gone_{name}")), &[name, "--version"]);
        assert_eq!(o.code, Some(2), "{name}: {:?}", o.stdout);
        assert!(o.stderr.contains("usage: lajush"), "{name}: {:?}", o.stderr);
    }
}

#[test]
fn unknown_first_argument_prints_usage() {
    let o = lajush_in(&fresh_dir("unknown_arg"), &["nosuch"]);
    assert_eq!(o.code, Some(2));
    assert!(o.stderr.contains("usage: lajush"));
}

#[test]
fn short_descriptions_are_one_line_each() {
    let o = run("help_d", "help -d ls find cat echo");
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    let names: Vec<_> = o.stdout.lines().map(|l| l.split(" - ").next().unwrap_or_default()).collect();
    assert_eq!(names, ["ls", "find", "cat", "echo"], "{:?}", o.stdout);
}

// ---- in-process `cat`: behaves like the bundled `lajush cat`, except for ----
// ---- the deliberate differences its tests name                          ----

#[test]
fn cat_runs_in_process() {
    let o = run("cat_help", "help -d cat");
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    assert!(o.stdout.starts_with("cat - ") && !o.stdout.contains("bundled"), "{:?}", o.stdout);
}

/// Files covering line endings, binary bytes and awkward names.
fn cat_fixture(name: &str) -> TempDir {
    let d = fresh_dir(name);
    std::fs::create_dir(d.join("sub")).unwrap();
    for (file, bytes) in [
        ("a.txt", &b"alpha\n"[..]),
        ("b.txt", b"beta"),
        ("empty.txt", b""),
        ("crlf.txt", b"x\r\ny\r\n"),
        ("bin.dat", b"\0\xff\xfe\n\0z"),
        ("a b.txt", b"spaced\n"),
        ("-n", b"dash-n\n"),
        ("sub/f.txt", b"SUB\n"),
        ("blanks.txt", b"\n\na\n\n\n\nb\n\n"),
        ("cr.txt", b"x\ry\r"),
        ("tabs.txt", b"\ta\tb\t\n"),
    ] {
        std::fs::write(d.join(file), bytes).unwrap();
    }
    std::fs::write(d.join("all.dat"), (0..=255u8).collect::<Vec<_>>()).unwrap();
    d
}

/// A missing file is reported with the POSIX wording agents expect (the
/// bundled copy used the Windows text) and skipped; usage errors name the
/// option and print nothing.
#[test]
fn cat_reports_missing_files_and_bad_options() {
    let d = cat_fixture("cat_errors");
    let o = lajush_in(&d, &["run", r"cat a.txt nope 'no pe' sub\nope.txt b.txt"]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(1), "alpha\nbeta"), "stderr: {}", o.stderr);
    // An unquoted backslash is a Windows path's on Windows, bash's elsewhere.
    let sub = if cfg!(windows) { r"sub\nope.txt" } else { "subnope.txt" };
    assert_eq!(
        o.stderr,
        format!("cat: nope: No such file or directory\ncat: 'no pe': No such file or directory\ncat: {sub}: No such file or directory\n")
    );
    for (script, named) in [("cat -x a.txt", "-- 'x'"), ("cat --foo a.txt", "'--foo'"), ("cat --num a.txt", "'--num'")] {
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str()), (Some(1), ""), "{script}: stderr {}", o.stderr);
        assert!(o.stderr.starts_with("cat: ") && o.stderr.contains(named), "{script}: {:?}", o.stderr);
    }
}

/// Asserts that `lajush run <script>` in `dir` gives the same status, stdout
/// bytes and stderr as the bundled `lajush cat <args>` in `bundled_dir`.
fn assert_same_as_bundled(dir: &Path, script: &str, bundled_dir: &Path, args: &[&str], stdin: Option<&[u8]>) {
    assert_same_as_bundled_command(dir, script, bundled_dir, "cat", args, stdin);
}

/// Asserts that `lajush run <script>` in `dir` gives the same status, stdout
/// bytes and stderr as the bundled `lajush <command> <args>` in `bundled_dir`.
fn assert_same_as_bundled_command(dir: &Path, script: &str, bundled_dir: &Path, command: &str, args: &[&str], stdin: Option<&[u8]>) {
    let ours = lajush_raw(dir, &["run", script], &[], stdin);
    let theirs = lajush_raw(bundled_dir, &[&[command], args].concat(), &[], stdin);
    assert_eq!(ours.code, theirs.code, "{script}: status");
    assert_eq!(ours.stdout, theirs.stdout, "{script}: stdout");
    assert_eq!(String::from_utf8_lossy(&ours.stderr), String::from_utf8_lossy(&theirs.stderr), "{script}: stderr");
}

#[test]
fn cat_matches_bundled_cat() {
    let d = cat_fixture("cat_diff");
    for (script, args) in [
        ("cat a.txt", &["a.txt"][..]),
        ("cat a.txt b.txt empty.txt crlf.txt bin.dat", &["a.txt", "b.txt", "empty.txt", "crlf.txt", "bin.dat"]),
        ("cat b.txt", &["b.txt"]),
        ("cat sub", &["sub"]),
        ("cat a.txt sub b.txt", &["a.txt", "sub", "b.txt"]),
        ("cat -- -n", &["--", "-n"]),
        ("cat 'a b.txt'", &["a b.txt"]),
        // bash's backslash on Unix: the file `subf.txt`.
        (r"cat sub\f.txt", &[if cfg!(windows) { r"sub\f.txt" } else { "subf.txt" }]),
        ("cat -n a.txt b.txt", &["-n", "a.txt", "b.txt"]),
        ("cat -A crlf.txt", &["-A", "crlf.txt"]),
        ("cat -n a.txt crlf.txt bin.dat b.txt a.txt", &["-n", "a.txt", "crlf.txt", "bin.dat", "b.txt", "a.txt"]),
        ("cat -b blanks.txt", &["-b", "blanks.txt"]),
        ("cat -nb blanks.txt", &["-nb", "blanks.txt"]),
        ("cat -s blanks.txt", &["-s", "blanks.txt"]),
        ("cat -sn blanks.txt blanks.txt", &["-sn", "blanks.txt", "blanks.txt"]),
        ("cat -E crlf.txt cr.txt", &["-E", "crlf.txt", "cr.txt"]),
        ("cat -n cr.txt", &["-n", "cr.txt"]),
        ("cat cr.txt b.txt", &["cr.txt", "b.txt"]),
        ("cat -T tabs.txt", &["-T", "tabs.txt"]),
        ("cat -v bin.dat all.dat", &["-v", "bin.dat", "all.dat"]),
        ("cat -A all.dat", &["-A", "all.dat"]),
        ("cat -e tabs.txt crlf.txt", &["-e", "tabs.txt", "crlf.txt"]),
        ("cat -t tabs.txt crlf.txt", &["-t", "tabs.txt", "crlf.txt"]),
        ("cat -u a.txt", &["-u", "a.txt"]),
        ("cat a.txt -n b.txt", &["a.txt", "-n", "b.txt"]),
        ("cat --number --show-e a.txt", &["--number", "--show-e", "a.txt"]),
        ("cat -n 'a b.txt' -- -n", &["-n", "a b.txt", "--", "-n"]),
    ] {
        assert_same_as_bundled(&d, script, &d, args, None);
    }
    for (script, args) in [("cat -n", &["-n"][..]), ("cat -A - a.txt", &["-A", "-", "a.txt"]), ("cat -s", &["-s"])] {
        assert_same_as_bundled(&d, script, &d, args, Some(b"x\r\n\n\n\ty\x01\n"));
    }
    let sub = d.join("sub");
    assert_same_as_bundled(&d, "cd sub && cat f.txt", &sub, &["f.txt"], None);
    assert_same_as_bundled(&d, "( cd sub; cat f.txt )", &sub, &["f.txt"], None);
    let input = b"in1\r\nin2\0\xff";
    assert_same_as_bundled(&d, "cat", &d, &[], Some(input));
    assert_same_as_bundled(&d, "cat -", &d, &["-"], Some(input));
    assert_same_as_bundled(&d, "cat a.txt - b.txt", &d, &["a.txt", "-", "b.txt"], Some(input));
}

#[test]
fn cat_reads_and_feeds_pipes() {
    let d = fresh_dir("cat_pipes");
    let line = format!("{}\n", "a".repeat(99));
    let big = line.repeat(10 * 1024 * 1024 / line.len());
    std::fs::write(d.join("big.txt"), &big).unwrap();
    std::fs::write(d.join("a.txt"), "alpha\n").unwrap();
    let o = lajush_in(&d, &["run", "cat big.txt | cat | wc -c"]);
    assert_eq!((o.code, o.stdout.trim()), (Some(0), big.len().to_string().as_str()), "stderr: {}", o.stderr);
    let o = lajush_in(&d, &["run", "printf 'p\\n' | cat a.txt -"]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "alpha\np\n"), "stderr: {}", o.stderr);
    let o = lajush_in(&d, &["run", "x=$(cat big.txt); echo ${#x}"]);
    assert_eq!((o.code, o.stdout.trim()), (Some(0), (big.len() - 1).to_string().as_str()), "stderr: {}", o.stderr);
    // The reader leaving early ends `cat` quietly, with the status bash gives a program `SIGPIPE` ended.
    let o = lajush_in(&d, &["run", "set -o pipefail; cat big.txt | head -n 1; echo status=$?"]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), format!("{line}status=141\n").as_str(), ""));
    // The same through the line-showing path, which buffers its output.
    let start = Instant::now();
    let o = lajush_in(&d, &["run", "set -o pipefail; cat -n big.txt | head -n 1; echo status=$?"]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), format!("     1\t{line}status=141\n").as_str(), ""));
    assert!(start.elapsed() < Duration::from_secs(5), "took {:?}", start.elapsed());
}

#[test]
fn cat_output_comes_before_the_next_command() {
    let d = fresh_dir("cat_order");
    std::fs::write(d.join("b.txt"), "beta").unwrap();
    let (echo, nl) = system_echo();
    let o = lajush_in(&d, &["run", &format!("cat b.txt; {echo} X")]);
    assert_eq!((o.code, o.stdout), (Some(0), format!("betaX{nl}")), "stderr: {}", o.stderr);
}

#[test]
fn cat_reads_heredocs_and_herestrings() {
    let d = fresh_dir("cat_heredoc");
    let o = lajush_in(&d, &["run", "cat <<'EOF'\nline1 $HOME\nline2\nEOF"]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "line1 $HOME\nline2\n"), "stderr: {}", o.stderr);
    let o = lajush_in(&d, &["run", "cat > out.txt <<'EOF'\no1\n\to2\nEOF"]);
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    assert_eq!(std::fs::read(d.join("out.txt")).unwrap(), b"o1\n\to2\n");
    let o = lajush_in(&d, &["run", "cat <<< text"]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "text\n"), "stderr: {}", o.stderr);
}

#[test]
fn cat_refuses_to_append_a_file_to_itself() {
    let d = fresh_dir("cat_self");
    std::fs::write(d.join("f"), "hello\n").unwrap();
    for script in ["cat f >> f", "cat < f >> f", "cat - < f >> f"] {
        let o = lajush_in(&d, &["run", script]);
        assert_eq!(o.code, Some(1), "{script}: stderr {}", o.stderr);
        assert!(o.stderr.contains("input file is output file"), "{script}: {}", o.stderr);
        assert_eq!(std::fs::read_to_string(d.join("f")).unwrap(), "hello\n", "{script}");
    }
    let o = lajush_in(&d, &["run", "cat f > g && cat g"]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "hello\n"), "stderr: {}", o.stderr);
}

// ---- in-process `head`: behaves like the bundled `lajush head`, except for ----
// ---- the deliberate differences its tests name                            ----

#[test]
fn head_runs_in_process() {
    let o = run("head_help", "help -d head");
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    assert!(o.stdout.starts_with("head - ") && !o.stdout.contains("bundled"), "{:?}", o.stdout);
}

/// Files for `head`: more than ten lines, no final line end, CRLF, binary.
fn head_fixture(name: &str) -> TempDir {
    let d = fresh_dir(name);
    std::fs::create_dir(d.join("sub")).unwrap();
    let lines: Vec<u8> = (1..=25).flat_map(|i| format!("line {i}\n").into_bytes()).collect();
    for (file, bytes) in [
        ("lines.txt", &lines[..]),
        ("nonl.txt", b"one\ntwo\nthree"),
        ("crlf.txt", b"x\r\ny\r\nz\r\n"),
        ("bin.dat", b"\0\xff\n\xfe\n\0z"),
        ("empty.txt", b""),
        ("a b.txt", b"spaced\n"),
        ("-5", b"dash-five\n"),
    ] {
        std::fs::write(d.join(file), bytes).unwrap();
    }
    d
}

#[test]
fn head_matches_bundled_head() {
    let d = head_fixture("head_diff");
    for (script, args) in [
        // Forms that run in process.
        ("head lines.txt", &["lines.txt"][..]),
        ("head -5 lines.txt", &["-5", "lines.txt"]),
        ("head -0 lines.txt", &["-0", "lines.txt"]),
        ("head -05 lines.txt", &["-05", "lines.txt"]),
        ("head -100 lines.txt", &["-100", "lines.txt"]),
        ("head -n 3 lines.txt", &["-n", "3", "lines.txt"]),
        ("head -n3 lines.txt", &["-n3", "lines.txt"]),
        ("head -c 7 lines.txt", &["-c", "7", "lines.txt"]),
        ("head -c7 lines.txt", &["-c7", "lines.txt"]),
        ("head -c 0 lines.txt", &["-c", "0", "lines.txt"]),
        ("head -c 100000 lines.txt", &["-c", "100000", "lines.txt"]),
        ("head -2 nonl.txt", &["-2", "nonl.txt"]),
        ("head -3 nonl.txt", &["-3", "nonl.txt"]),
        ("head -2 crlf.txt", &["-2", "crlf.txt"]),
        ("head -2 bin.dat", &["-2", "bin.dat"]),
        ("head -c 3 bin.dat", &["-c", "3", "bin.dat"]),
        ("head -3 empty.txt", &["-3", "empty.txt"]),
        ("head 'a b.txt'", &["a b.txt"]),
        ("head -- -5", &["--", "-5"]),
        ("head -2 -- lines.txt", &["-2", "--", "lines.txt"]),
        // Forms that go to the bundled copy.
        ("head nope", &["nope"]),
        ("head sub", &["sub"]),
        ("head -5 lines.txt -n 1", &["-5", "lines.txt", "-n", "1"]),
        ("head -n 2 -c 3 lines.txt", &["-n", "2", "-c", "3", "lines.txt"]),
        ("head -n -2 lines.txt", &["-n", "-2", "lines.txt"]),
        ("head -n +2 lines.txt", &["-n", "+2", "lines.txt"]),
        ("head -c 1K lines.txt", &["-c", "1K", "lines.txt"]),
        ("head -n 99999999999999999999999 lines.txt", &["-n", "99999999999999999999999", "lines.txt"]),
        ("head -n x lines.txt", &["-n", "x", "lines.txt"]),
        ("head -q lines.txt", &["-q", "lines.txt"]),
        ("head -v lines.txt", &["-v", "lines.txt"]),
        ("head -3 lines.txt nonl.txt", &["-3", "lines.txt", "nonl.txt"]),
        ("head -n -1 nonl.txt", &["-n", "-1", "nonl.txt"]),
        ("head -n -3 nonl.txt", &["-n", "-3", "nonl.txt"]),
        ("head -n -0 lines.txt", &["-n", "-0", "lines.txt"]),
        ("head -n -24 lines.txt", &["-n", "-24", "lines.txt"]),
        ("head -c -3 lines.txt", &["-c", "-3", "lines.txt"]),
        ("head -c -1000 lines.txt", &["-c", "-1000", "lines.txt"]),
        ("head --bytes=-5 crlf.txt", &["--bytes=-5", "crlf.txt"]),
        ("head --lines=2 lines.txt", &["--lines=2", "lines.txt"]),
        ("head --lin 2 lines.txt", &["--lin", "2", "lines.txt"]),
        ("head -5c lines.txt", &["-5c", "lines.txt"]),
        ("head -1k lines.txt", &["-1k", "lines.txt"]),
        ("head -2q lines.txt nonl.txt", &["-2q", "lines.txt", "nonl.txt"]),
        ("head -2v lines.txt", &["-2v", "lines.txt"]),
        ("head -n K lines.txt", &["-n", "K", "lines.txt"]),
        ("head -c 3Q lines.txt", &["-c", "3Q", "lines.txt"]),
        ("head -c 1kB lines.txt", &["-c", "1kB", "lines.txt"]),
        ("head -qv lines.txt nonl.txt", &["-qv", "lines.txt", "nonl.txt"]),
        ("head -vq lines.txt nonl.txt", &["-vq", "lines.txt", "nonl.txt"]),
        ("head -v lines.txt nope sub empty.txt", &["-v", "lines.txt", "nope", "sub", "empty.txt"]),
        ("head -0 sub nonl.txt", &["-0", "sub", "nonl.txt"]),
        ("head -z -n 1 bin.dat", &["-z", "-n", "1", "bin.dat"]),
        ("head -z -n -1 bin.dat", &["-z", "-n", "-1", "bin.dat"]),
        // Not `head -2 lines.txt -`: GNU quotes the stdin header
        // (`==> 'standard input' <==`) and uutils does not; GNU's own answer
        // is in tests/oracle/head.json.
        // Names in messages, quoted as GNU tools quote them.
        ("head \"it's\"", &["it's"]),
        ("head 'no pe'", &["no pe"]),
        ("head 'a$b'", &["a$b"]),
        ("head 'say\"hi'", &["say\"hi"]),
    ] {
        assert_same_as_bundled_command(&d, script, &d, "head", args, None);
    }
    let input = b"in1\r\nin2\nin3\0\xff\nin4";
    for (script, args) in [
        ("head", &[][..]),
        ("head -2", &["-2"]),
        ("head -n 1 -", &["-n", "1", "-"]),
        ("head -c 6", &["-c", "6"]),
        ("head -9", &["-9"]),
        ("head -n -1", &["-n", "-1"]),
        ("head -c -4", &["-c", "-4"]),
        // Not `head -v -n 1` nor `head -1 - lines.txt`: GNU quotes the
        // stdin header and uutils does not (see tests/oracle/head.json).
    ] {
        assert_same_as_bundled_command(&d, script, &d, "head", args, Some(input));
    }
}

#[test]
fn head_stops_its_writer_early() {
    let d = fresh_dir("head_early");
    let line = format!("{}\n", "a".repeat(99));
    std::fs::write(d.join("big.txt"), line.repeat(10 * 1024 * 1024 / line.len())).unwrap();
    for (script, want) in [("yes | head -1", "y\n".to_string()), ("cat big.txt | head -2", line.repeat(2))] {
        let start = Instant::now();
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str()), (Some(0), want.as_str()), "{script}: stderr {}", o.stderr);
        assert!(start.elapsed() < Duration::from_secs(5), "{script} took {:?}", start.elapsed());
    }
}

#[test]
fn head_reports_a_closed_reader_like_the_bundled_head() {
    let d = fresh_dir("head_closed");
    let line = format!("{}\n", "a".repeat(99));
    std::fs::write(d.join("big.txt"), line.repeat(10 * 1024 * 1024 / line.len())).unwrap();
    let o = lajush_in(&d, &["run", "head -c 100000000 big.txt | true; echo \"st=${PIPESTATUS[0]}\""]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "st=1\n"), "stderr: {}", o.stderr);
    assert!(o.stderr.starts_with("head: error writing 'standard output': "), "{:?}", o.stderr);
    assert_eq!(o.stderr.lines().count(), 1, "{:?}", o.stderr);
}

/// stdin that is a regular file is left just after what `head` printed, as
/// GNU `head` leaves it, so the next reader goes on from there. (The bundled
/// copy read it all, leaving nothing.)
#[test]
fn head_leaves_regular_file_stdin_after_what_it_printed() {
    let d = head_fixture("head_stdin_file");
    for (script, want) in [
        ("{ head -2; head -2; } < lines.txt", "line 1\nline 2\nline 3\nline 4\n"),
        ("{ head -c 3; head -1; } < lines.txt", "line 1\n"),
        ("{ head -1; cat; } < nonl.txt", "one\ntwo\nthree"),
        ("{ head -n -24; head -1; } < lines.txt", "line 1\nline 2\n"),
        ("{ head -c -170; head -1; } < lines.txt", "line 1\nline 2\nline 3\nline 4\n"),
        ("head -1 - < lines.txt", "line 1\n"),
    ] {
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str()), (Some(0), want), "{script}: stderr {}", o.stderr);
    }
}

/// Usage errors name the problem, print nothing on standard output and
/// fail, before any file is read.
#[test]
fn head_usage_errors_name_the_problem() {
    let d = head_fixture("head_usage");
    for (script, named) in [
        ("head -n", "-- 'n'"),
        ("head -x lines.txt", "-- 'x'"),
        ("head --foo lines.txt", "'--foo'"),
        ("head -5x lines.txt", "-- x"),
        ("head lines.txt -3", "-- '3'"),
        ("head --quiet=1 lines.txt", "'--quiet'"),
    ] {
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str()), (Some(1), ""), "{script}: stderr {}", o.stderr);
        assert!(o.stderr.starts_with("head: ") && o.stderr.contains(named), "{script}: {:?}", o.stderr);
    }
    let o = lajush_in(&d, &["run", "head --help"]);
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    assert!(o.stdout.starts_with("Usage: head "), "{:?}", o.stdout);
}

// ---- in-process `grep`: GNU grep's behaviour, checked against literal ----
// ---- expectations (there is no bundled grep to compare with)           ----

#[test]
fn grep_runs_in_process() {
    let o = run("grep_help", "help -d grep");
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    assert!(o.stdout.starts_with("grep - "), "{:?}", o.stdout);
}

/// Files for `grep`: words, regex characters, CRLF, UTF-8, no final newline.
fn grep_fixture(name: &str) -> TempDir {
    let d = fresh_dir(name);
    std::fs::create_dir(d.join("sub")).unwrap();
    for (file, bytes) in [
        ("a.txt", &b"apple\nBanana\ncherry pie\napple pie\n\nfoo@bar\nx @foo\n"[..]),
        ("b.txt", b"one\ntwo\nthree"),
        ("crlf.txt", b"abc\r\nabd\r\n"),
        ("utf8.txt", "caf\u{e9}\nna\u{ef}ve\nCAF\u{c9}\n".as_bytes()),
        ("re.txt", b"a+b\na(b)\nab\naab\na{2}\nabcd\n"),
        ("wide.txt", "ab\u{e9}\na b \u{e9}\n".as_bytes()),
    ] {
        std::fs::write(d.join(file), bytes).unwrap();
    }
    d
}

#[test]
fn grep_selects_lines_as_gnu_grep_does() {
    let d = grep_fixture("grep_lines");
    for (script, want, code) in [
        ("grep apple a.txt", "apple\napple pie\n", 0),
        ("grep -n pie a.txt", "3:cherry pie\n4:apple pie\n", 0),
        ("grep -c a a.txt", "4\n", 0),
        ("grep -v a a.txt", "cherry pie\n\nx @foo\n", 0),
        ("grep -vc a a.txt", "3\n", 0),
        ("grep -i APPLE a.txt", "apple\napple pie\n", 0),
        ("grep -i banana a.txt", "Banana\n", 0),
        ("grep -w pie a.txt", "cherry pie\napple pie\n", 0),
        ("grep -w '@foo' a.txt", "x @foo\n", 0),
        ("grep -w app a.txt", "", 1),
        ("grep -x apple a.txt", "apple\n", 0),
        ("grep -xF ab re.txt", "ab\n", 0),
        ("grep -o 'p[a-z]*' a.txt", "pple\npie\npple\npie\n", 0),
        ("grep -ow pie a.txt", "pie\npie\n", 0),
        // -o prints the longest match, as POSIX asks.
        ("grep -oE 'a|ab|abc' re.txt", "a\na\nab\na\nab\na\nabc\n", 0),
        // ... also on lines with non-ASCII text, and with word assertions.
        ("grep -oE '\\<(a|ab)' wide.txt", "ab\na\n", 0),
        ("grep -owE 'a|a b' wide.txt", "a b\n", 0),
        // ... even when the first alternative matches the empty string.
        ("echo a | grep -oE 'x*|a'", "a\n", 0),
        ("echo ab | grep -oE '(x)?|ab'", "ab\n", 0),
        // BRE: + ( ) { } are literal unless escaped.
        ("grep 'a+b' re.txt", "a+b\n", 0),
        ("grep 'a\\+b' re.txt", "ab\naab\nabcd\n", 0),
        ("grep 'a(b)' re.txt", "a(b)\n", 0),
        ("grep 'a{2}' re.txt", "a{2}\n", 0),
        ("grep 'a\\{2\\}' re.txt", "aab\n", 0),
        ("grep 'p\\|B' a.txt", "apple\nBanana\ncherry pie\napple pie\n", 0),
        // ERE.
        ("grep -E 'a+b' re.txt", "ab\naab\nabcd\n", 0),
        ("grep -E 'a\\(b\\)' re.txt", "a(b)\n", 0),
        ("grep -E 'a{2}' re.txt", "aab\n", 0),
        ("grep -E '^(ab|abcd)$' re.txt", "ab\nabcd\n", 0),
        // -F and several patterns.
        ("grep -F 'a(b)' re.txt", "a(b)\n", 0),
        ("grep -F -e ab -e '{2' re.txt", "ab\naab\na{2}\nabcd\n", 0),
        ("grep -e apple -e cherry a.txt", "apple\ncherry pie\napple pie\n", 0),
        ("grep \"$(printf 'one\\ntwo')\" b.txt", "one\ntwo\n", 0),
        // Words, classes and anchors.
        ("grep '\\<pie' a.txt", "cherry pie\napple pie\n", 0),
        ("grep 'e\\>' a.txt", "apple\ncherry pie\napple pie\n", 0),
        ("grep '[[:upper:]]' a.txt", "Banana\n", 0),
        ("grep '[]x]' a.txt", "x @foo\n", 0),
        ("grep -c '[\\]' a.txt", "0\n", 1),
        ("grep -c '' b.txt", "3\n", 0),
        ("grep -n '' b.txt", "1:one\n2:two\n3:three\n", 0),
        // A match never crosses a line end; $ sees the \r of a CRLF line.
        ("printf 'a\\nc\\n' | grep 'a[^b]*c'", "", 1),
        ("grep 'abc$' crlf.txt", "", 1),
        ("grep -c 'ab.' crlf.txt", "2\n", 0),
        // UTF-8: . is one character; -i folds beyond ASCII.
        ("grep -c '^.....$' utf8.txt", "1\n", 0),
        ("grep -i 'CAF\u{c9}' utf8.txt", "caf\u{e9}\nCAF\u{c9}\n", 0),
        // Several files, names and counts.
        ("grep -n o a.txt b.txt", "a.txt:6:foo@bar\na.txt:7:x @foo\nb.txt:1:one\nb.txt:2:two\n", 0),
        ("grep -h o a.txt b.txt", "foo@bar\nx @foo\none\ntwo\n", 0),
        ("grep -H apple a.txt", "a.txt:apple\na.txt:apple pie\n", 0),
        ("grep -c o a.txt b.txt", "a.txt:2\nb.txt:2\n", 0),
        ("grep -l pie a.txt b.txt", "a.txt\n", 0),
        ("grep -L pie a.txt b.txt", "b.txt\n", 0),
        // -l and -L win over -c, in either order.
        ("grep -lc pie a.txt b.txt", "a.txt\n", 0),
        ("grep -cl pie a.txt b.txt", "a.txt\n", 0),
        ("grep -Lc pie a.txt b.txt", "b.txt\n", 0),
        // -L succeeds when a line is selected, not when a file is listed
        // (GNU grep 3.5 NEWS: the 3.2-3.4 rule was reverted).
        ("grep -L pie b.txt", "b.txt\n", 1),
        ("grep -L pie a.txt", "", 0),
        ("grep -q -L pie b.txt", "", 1),
        ("grep -q apple a.txt", "", 0),
        ("grep -q zzz a.txt", "", 1),
        ("grep -m 1 apple a.txt", "apple\n", 0),
        ("grep -c x b.txt", "0\n", 1),
        ("printf 'x\\ny\\n' | grep -n y", "2:y\n", 0),
        ("printf 'x\\n' | grep -H x", "(standard input):x\n", 0),
        ("printf 'x\\n' | grep -c x - b.txt", "(standard input):1\nb.txt:0\n", 0),
        // Back-references: what the group matched, again.
        ("printf 'aa\\nab\\nabab\\n' | grep '\\(.\\)\\1'", "aa\n", 0),
        ("printf 'abab\\nabba\\n' | grep -E '(ab)\\1'", "abab\n", 0),
        ("printf 'xAa\\nxa\\n' | grep -i '\\(a\\)\\1'", "xAa\n", 0),
        ("printf 'x abcabc y\\n' | grep -o '\\(abc\\)\\1'", "abcabc\n", 0),
        ("printf 'the the\\nthe then\\n' | grep -w '\\(the\\) \\1'", "the the\n", 0),
        ("printf 'aa\\nbb\\ncd\\n' | grep -c '\\(.\\)\\1'", "2\n", 0),
        ("printf 'aa\\nbb\\ncd\\n' | grep -v -e '\\(.\\)\\1' -e x", "cd\n", 0),
    ] {
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str()), (Some(code), want), "{script}: stderr {}", o.stderr);
        assert_eq!(o.stderr, "", "{script}");
    }
}

/// File and pattern errors: status 2, the problem named on stderr; -s hides
/// file errors but not the status; -q with a match succeeds anyway.
#[test]
fn grep_reports_errors_as_gnu_grep_does() {
    let d = grep_fixture("grep_errors");
    for (script, want, stderr, code) in [
        ("grep apple nope", "", "grep: nope: No such file or directory\n", 2),
        ("grep apple sub", "", "grep: sub: Is a directory\n", 2),
        ("grep -s apple nope a.txt", "a.txt:apple\na.txt:apple pie\n", "", 2),
        ("grep -q apple nope a.txt", "", "grep: nope: No such file or directory\n", 0),
        ("grep -E 'a(' a.txt", "", "grep: Unmatched ( or \\(\n", 2),
        ("grep 'a\\(' a.txt", "", "grep: Unmatched ( or \\(\n", 2),
        ("grep '\\1\\(a\\)' a.txt", "", "grep: Invalid back reference\n", 2),
        ("grep '[a' a.txt", "", "grep: Unmatched [, [^, [:, [., or [=\n", 2),
        ("grep '[[:foo:]]' a.txt", "", "grep: Invalid character class name\n", 2),
        ("grep -E 'a{2,1}' a.txt", "", "grep: Invalid content of \\{\\}\n", 2),
        // A class written without its outer brackets.
        ("grep '[:space:]' a.txt", "", "grep: character class syntax is [[:space:]], not [:space:]\n", 2),
        ("grep -E '[^:a:]' a.txt", "", "grep: character class syntax is [[:space:]], not [:space:]\n", 2),
        ("printf ':a\\n' | grep '[:a-z:]'", ":a\n", "", 0),
        ("printf ':a\\n' | grep '[:a:b]'", ":a\n", "", 0),
        // ERE warns of a repetition with nothing before it but anchors, once
        // per operator, even with -s or -q; it makes ^ and $ optional and is
        // ignored after a word assertion. BRE reads such a * as itself.
        ("printf 'ba\\n*a\\na\\n' | grep -E '\\<*a'", "*a\na\n", "grep: warning: * at start of expression\n", 0),
        ("printf 'ba\\n*a\\na\\n' | grep -E '^*a'", "ba\n*a\na\n", "grep: warning: * at start of expression\n", 0),
        ("printf 'ba\\n*a\\na\\n' | grep -E 'a\\>*'", "ba\n*a\na\n", "", 0),
        ("printf 'ba\\n*a\\na\\n' | grep '\\<*a'", "", "", 1),
        (
            "printf 'a*b\\n' | grep -E -e '*a' -e '+b'",
            "a*b\n",
            "grep: warning: * at start of expression\ngrep: warning: + at start of expression\n",
            0,
        ),
        (
            "printf 'a*b\\n' | grep -E '(*a)|x|{1}b'",
            "a*b\n",
            "grep: warning: * at start of expression\ngrep: warning: {...} at start of expression\n",
            0,
        ),
        ("printf 'a*b\\n' | grep -sqE '?a'", "", "grep: warning: ? at start of expression\n", 0),
        ("printf 'a\\n' | grep -E '()*a'", "a\n", "", 0),
        // An error is reported alone.
        ("printf 'a\\n' | grep -E -e '*a' -e 'a('", "", "grep: Unmatched ( or \\(\n", 2),
    ] {
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(code), want, stderr), "{script}");
    }
    let o = lajush_in(&d, &["run", &format!("{OWN_TOOLS}grep --foo x a.txt")]);
    assert_eq!((o.code, o.stdout.as_str()), (Some(2), ""), "stderr {}", o.stderr);
    assert!(o.stderr.starts_with("grep: ") && o.stderr.contains("'--foo'"), "{:?}", o.stderr);
}

/// grep passes on what it found in a pipe before the pipe ends: the writer
/// reads grep's output file while still writing. The writer waits for the
/// file to hold grep's output instead of sleeping a fixed second: grep's
/// `> seen.txt` is only opened when the pipeline's spawn loop reaches grep,
/// and on a loaded runner that can take longer than a second to happen, so a
/// fixed sleep flakes (run 48971642597: `cat: seen.txt: No such file or
/// directory`). Waiting on the file keeps the test's point: grep's output is
/// read while the pipe is still open, and grep flushes each block it finds
/// (src/grep.rs `input`, "Pass on what this block found"), so a non-empty
/// file already holds `hit`.
#[test]
fn grep_passes_pipe_output_on_as_it_comes() {
    let d = fresh_dir("grep_streams");
    let o = lajush_in(
        &d,
        &[
            "run",
            "{ echo hit; for _ in $(seq 1 50); do [ -s seen.txt ] && break; sleep 0.1; done; cat seen.txt >&2; } | grep hit > seen.txt",
        ],
    );
    assert_eq!((o.code, o.stderr.as_str()), (Some(0), "hit\n"), "stdout {}", o.stdout);
}

/// grep stops reading once the answer is known, so an endless writer ends.
#[test]
fn grep_stops_its_writer_early() {
    let d = fresh_dir("grep_early");
    for (script, want) in [
        ("yes | grep -q y", ""),
        ("yes | grep -m 1 y", "y\n"),
        ("yes | grep -l y", "(standard input)\n"),
        ("yes | grep y | head -n 1", "y\n"),
    ] {
        let start = Instant::now();
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str()), (Some(0), want), "{script}: stderr {}", o.stderr);
        assert!(start.elapsed() < Duration::from_secs(5), "{script} took {:?}", start.elapsed());
    }
}

// ---- in-process `tail`: GNU coreutils 9.12's behaviour, checked against ----
// ---- literal expectations typed from GNU's own output                   ----

#[test]
fn tail_runs_in_process() {
    let o = run("tail_help", "help -d tail");
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    assert!(o.stdout.starts_with("tail - ") && !o.stdout.contains("bundled"), "{:?}", o.stdout);
}

/// Files for `tail`: numbered lines, no final newline, empty, NUL-ended, a
/// line longer than a read, and a directory.
fn tail_fixture(name: &str) -> TempDir {
    let d = fresh_dir(name);
    std::fs::create_dir(d.join("sub")).unwrap();
    let numbered = |n: usize| (1..=n).map(|i| format!("line {i}\n")).collect::<String>();
    std::fs::write(d.join("f300.txt"), numbered(300)).unwrap();
    std::fs::write(d.join("big.txt"), numbered(105_000)).unwrap();
    std::fs::write(d.join("nonl.txt"), "a\nb\nc").unwrap();
    std::fs::write(d.join("empty.txt"), "").unwrap();
    std::fs::write(d.join("z.txt"), "a\0b\0c\0").unwrap();
    std::fs::write(d.join("long.txt"), format!("{}\nx\n", "y".repeat(200_000))).unwrap();
    // The last two lines' separators lie in different 64 KiB reads, read
    // backwards or kept from a pipe, so a line count must carry across reads.
    std::fs::write(d.join("deep.txt"), format!("{}\n{}\nx\n", "a".repeat(100_000), "y".repeat(100_000))).unwrap();
    std::fs::write(d.join("a b"), "x\n").unwrap();
    std::fs::write(d.join("it's"), "x\n").unwrap();
    d
}

#[test]
fn tail_prints_the_end_as_gnu_tail_does() {
    let d = tail_fixture("tail_end");
    let last5 = "line 296\nline 297\nline 298\nline 299\nline 300\n";
    for (script, want) in [
        ("tail f300.txt", "line 291\nline 292\nline 293\nline 294\nline 295\nline 296\nline 297\nline 298\nline 299\nline 300\n"),
        ("tail -5 f300.txt", last5),
        ("tail -n 5 f300.txt", last5),
        ("tail -n5 f300.txt", last5),
        ("tail --lines=5 f300.txt", last5),
        ("tail --l 5 f300.txt", last5),
        ("tail -n -5 f300.txt", last5),
        ("tail -n ' 5' f300.txt", last5),
        ("tail -n 3 -n 5 f300.txt", last5),
        ("tail -s 1 -n 5 f300.txt", last5),
        ("tail -n +295 f300.txt", "line 295\nline 296\nline 297\nline 298\nline 299\nline 300\n"),
        ("tail +299 f300.txt", "line 299\nline 300\n"),
        ("tail -n +0 f300.txt | head -2", "line 1\nline 2\n"),
        ("tail -n +1 f300.txt | head -2", "line 1\nline 2\n"),
        ("tail -n 0 f300.txt", ""),
        ("tail -c 10 f300.txt", "\nline 300\n"),
        ("tail -5c f300.txt", " 300\n"),
        ("tail --bytes=3 f300.txt", "00\n"),
        ("tail -c -3 f300.txt", "00\n"),
        ("tail -c +2990 f300.txt", ""),
        ("tail -c +2583 f300.txt", "\nline 300\n"),
        ("tail -c 0 f300.txt", ""),
        ("tail -c 1K big.txt | head -c 20", "915\nline 104916\nline"),
        ("tail -n 1b big.txt | wc -l", "512\n"),
        ("tail -n 2 nonl.txt", "b\nc"),
        ("tail -c 2 nonl.txt", "\nc"),
        ("tail -n 1 nonl.txt", "c"),
        ("tail -n +5 nonl.txt", ""),
        ("tail -n +0 nonl.txt", "a\nb\nc"),
        ("tail -n 1 empty.txt", ""),
        ("tail -n 1 long.txt", "x\n"),
        ("tail -n 2 long.txt | wc -c", "200003\n"),
        ("tail -n 2 deep.txt | wc -c", "100003\n"),
        ("tail -n 2 deep.txt | head -c 2", "yy"),
        ("tail -n 500 f300.txt | wc -l", "300\n"),
        ("tail -z -n 2 z.txt | od -c", "0000000   b  \\0   c  \\0\n0000004\n"),
        // Counts too large to hold mean everything (GNU coreutils 9.6+).
        ("tail -n 99999999999999999999999 f300.txt | wc -l", "300\n"),
        ("tail -c 99999999999999999999999 nonl.txt", "a\nb\nc"),
        ("tail -n +99999999999999999999999 f300.txt | wc -l", "0\n"),
        ("tail -10000000000000000000000 f300.txt | wc -l", "300\n"),
        ("tail -n 1Q f300.txt | wc -l", "300\n"),
        // Pipes and standard input.
        ("cat f300.txt | tail -3", "line 298\nline 299\nline 300\n"),
        ("cat f300.txt | tail -n +299", "line 299\nline 300\n"),
        ("cat nonl.txt | tail -1", "c"),
        ("cat big.txt | tail -n 2", "line 104999\nline 105000\n"),
        ("cat long.txt | tail -n 1", "x\n"),
        ("cat deep.txt | tail -n 2 | wc -c", "100003\n"),
        ("cat deep.txt | tail -n 2 | head -c 2", "yy"),
        ("cat big.txt | tail -c 12", "line 105000\n"),
        ("cat z.txt | tail -z -n 1 | od -c", "0000000   c  \\0\n0000002\n"),
        ("printf 'a\\nb\\n\\n' | tail -2", "b\n\n"),
        ("echo x | tail", "x\n"),
        ("tail -3 < f300.txt", "line 298\nline 299\nline 300\n"),
        // A regular-file input is read from where it stands.
        ("{ head -n 2 >/dev/null; tail -n 500; } < f300.txt | wc -l", "298\n"),
        ("{ head -n 2 >/dev/null; tail -n 500; } < f300.txt | head -2", "line 3\nline 4\n"),
        ("{ head -n 2 >/dev/null; tail -c 20; } < f300.txt", "8\nline 299\nline 300\n"),
        // Large inputs.
        ("tail -5 big.txt", "line 104996\nline 104997\nline 104998\nline 104999\nline 105000\n"),
        ("tail -n 50000 big.txt | grep -c 1", "20112\n"),
        ("tail -n +100000 big.txt | wc -l", "5001\n"),
        (
            "tail -c 100 big.txt",
            "992\nline 104993\nline 104994\nline 104995\nline 104996\nline 104997\nline 104998\nline 104999\nline 105000\n",
        ),
        // Headers, quoted when needed (GNU coreutils 9.12).
        ("tail -n 1 f300.txt f300.txt", "==> f300.txt <==\nline 300\n\n==> f300.txt <==\nline 300\n"),
        ("tail -q -n 1 f300.txt nonl.txt", "line 300\nc"),
        ("tail -v -n 1 f300.txt", "==> f300.txt <==\nline 300\n"),
        ("tail -n 1 'a b' nonl.txt", "==> 'a b' <==\nx\n\n==> nonl.txt <==\nc"),
        ("tail -n 1 \"it's\" nonl.txt", "==> \"it's\" <==\nx\n\n==> nonl.txt <==\nc"),
        ("tail -n 1 - nonl.txt < f300.txt", "==> 'standard input' <==\nline 300\n\n==> nonl.txt <==\nc"),
    ] {
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), want, ""), "{script}");
    }
}

/// Errors: status 1 and GNU's message. Quotes are ASCII, as GNU's in the C
/// locale; follow mode is not supported (it would never end) and says so.
#[test]
fn tail_reports_errors_as_gnu_tail_does() {
    let d = tail_fixture("tail_errors");
    let invalid_context = |c: char| format!("tail: option used in invalid context -- {c}\n");
    for (script, want, stderr) in [
        ("tail -n 1 nope 'a b'", "==> 'a b' <==\nx\n", "tail: cannot open 'nope' for reading: No such file or directory\n".to_string()),
        ("tail -2 sub", "", "tail: error reading 'sub': Is a directory\n".into()),
        ("tail -n 1 sub nonl.txt", "==> sub <==\n\n==> nonl.txt <==\nc", "tail: error reading 'sub': Is a directory\n".into()),
        ("tail -n x f300.txt", "", "tail: invalid number of lines: 'x'\n".into()),
        ("tail -n 5x f300.txt", "", "tail: invalid number of lines: '5x'\n".into()),
        ("tail -n '5 ' f300.txt", "", "tail: invalid number of lines: '5 '\n".into()),
        ("tail -c y f300.txt", "", "tail: invalid number of bytes: 'y'\n".into()),
        ("tail --foo f300.txt", "", "tail: unrecognized option '--foo'\nTry 'tail --help' for more information.\n".into()),
        // The obsolete -NUM form only as the one option, with at most one file.
        ("tail -2 f300.txt nonl.txt", "", invalid_context('2')),
        ("tail -v -2 f300.txt", "", invalid_context('2')),
        ("tail -1 -q f300.txt", "", invalid_context('1')),
        ("tail -s 1 -5 f300.txt", "", invalid_context('5')),
    ] {
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(1), want, stderr.as_str()), "{script}");
    }
    // Options that matter only when following: GNU warns and goes on.
    for (script, stderr) in [
        ("tail --pid=1 -n 1 f300.txt", "tail: warning: PID ignored; --pid=PID is useful only when following\n"),
        ("tail --retry -n 1 f300.txt", "tail: warning: --retry ignored; --retry is useful only when following\n"),
        ("tail --max-unchanged-stats=3 -n 1 f300.txt", ""),
        ("tail --debug -n 1 f300.txt", ""),
    ] {
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "line 300\n", stderr), "{script}");
    }
    for (script, stderr) in [
        ("tail -s x -n 1 f300.txt", "tail: invalid number of seconds: 'x'\n"),
        ("tail --pid=x -n 1 f300.txt", "tail: invalid PID: 'x'\n"),
        ("tail -c", "tail: option requires an argument -- 'c'\nTry 'tail --help' for more information.\n"),
    ] {
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(1), "", stderr), "{script}");
    }
}

/// tail +N streams, and a closed reader ends tail quietly (status 141, as
/// the in-process cat ends; GNU dies of SIGPIPE).
#[test]
fn tail_stops_when_its_reader_goes() {
    let d = tail_fixture("tail_early");
    for (script, want) in
        [("yes | tail -n +2 | head -n 1", "y\n"), ("tail -n +1 big.txt | head -n 1; echo \"${PIPESTATUS[0]}\"", "line 1\n141\n")]
    {
        let start = Instant::now();
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), want, ""), "{script}");
        assert!(start.elapsed() < Duration::from_secs(5), "{script} took {:?}", start.elapsed());
    }
}

/// A closed reader ends cut quietly (status 141, as the in-process cat ends;
/// GNU dies of SIGPIPE).
#[test]
fn cut_stops_when_its_reader_goes() {
    let d = tail_fixture("cut_early");
    for (script, want) in
        [("yes | cut -c1 | head -n 1", "y\n"), ("cut -c1- big.txt | head -n 1; echo \"${PIPESTATUS[0]}\"", "line 1\n141\n")]
    {
        let start = Instant::now();
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), want, ""), "{script}");
        assert!(start.elapsed() < Duration::from_secs(5), "{script} took {:?}", start.elapsed());
    }
}

/// A closed reader ends tr quietly (status 141, as the in-process cat ends;
/// GNU dies of SIGPIPE).
#[test]
fn tr_stops_when_its_reader_goes() {
    let d = tail_fixture("tr_early");
    for (script, want) in
        [("yes | tr y n | head -n 1", "n\n"), ("tr a-z A-Z < big.txt | head -n 1; echo \"${PIPESTATUS[0]}\"", "LINE 1\n141\n")]
    {
        let start = Instant::now();
        let o = lajush_in(&d, &["run", script]);
        assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), want, ""), "{script}");
        assert!(start.elapsed() < Duration::from_secs(5), "{script} took {:?}", start.elapsed());
    }
}

/// sort writes only after reading everything, then stops quietly when its
/// reader goes.
#[test]
fn sort_stops_when_its_reader_goes() {
    let d = tail_fixture("sort_early");
    let script = "sort big.txt | head -n 1; echo \"${PIPESTATUS[0]}\"";
    let o = lajush_in(&d, &["run", script]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "line 1\n141\n", ""), "{script}");
}

/// cut's messages show U+FFFD for a byte that is not UTF-8, in a file name
/// and in a list (not compared with GNU).
#[test]
fn cut_messages_show_bad_bytes_as_replacement_characters() {
    let d = fresh_dir("cut_bad_bytes");
    let cases = [
        ("cut -f1 $'no\\x80' 2>&1; echo $?", "cut: no\u{FFFD}: No such file or directory\n1\n"),
        ("cut -f $'1\\x80' 2>&1; echo $?", "cut: invalid field value '\u{FFFD}'\nTry 'cut --help' for more information.\n1\n"),
    ];
    let bad = mismatches(&d, &cases);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A closed reader ends uniq quietly (status 141, as the in-process cat ends;
/// GNU dies of SIGPIPE).
#[test]
fn uniq_stops_when_its_reader_goes() {
    let d = tail_fixture("uniq_early");
    let script = "uniq big.txt | head -n 1; echo \"${PIPESTATUS[0]}\"";
    let start = Instant::now();
    let o = lajush_in(&d, &["run", script]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "line 1\n141\n", ""), "{script}");
    assert!(start.elapsed() < Duration::from_secs(5), "{script} took {:?}", start.elapsed());
}

#[test]
fn wc_runs_in_process() {
    let o = run("wc_help", "help -d wc");
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    assert!(o.stdout.starts_with("wc - ") && !o.stdout.contains("bundled"), "{:?}", o.stdout);
}

/// `uniq`'s second operand is its output file. As GNU opens the input
/// first, a missing input leaves the output file as it was.
#[test]
fn uniq_writes_its_output_file() {
    let d = fresh_dir("uniq_out");
    std::fs::write(d.join("in.txt"), "a\na\nb").unwrap();
    std::fs::write(d.join("out.txt"), "old\n").unwrap();
    let o = lajush_in(&d, &["run", "uniq missing.txt out.txt"]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(1), "", "uniq: missing.txt: No such file or directory\n"));
    assert_eq!(std::fs::read_to_string(d.join("out.txt")).unwrap(), "old\n");
    let o = lajush_in(&d, &["run", "uniq -c in.txt out.txt"]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "", ""));
    assert_eq!(std::fs::read_to_string(d.join("out.txt")).unwrap(), "      2 a\n      1 b\n");
}

#[test]
fn cut_runs_in_process() {
    let o = run("cut_help", "help -d cut");
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    assert!(o.stdout.starts_with("cut - ") && !o.stdout.contains("bundled"), "{:?}", o.stdout);
}

#[test]
fn tr_runs_in_process() {
    let o = run("tr_help", "help -d tr");
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    assert!(o.stdout.starts_with("tr - ") && !o.stdout.contains("bundled"), "{:?}", o.stdout);
}

#[test]
fn sort_runs_in_process() {
    let o = run("sort_help", "help -d sort");
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    assert!(o.stdout.starts_with("sort - ") && !o.stdout.contains("bundled"), "{:?}", o.stdout);
}

#[test]
fn uniq_runs_in_process() {
    let o = run("uniq_help", "help -d uniq");
    assert_eq!(o.code, Some(0), "stderr: {}", o.stderr);
    assert!(o.stdout.starts_with("uniq - ") && !o.stdout.contains("bundled"), "{:?}", o.stdout);
}

/// @param tool: a command with goldens. @returns the release they must come from.
fn oracle_version(tool: &str) -> &'static str {
    match tool {
        "sed" => "(GNU sed) 4.10",
        "find" | "xargs" => "(GNU findutils) 4.11.0",
        "awk" => "GNU Awk 5.4.2",
        "diff" | "cmp" => "(GNU diffutils) 3.12",
        "grep" => "(GNU grep) 3.12",
        "jq" => "jq-1.7.1",
        "patch" => "GNU patch 2.8.1",
        "rg" => "ripgrep 16.0.0",
        "fd" => "fd 10.5.2",
        _ => "(GNU coreutils) 9.12",
    }
}

/// Hides the system's programs, which on Linux some built-ins leave their command line to, and the one variable they heed that was not set for GNU.
const OWN_TOOLS: &str = "PATH=/nowhere; unset XDG_CONFIG_HOME; ";

/// The color `rg` gives a file name on Linux, and the one it does on Windows.
const MAGENTA: &str = "\x1b[35m";
const CYAN: &str = "\x1b[36m";

/// GNU quotes some names with U+2018 and U+2019 in UTF-8 locales; lajush
/// always uses `'`. The one difference the goldens are allowed.
fn ascii_quotes(gnu: &str) -> String {
    gnu.replace(['\u{2018}', '\u{2019}'], "'")
}

/// Whether the program itself answers a command line otherwise on Windows than on Linux, where the answers were recorded: `fd` looks for a pattern of hidden names only on Unix, Windows has its own words for a `*` in a path, and it has no modes, named pipes, `/proc` or names with some of the characters.
/// @param tool: the program. @param cmd: the command line.
fn is_other_on_windows(tool: &str, cmd: &str) -> bool {
    match tool {
        "fd" => ["cd t; fd '^\\.hid'; echo $?", "cd t; fd -g '.hid*'; echo $?"].contains(&cmd),
        "rg" => cmd.starts_with("cd t; rg foo src/*.ts "),
        "patch" => [". ./t.sh; m ", ". ./t.sh; l "].iter().any(|modes_or_links| cmd.starts_with(modes_or_links)),
        "diff" | "cmp" => ["; l ", "mkfifo ", "/proc/", "'q\"", "'tab\t", "'y/m:n'", " < h1;"].iter().any(|part| cmd.contains(part)),
        _ => false,
    }
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[test]
fn oracle_goldens_match() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("oracle");
    let mut failures = Vec::new();
    let mut goldens = 0;
    for entry in std::fs::read_dir(&root).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        goldens += 1;
        let tool = path.file_stem().unwrap().to_str().unwrap().to_owned();
        let golden: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let version = golden["oracle"]["version"].as_str().unwrap_or_default();
        assert!(version.contains(oracle_version(&tool)), "{tool}.json comes from {version:?}");
        let cases = golden["cases"].as_array().unwrap();
        let probes = std::fs::read_to_string(root.join(format!("{tool}.probes"))).unwrap();
        let probes: Vec<&str> = probes.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
        let recorded: Vec<&str> = cases.iter().map(|c| c["cmd"].as_str().unwrap()).collect();
        assert_eq!(recorded, probes, "{tool}.json is stale: rerun the oracle workflow for {tool}.probes");
        let dir = fresh_dir(&format!("oracle_{tool}"));
        copy_tree(&root.join("fixtures"), &dir);
        for case in cases {
            let mut cmd = case["cmd"].as_str().unwrap().to_owned();
            if cfg!(windows) && is_other_on_windows(&tool, &cmd) {
                continue;
            }
            if ["patch", "rg", "fd"].contains(&&*tool) {
                cmd.insert_str(0, OWN_TOOLS);
            }
            let mut want_out = ascii_quotes(case["stdout"].as_str().unwrap());
            if cfg!(windows) && tool == "rg" {
                want_out = want_out.replace(MAGENTA, CYAN);
            }
            let want_err = ascii_quotes(case["stderr"].as_str().unwrap());
            let want_code = case["status"].as_i64().and_then(|s| i32::try_from(s).ok());
            let got = lajush_raw(&dir, &["run", "--cap", "0", &cmd], &[("TZ", "UTC")], None);
            if (got.code, got.stdout.as_slice(), got.stderr.as_slice()) != (want_code, want_out.as_bytes(), want_err.as_bytes()) {
                failures.push(format!(
                    "{tool}: {cmd}\n  gnu    {want_out:?} {want_err:?} [{want_code:?}]\n  lajush {:?} {:?} [{:?}]",
                    String::from_utf8_lossy(&got.stdout),
                    String::from_utf8_lossy(&got.stderr),
                    got.code
                ));
            }
        }
    }
    assert!(goldens > 0, "no goldens in {}", root.display());
    assert!(failures.is_empty(), "{} rows differ from GNU:\n{}", failures.len(), failures.join("\n"));
}

/// Starts `lajush sleep SECS`: a process whose id `tail --pid` can wait for.
fn sleeper(secs: &str) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_lajush"))
        .args(["sleep", secs])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleeper")
}

/// Runs `change` on a thread after `ms` milliseconds.
fn later(ms: u64, change: impl FnOnce() + Send + 'static) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(ms));
        change();
    })
}

fn append(path: &Path, bytes: &[u8]) {
    std::fs::OpenOptions::new().append(true).open(path).unwrap().write_all(bytes).unwrap();
}

/// `tail -f` prints the last lines, then what is added, until the process
/// named by --pid ends.
#[test]
fn tail_f_follows_a_file_until_its_writer_ends() {
    let dir = fresh_dir("tail_f");
    let f = dir.join("f");
    std::fs::write(&f, "a\nb\n").unwrap();
    let mut writer = sleeper("3");
    let change = later(800, move || append(&f, b"c\n"));
    let start = Instant::now();
    let got = lajush_raw(&dir, &["run", &format!("tail -f -s 0.1 --pid={} -n1 f; echo status $?", writer.id())], &[], None);
    change.join().unwrap();
    writer.wait().unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    assert_eq!((text(&got.stdout), text(&got.stderr)), ("b\nc\nstatus 0\n".into(), String::new()));
    assert!(start.elapsed() < Duration::from_secs(10), "took {:?}", start.elapsed());
}

/// `tail -f` ends once its reader has gone, while its file is idle: GNU
/// checks its output each time it would sleep. It ends quietly, with the
/// status a failed write gives.
#[test]
fn tail_f_ends_when_its_reader_goes() {
    let dir = fresh_dir("tail_f_reader");
    std::fs::write(dir.join("f"), "a\nb\n").unwrap();
    let start = Instant::now();
    let got = lajush_raw(&dir, &["run", "tail -f -s 0.1 f | head -n 1; echo \"status ${PIPESTATUS[*]}\""], &[], None);
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    assert_eq!((text(&got.stdout), text(&got.stderr), got.code), ("a\nstatus 141 0\n".into(), String::new(), Some(0)));
    assert!(start.elapsed() < Duration::from_secs(10), "took {:?}", start.elapsed());
}

/// With several files, a header shows which one grew (none for the last
/// one shown); a file that shrinks is reported and read from its start.
#[test]
fn tail_f_names_the_file_that_grew_and_reports_truncation() {
    let dir = fresh_dir("tail_f_two");
    let (f1, f2) = (dir.join("f1"), dir.join("f2"));
    std::fs::write(&f1, "one one\n").unwrap();
    std::fs::write(&f2, "2\n").unwrap();
    let mut writer = sleeper("3");
    let change = later(800, move || {
        append(&f2, b"x\n");
        std::thread::sleep(Duration::from_millis(600));
        std::fs::write(&f1, "n\n").unwrap();
    });
    let got = lajush_raw(&dir, &["run", &format!("tail -f -s 0.1 --pid={} f1 f2", writer.id())], &[], None);
    change.join().unwrap();
    writer.wait().unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    assert_eq!(text(&got.stdout), "==> f1 <==\none one\n\n==> f2 <==\n2\nx\n\n==> f1 <==\nn\n");
    assert_eq!((text(&got.stderr), got.code), ("tail: f1: file truncated\n".into(), Some(0)));
}

/// A pipe is not followed (POSIX), and a file that cannot be opened leaves
/// nothing to follow.
#[test]
fn tail_f_does_not_follow_a_pipe_or_a_missing_file() {
    let dir = fresh_dir("tail_f_pipe");
    let got = lajush_raw(&dir, &["run", "printf 'a\\nb\\n' | tail -f -n1; echo status $?; tail -f nosuch; echo status $?"], &[], None);
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    assert_eq!(text(&got.stdout), "b\nstatus 0\nstatus 1\n");
    assert_eq!(text(&got.stderr), "tail: cannot open 'nosuch' for reading: No such file or directory\ntail: no files remaining\n");
}

/// `tail -F` follows a name: it waits for the file to appear, and follows a
/// new file put in its place.
#[test]
fn tail_capital_f_waits_for_a_file_and_follows_its_replacement() {
    let dir = fresh_dir("tail_capital_f");
    let (f, new) = (dir.join("f"), dir.join("f.new"));
    let mut writer = sleeper("4");
    let change = later(800, move || {
        std::fs::write(&f, "first\n").unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        std::fs::write(&new, "second\n").unwrap();
        std::fs::rename(&new, &f).unwrap();
    });
    let got = lajush_raw(&dir, &["run", &format!("tail -F -s 0.1 --pid={} f", writer.id())], &[], None);
    change.join().unwrap();
    writer.wait().unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    assert_eq!(text(&got.stdout), "first\nsecond\n");
    assert_eq!(
        text(&got.stderr),
        "tail: cannot open 'f' for reading: No such file or directory\n\
         tail: 'f' has appeared;  following new file\n\
         tail: 'f' has been replaced;  following new file\n"
    );
    // GNU's main ends with `ok ? EXIT_SUCCESS : EXIT_FAILURE`, and `ok` went
    // false when the first open failed, whatever followed.
    assert_eq!(got.code, Some(1));
}

/// A here-document or here-string longer than a pipe's buffer (4 KiB on
/// Windows) reaches the command whole, as in bash, instead of hanging: read
/// by a built-in, a started program or nobody, in part or whole. Answers are
/// Git Bash's.
#[test]
fn long_here_documents_reach_the_command() {
    let d = fresh_dir("long_heredoc");
    let body = vec!["x".repeat(99); 50].join("\n");
    let big = vec!["y".repeat(99); 10_000].join("\n");
    // A started program of the system's own.
    let finder = if cfg!(windows) { "findstr" } else { "/usr/bin/grep" };
    std::fs::write(d.join("big.sh"), format!("cat <<'EOF' | wc -c\n{big}\nEOF\n")).unwrap();
    let scripts = [
        format!("cat <<'EOF' | wc -c\n{body}\nEOF"),
        format!("cat <<EOF > f.txt\n{body}\nEOF\nwc -c < f.txt"),
        format!("x=$(cat <<'EOF'\n{body}\nEOF\n); echo ${{#x}}"),
        format!("wc -c <<< '{body}'"),
        format!("{finder} x <<'EOF' | wc -l\n{body}\nEOF"),
        format!(": <<'EOF'\n{body}\nEOF\necho ok"),
        format!("head -c 3 <<'EOF'\n{body}\nEOF"),
        ". ./big.sh".to_owned(),
        // A pipe's buffer exactly full, and one byte past it.
        format!("cat <<'EOF' | wc -c\n{}\nEOF", "z".repeat(4095)),
        format!("cat <<'EOF' | wc -c\n{}\nEOF", "z".repeat(4096)),
    ];
    let wants = ["5000\n", "5000\n", "4999\n", "5000\n", "50\n", "ok\n", "xxx", "1000000\n", "4096\n", "4097\n"];
    let cases: Vec<(&str, &str)> = scripts.iter().map(String::as_str).zip(wants).collect();
    let bad = mismatches(&d, &cases);
    assert!(bad.is_empty(), "{} of 10 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `cp` reads `/dev/null` as an empty file and copies into it as bash's does
/// (Windows cannot copy from its null device). Answers are Git Bash's.
#[test]
fn cp_reads_and_writes_the_null_device() {
    let d = fresh_dir("cp_null");
    std::fs::write(d.join("f.txt"), "x\n").unwrap();
    let bad = mismatches(
        &d,
        &[
            ("cp /dev/null e.txt && wc -c < e.txt", "0\n"),
            ("cp f.txt e.txt && cp /dev/null e.txt && wc -c < e.txt", "0\n"),
            ("cp f.txt /dev/null && echo ok", "ok\n"),
            ("mkdir d && cp /dev/null d && ls d", "null\n"),
        ],
    );
    assert!(bad.is_empty(), "{} of 4 differ:\n{}", bad.len(), bad.join("\n"));
}

/// Fills `d` with the files the command rows below read (as the script that
/// recorded GNU's answers made them), after emptying it.
fn fill_command_fixtures(d: &Path) {
    let _ = std::fs::remove_dir_all(d);
    for dir in ["d1/sub", "d2/sub"] {
        std::fs::create_dir_all(d.join(dir)).unwrap();
    }
    let files: [(&str, &[u8]); 19] = [
        ("a.txt", b"one\ntwo\nthree\n"),
        ("b.txt", b"one\n2\nthree\nfour\n"),
        ("same.txt", b"one\ntwo\nthree\n"),
        ("case.txt", b"ONE\nTWO\nthree\n"),
        ("space.txt", b"one\nt w o\nthree\n"),
        ("crlf.txt", b"one\r\ntwo\r\n"),
        ("utf8.txt", "caf\u{e9}\n".as_bytes()),
        ("empty", b""),
        ("bin.dat", b"\x00\x01hello world\x00\xffabc\x00longer string here\n"),
        ("table.txt", b"name size kind\nalpha 10 file\nb 2000 dir\n"),
        ("csv.txt", b"a,b,c\nlonger,x,y\n"),
        ("hex.txt", b"hello\n"),
        ("png.png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00"),
        ("d1/x.txt", b"same\n"),
        ("d2/x.txt", b"same\n"),
        ("d1/sub/y.txt", b"left\n"),
        ("d2/sub/y.txt", b"right\n"),
        ("d1/only1.txt", b"1\n"),
        ("d2/only2.txt", b"2\n"),
    ];
    for (name, bytes) in files {
        std::fs::write(d.join(name), bytes).unwrap();
    }
}

/// `which` finds programs on `PATH` as `type -P` does, and names lajush's
/// in-process commands too, so `which rev && …` holds where `rev` works.
#[test]
fn which_finds_programs_and_built_in_commands() {
    let d = command_fixtures("which");
    let found = format!("which {SYSTEM_PROGRAM} > /dev/null; echo $?");
    let same = format!("[ \"$(which {SYSTEM_PROGRAM})\" = \"$(type -P {SYSTEM_PROGRAM})\" ]; echo $?");
    let bad = outcomes_differ(
        &d,
        &[
            ("PATH=\"$PWD\" which rev", "rev: shell built-in command\n", "", 0),
            (found.as_str(), "0\n", "", 0),
            (same.as_str(), "0\n", "", 0),
            ("which no_such_command_x 2> /dev/null; echo $?", "1\n", "", 0),
            ("PATH=\"$PWD\" which rev no_such_command_x 2> /dev/null; echo $?", "rev: shell built-in command\n1\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 5 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `ps` lists Windows processes and `kill` ends them by id; signal 0 only
/// asks whether one runs, as bash's `kill` does.
#[cfg(windows)]
#[test]
fn ps_and_kill_work_on_windows_processes() {
    let d = command_fixtures("ps_kill");
    let bad = outcomes_differ(
        &d,
        &[
            ("ps | head -1", "    PID    PPID COMMAND\n", "", 0),
            ("ps -p $$ | tail -n +2 | wc -l", "1\n", "", 0),
            ("ps aux | grep -c lajush > /dev/null; echo $?", "0\n", "", 0),
            ("kill -0 $$; echo $?", "0\n", "", 0),
            ("kill -l 9; kill -l TERM; kill -l 137", "KILL\n15\nKILL\n", "", 0),
            ("kill 4294967290; echo $?", "1\n", "kill: (4294967290) - No such process\n", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 6 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `kill` reads its command line as bash 5.2 does, whose answers these are.
#[test]
fn kill_answers_as_bash_does() {
    let d = command_fixtures("kill");
    let usage = "kill: usage: kill [-s sigspec | -n signum | -sigspec] pid | jobspec ... or kill -l [sigspec]\n";
    let bad = outcomes_differ(
        &d,
        &[
            ("kill; echo $?", "2\n", usage, 0),
            ("kill -9 --; echo $?", "2\n", usage, 0),
            ("kill -s; echo $?", "1\n", "kill: -s: option requires an argument\n", 0),
            (
                "kill -l | sed -n '1p;6p'",
                " 1) SIGHUP\t 2) SIGINT\t 3) SIGQUIT\t 4) SIGILL\t 5) SIGTRAP\n26) SIGVTALRM\t27) SIGPROF\t28) SIGWINCH\t29) SIGIO\t30) SIGPWR\n",
                "",
                0,
            ),
            ("kill -l 0 9 137 int SIGKILL", "EXIT\nKILL\nKILL\n2\n9\n", "", 0),
            ("kill -l 9 x; echo $?", "KILL\n1\n", "kill: x: invalid signal specification\n", 0),
            ("kill -XYZ 1; echo $?", "1\n", "kill: XYZ: invalid signal specification\n", 0),
            ("kill -s 99 1; echo $?", "1\n", "kill: 99: invalid signal specification\n", 0),
            ("kill ''; echo $?", "1\n", "kill: `': not a pid or valid job spec\n", 0),
            ("kill 1x; echo $?", "1\n", "kill: 1x: arguments must be process or job IDs\n", 0),
            ("kill -TERM %1; echo $?", "1\n", "kill: %1: no such job\n", 0),
            ("kill -9 9999999 9999998; echo $?", "1\n", "kill: (9999999) - No such process\nkill: (9999998) - No such process\n", 0),
            ("kill -0 9999999 $$; echo $?", "0\n", "kill: (9999999) - No such process\n", 0),
            ("kill -sTERM -- 9999999; echo $?", "1\n", "kill: (9999999) - No such process\n", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 14 differ:\n{}", bad.len(), bad.join("\n"));
}

/// Signals reach processes as bash sends them, `TERM` unless another is named, and the shell's own traps run.
#[cfg(unix)]
#[test]
fn kill_sends_the_signal_asked_for() {
    let d = command_fixtures("kill_unix");
    let bad = outcomes_differ(
        &d,
        &[
            ("sh -c 'kill $$'; echo $?", "143\n", "Terminated: sh -c 'kill $$'\n", 0),
            ("sh -c 'kill -HUP $$'; echo $?", "129\n", "Hangup: sh -c 'kill -HUP $$'\n", 0),
            ("sh -c 'kill -n 9 $$'; echo $?", "137\n", "Killed: sh -c 'kill -n 9 $$'\n", 0),
            ("trap 'echo got $?' TERM; false; kill $$; echo after $?", "got 0\nafter 0\n", "", 0),
            ("trap 'echo bye; exit 3' USR1; kill -USR1 $$; echo after", "bye\n", "", 3),
            ("trap '' TERM; kill $$; echo after", "after\n", "", 0),
            (
                "sh -c 'trap \"trap - TERM; echo out; kill \\$\\$\" TERM; kill $$; echo after'; echo $?",
                "out\n143\n",
                "Terminated: sh -c 'trap \"trap - TERM; echo out; kill \\$\\$\" TERM; kill $$; echo after'\n",
                0,
            ),
            ("kill -CHLD $$; echo alive", "alive\n", "", 0),
            ("kill -l RTMIN 36 63 65; echo $?", "34\nRTMIN+2\nRTMAX-1\n1\n", "kill: 65: invalid signal specification\n", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 9 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `$!` names the last job, and `$(jobs …)` and `jobs | …` see the jobs of the shell they are part of, as in bash 5.2.
#[test]
fn background_jobs_are_named_as_in_bash() {
    let bad = outcomes_differ(
        &command_fixtures("job_ids"),
        &[
            ("echo \"[$!]\"; sleep 5 & p=$!; kill -0 $p && kill $p; wait $p; echo $?", "[]\n143\n", "", 0),
            ("sleep 5 & sleep 5 & kill $(jobs -p); wait; echo over", "over\n", "", 0),
            ("(exit 3) & wait $!; echo $?; f() { sleep 0.1; return 4; }; f & wait $!; echo $?", "3\n4\n", "", 0),
            ("sleep 5 & sh -c \"kill $!\"; wait $!; echo $?", "143\n", "", 0),
            ("sleep 5 & p=$!; [ \"$(echo $!)\" = $p ] && echo same; [ \"$(jobs -p)\" = $p ] && echo same; kill $p", "same\nsame\n", "", 0),
            ("(exit 3) & p=$!; sleep 0.2; [ $! = $p ] && echo same; wait $!; echo $?; wait $!; echo $?", "same\n3\n3\n", "", 0),
            (
                "sleep 5 & jobs | wc -l; echo \"$(jobs)\"; x=$(kill %1); wait %1; echo $?",
                "1\n[1]+  Running                 sleep 5 &\n143\n",
                "",
                0,
            ),
            (
                "for i in 1 2 3 4; do while [ $(jobs -r | wc -l) -ge 1 ]; do sleep 0.02; done; (sleep 0.05; echo $i) & done; wait",
                "1\n2\n3\n4\n",
                "",
                0,
            ),
            ("trap 'kill $(jobs -p); echo bye' EXIT; sleep 6 & echo end", "end\nbye\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 9 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `jobs`, `wait`, `disown`, `logout`, `suspend` and `kill %N` answer as those of bash 5.2 do.
#[test]
fn job_commands_answer_as_bash_does() {
    let d = command_fixtures("jobs");
    let two = "sleep 5 & sleep 6 & ";
    let usage = "jobs: usage: jobs [-lnprs] [jobspec ...] or jobs -x command [args]\n";
    let disown = "disown: usage: disown [-h] [-ar] [jobspec ... | pid ...]\n";
    let wait = "wait: usage: wait [-fn] [-p var] [id ...]\n";
    let spin = "spin() { s=${EPOCHREALTIME/./}; while ((${EPOCHREALTIME/./} - s < 500000)); do :; done; }; ";
    let three = "[1]+  Exit 3                  ( exit 3 )\n";
    let first = "[1]-  Running                 sleep 5 &\n";
    let second = "[2]+  Running                 sleep 6 &\n";
    let rows: Vec<(String, String, String)> = vec![
        (format!("{two}jobs; kill %1 %2"), format!("{first}{second}"), String::new()),
        (
            format!("{two}jobs %1; jobs %sleep\\ 6; jobs '?p 5'; jobs -r %2; jobs -s"),
            format!("{first}{second}{first}{second}"),
            String::new(),
        ),
        (format!("{two}jobs -n; jobs -n; echo $?"), format!("{first}{second}0\n"), String::new()),
        ("sleep 0.1 & sleep 5 & wait %1; jobs".into(), "[2]+  Running                 sleep 5 &\n".into(), String::new()),
        ("sleep 0.1 & sleep 0.6; jobs; sleep 5 & jobs".into(), "[2]+  Running                 sleep 5 &\n".into(), String::new()),
        ("sleep 0.1 & wait; sleep 5 & jobs".into(), "[1]+  Running                 sleep 5 &\n".into(), String::new()),
        ("jobs %4; echo $?; jobs -q; echo $?".into(), "1\n2\n".into(), format!("jobs: %4: no such job\njobs: -q: invalid option\n{usage}")),
        (format!("{two}jobs %sl; echo $?"), "1\n".into(), "jobs: sl: ambiguous job spec\njobs: %sl: no such job\n".into()),
        ("set -m; (exit 3) & sleep 0.4; jobs; jobs".into(), "[1]+  Exit 3                  ( exit 3 )\n".into(), String::new()),
        ("set -m; sleep 0.1 & wait; echo $?".into(), "0\n".into(), "[1]+  Done                    sleep 0.1\n".into()),
        (format!("{spin}(exit 3) & spin; jobs -r; jobs; echo -; jobs %1; echo $?"), format!("{three}-\n1\n"), "jobs: %1: no such job\n".into()),
        (format!("{spin}(exit 3) & spin; jobs -p > ids; read p < ids; jobs; wait $p; echo $?"), format!("{three}3\n"), String::new()),
        (format!("{spin}(exit 3) & spin; (:); jobs; jobs -p; (exit 3) & spin; cat < /dev/null; jobs; wait %1; echo $?"), "3\n".into(), String::new()),
        (
            format!("{spin}(exit 3) & spin; sleep 5 & jobs; echo -; jobs"),
            "[1]   Exit 3                  ( exit 3 )\n[2]+  Running                 sleep 5 &\n-\n[2]+  Running                 sleep 5 &\n".into(),
            String::new(),
        ),
        (
            format!("{spin}sleep 5 & (exit 3) & spin; jobs %%; jobs %%; jobs -n"),
            "[2]+  Exit 3                  ( exit 3 )\n[1]+  Running                 sleep 5 &\n".into(),
            String::new(),
        ),
        (
            format!("{spin}(exit 3) & (exit 4) & spin; jobs"),
            "[1]-  Exit 3                  ( exit 3 )\n[2]+  Exit 4                  ( exit 4 )\n".into(),
            String::new(),
        ),
        ("(exit 3) & wait %1; echo $?; wait %1; echo $?".into(), "3\n127\n".into(), "wait: %1: no such job\n".into()),
        ("(exit 3) & jobs -p > ids; read p < ids; wait $p; echo $?; wait $p; echo $?".into(), "3\n3\n".into(), String::new()),
        ("(exit 3) & jobs -p > ids; read p < ids; wait; wait $p 2> /dev/null; echo $?".into(), "127\n".into(), String::new()),
        ("(exit 3) & wait %1 %2; echo $?; wait; echo $?".into(), "127\n0\n".into(), "wait: %2: no such job\n".into()),
        (
            "wait 999999999; echo $?; wait abc; echo $?; wait -x; echo $?".into(),
            "127\n1\n2\n".into(),
            format!(
                "wait: pid 999999999 is not a child of this shell\nwait: `abc': not a pid or valid job spec\nwait: -x: invalid option\n{wait}"
            ),
        ),
        (
            "(sleep 0.8; exit 4) & (exit 3) & (sleep 2; exit 5) & for i in 1 2 3 4; do wait -n; echo $?; done".into(),
            "3\n4\n5\n127\n".into(),
            String::new(),
        ),
        ("(exit 3) & wait -n -p id; echo $? ${id:+set}; wait -n -p id; echo $? [$id]".into(), "3 set\n127 []\n".into(), String::new()),
        ("wait -p 1a; echo $?".into(), "1\n".into(), "wait: `1a': not a valid identifier\n".into()),
        ("sleep 5 & disown; echo $?; jobs; wait; disown; echo $?".into(), "0\n1\n".into(), "disown: current: no such job\n".into()),
        (format!("{two}disown %1; jobs; disown -h; jobs; disown -a; jobs"), format!("{second}{second}"), String::new()),
        (
            "disown %4; echo $?; disown 99; echo $?; disown -x; echo $?".into(),
            "1\n1\n2\n".into(),
            format!("disown: %4: no such job\ndisown: 99: no such job\ndisown: -x: invalid option\n{disown}"),
        ),
        ("logout; echo $?".into(), "1\n".into(), "logout: not login shell: use `exit'\n".into()),
        ("suspend; echo $?; suspend -f; echo $?".into(), "1\n1\n".into(), "suspend: cannot suspend: no job control\n".repeat(2)),
        (
            "(sleep 5; echo late) & kill %1; echo $?; wait %1; echo $?; kill %1; echo $?".into(),
            "0\n143\n1\n".into(),
            "kill: %1: no such job\n".into(),
        ),
        ("sleep 5 & kill -9 %1; wait %1; echo $?".into(), "137\n".into(), "Killed: sleep 5\n".into()),
        ("f() { sleep 1; echo late; }; f & sleep 0.5; kill -INT %f; wait %1; echo $?".into(), "late\n0\n".into(), String::new()),
        ("f() { while :; do :; done; }; f & sleep 0.5; kill -INT %f; wait %1; echo $?".into(), "130\n".into(), String::new()),
        ("f() { sleep 5; echo late; }; f & kill %f; wait %1; echo $?".into(), "143\n".into(), String::new()),
        (
            "while :; do sleep 0.05; done & jobs -p > ids; read p < ids; kill -0 $p; echo $?; kill $p; wait $p; echo $?".into(),
            "0\n143\n".into(),
            String::new(),
        ),
        ("sleep 5 | cat & kill %1; wait %1; echo $?".into(), "143\n".into(), String::new()),
        ("timeout 9 sh -c 'sleep 0.8; echo late' & sleep 0.4; kill %1; wait %1; echo $?; sleep 0.8".into(), "143\n".into(), String::new()),
        (format!("{two}kill %sl; echo $?"), "1\n".into(), "kill: sl: ambiguous job spec\n".into()),
    ];
    let rows: Vec<(&str, &str, &str, i32)> =
        rows.iter().map(|(script, out, err)| (script.as_str(), out.as_str(), err.as_str(), 0)).collect();
    let started = std::time::Instant::now();
    let bad = outcomes_differ(&d, &rows);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), rows.len(), bad.join("\n"));
    assert!(started.elapsed() < Duration::from_secs(60), "a job was waited for that was over or gone: {:?}", started.elapsed());
}

/// A command that is busy inside lajush ends when its job is told to: it lets go of its output, which its reader sees, and leaves no unfinished file behind.
#[test]
fn a_busy_command_ends_with_its_job() {
    let d = command_fixtures("busy");
    let reader = ">(cat > /dev/null; echo over > ended)";
    let look = "for i in $(seq 1000); do [ -s ended ] && break; sleep 0.02; done; cat ended; rm -f ended";
    // @param command: a command to give zeros without an end. On Windows only lajush's own commands know `/dev/zero`, so `cat` reads it there.
    let zeros = |command: &str| if cfg!(windows) { format!("cat /dev/zero | {command}") } else { format!("{command} < /dev/zero") };
    let [tr, rg] = ["tr a b", "rg -a x -"].map(zeros);
    let busy = [
        "while :; do :; done",
        "f() { until false; do test a = b; done; }; f",
        "eval 'while true; do echo x; done'",
        "cat /dev/zero",
        "cut -c1 /dev/zero",
        tr.as_str(),
        "sort /dev/zero",
        "grep x /dev/zero",
        "tail /dev/zero",
        rg.as_str(),
        "rev /dev/zero",
        "gzip -c /dev/zero",
        "seq 1000000000000",
        "echo a | sed ':a; ba'",
        "awk 'BEGIN { while (1) i++ }'",
        "awk '{ i++ }' /dev/zero",
        "awk 'BEGIN { system(\"while :; do :; done\") }'",
        "jq -n '[range(1e12)] | length'",
        "jq -n 'def f: f; f'",
        "jq -n 'last(range(1e12))'",
        "jq . /dev/zero",
        "awk 'BEGIN { while (1) print 1 }' | xargs -n1 echo",
        "while ((1)); do x=1; done",
        "for ((;;)); do x=1; done",
    ];
    // @param command: a busy command.
    let ended = |command: &str| format!("{{ {command}; }} > {reader} & sleep 0.1; kill %1; {look}");
    let scripts: Vec<String> = busy.iter().map(|command| ended(command)).collect();
    let mut rows: Vec<(&str, &str, &str, i32)> = scripts.iter().map(|script| (script.as_str(), "over\n", "", 0)).collect();
    let unfinished = ["sed -i ':a; ba' new/a", "zip new/a.zip - < <(cat /dev/zero)", "cat /dev/zero | zip new/a.zip -"];
    let left = unfinished.map(|command| format!("mkdir new; echo a > new/a; {}; ls -A new", ended(command)));
    rows.extend(left.iter().map(|script| (script.as_str(), "over\na\n", "", 0)));
    let bad = own_tools_differ(&d, &rows);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), rows.len(), bad.join("\n"));
}

/// `patch` applies unified and normal diffs as GNU patch 2.7 does: `-p`,
/// `-R`, `--dry-run`, `-i`, a hunk found at an offset, new and removed
/// files, and a failed hunk saved to `.rej` with the file kept as `.orig`.
#[test]
fn patch_answers_as_gnu_does() {
    let d = command_fixtures("patch");
    let u = "printf -- '--- a/a.txt\\n+++ b/a.txt\\n@@ -1,3 +1,4 @@\\n one\\n-two\\n+2\\n three\\n+four\\n' > u.diff; ";
    let new = "printf -- '--- /dev/null\\n+++ b/new.txt\\n@@ -0,0 +1,2 @@\\n+n1\\n+n2\\n' > new.diff; ";
    let del = "printf -- '--- a/gone.txt\\n+++ /dev/null\\n@@ -1,2 +0,0 @@\\n-n1\\n-n2\\n' > del.diff; ";
    let offset = "Hunk #1 succeeded at 3 (offset 2 lines).\n";
    let failed = "Hunk #1 FAILED at 1.\n1 out of 1 hunk FAILED -- saving rejects to file a.txt.rej\n";
    let rows: Vec<(String, String)> = vec![
        (format!("{u}patch -p1 < u.diff; echo $?; cat a.txt"), "patching file a.txt\n0\none\n2\nthree\nfour\n".into()),
        (format!("{u}patch -p1 < u.diff > /dev/null; patch -R -p1 < u.diff; cat a.txt"), "patching file a.txt\none\ntwo\nthree\n".into()),
        (format!("{u}patch --dry-run -p1 < u.diff; cat a.txt"), "checking file a.txt\none\ntwo\nthree\n".into()),
        ("diff a.txt b.txt > n.diff; patch a.txt < n.diff; cmp a.txt b.txt && echo same".into(), "patching file a.txt\nsame\n".into()),
        (format!("{u}patch -p1 -i u.diff; echo $?"), "patching file a.txt\n0\n".into()),
        (format!("{u}printf 'x\\ny\\none\\ntwo\\nthree\\n' > a.txt; patch -p1 < u.diff"), format!("patching file a.txt\n{offset}")),
        (format!("{new}patch -p1 < new.diff; cat new.txt"), "patching file new.txt\nn1\nn2\n".into()),
        (
            format!("printf 'n1\\nn2\\n' > gone.txt; {del}patch -p1 < del.diff; [ -e gone.txt ]; echo $?"),
            "patching file gone.txt\n1\n".into(),
        ),
        (
            format!("{u}printf 'zz\\n' > a.txt; patch -p1 < u.diff; echo $?; ls a.txt*"),
            format!("patching file a.txt\n{failed}1\na.txt\na.txt.orig\na.txt.rej\n"),
        ),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out)| (c.as_str(), out.as_str(), "", 0)).collect();
    let bad = own_tools_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of 9 differ:\n{}", bad.len(), bad.join("\n"));
}

/// A zip made by Windows' Compress-Archive: `sub/big.txt` (200 lines) and
/// `a.txt` (`hello zip`), both deflated, dated 2026-12-11 10:01.
const TEST_ZIP_HEX: &str = concat!(
    "504b030414000000080037508b5d0e865f00b0010000dc0c00000b0000007375622f6269672e74787465d53b6ea5501445c1dca37843605de00203b2",
    "254b963b71d0c36f75668af0644b7c767d7d7ebfbf7afdf978fdbcfffd79fbfa7f8efbb9decfed7eeef773decfe37e9ef7f3ba9f2ddc74455894455a",
    "b4455cd4455ef40dfa86cf8dbe41dfa06fd037e81bf40dfa067d2b7d2b7dab2f96be95be95be95be95be95be95be8dbe8dbe8dbecd2f8fbe8dbe8dbe",
    "8dbe8dbe8dbe9dbe9dbe9dbe9dbedd5f83be9dbe9dbe9dbe9dbe49dfa46fd237e99bf44dff5dfa267d93be49df41df41df41df41df41df41dfe1b8d0",
    "77d077d077d277d277d277d277d277d277d277ba7ef49df45df45df45df45df45df45df45df45df45dcef3639f1de8c5855e9ce8c58d5e1ce9c5955e",
    "9ce9c59d5e1ceac5d22725963e307968f2e0e4e1c9039487280f523425514955929574256149599296b42571495d9297f42581496192983426914965",
    "92997426a14969929ab426b1496d929bf426c14971929c3427d14975929d7427e14979929eb427f1497d929ff427014a8192a03428114a8592a17428",
    "214a8992a2b428314a8d92a3f428414a9192a43429514a9592a57429614a9992a6b429714a9d92a7f429814aa192a8346afc32ea1f504b0304140000",
    "00080037508b5d48c911480c0000000a00000005000000612e747874cb48cdc9c957a8ca2ce00200504b0102140014000000080037508b5d0e865f00",
    "b0010000dc0c00000b00000000000000000000000000000000007375622f6269672e747874504b0102140014000000080037508b5d48c911480c0000",
    "000a0000000500000000000000000000000000d9010000612e747874504b050600000000020002006c000000080200000000",
);

/// `unzip` lists, extracts and prints zip members as Info-ZIP's `unzip` 6.0
/// does, with its messages for a missing archive or member and for a file
/// it would replace when no one can be asked.
#[test]
fn unzip_answers_as_info_zip_does() {
    let d = command_fixtures("unzip");
    let bytes: Vec<u8> = (0..TEST_ZIP_HEX.len()).step_by(2).map(|i| u8::from_str_radix(&TEST_ZIP_HEX[i..i + 2], 16).unwrap()).collect();
    let archive = |dir: &Path| std::fs::write(dir.join("t.zip"), &bytes).unwrap();
    let listing = concat!(
        "Archive:  t.zip\n",
        "  Length      Date    Time    Name\n",
        "---------  ---------- -----   ----\n",
        "     3292  2026-12-11 10:01   sub/big.txt\n",
        "       10  2026-12-11 10:01   a.txt\n",
        "---------                     -------\n",
        "     3302                     2 files\n",
    );
    let extracted = "Archive:  t.zip\n  inflating: out/sub/big.txt         \n  inflating: out/a.txt               \nhello zip\n200\n";
    let replace = "replace sub/big.txt? [y]es, [n]o, [A]ll, [N]one, [r]ename:  NULL\n(EOF or read error, treating as \"[N]one\" ...)\n";
    let bad = own_tools_differ_with(
        &d,
        archive,
        &[
            ("unzip -l t.zip", listing, "", 0),
            ("unzip -d out t.zip; cat out/a.txt; wc -l < out/sub/big.txt", extracted, "", 0),
            ("unzip -p t.zip a.txt", "hello zip\n", "", 0),
            ("unzip -q -d out t.zip; echo $?; ls out", "0\na.txt\nsub\n", "", 0),
            ("unzip t.zip nothere; echo $?", "Archive:  t.zip\n11\n", "caution: filename not matched:  nothere\n", 0),
            ("unzip missing.zip; echo $?", "9\n", "unzip:  cannot find or open missing.zip, missing.zip.zip or missing.zip.ZIP.\n", 0),
            ("unzip -q -d o t.zip; unzip -d o t.zip; echo $?", "Archive:  t.zip\n1\n", replace.replace("sub/", "o/sub/").as_str(), 0),
            ("unzip -q -d o t.zip; unzip -o -q -d o t.zip; echo $?", "0\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 8 differ:\n{}", bad.len(), bad.join("\n"));
}

/// What `tests/oracle/jq.probes` cannot say: where jq 1.8 mended what 1.7.1 did, lajush follows it. The last value of a
/// text sequence counts without a newline after it. Beyond both, more than 256 levels are written, and read.
#[test]
fn jq_follows_the_fixes_of_jq_1_8() {
    let d = command_fixtures("jq");
    let rs = "\u{1e}";
    let missing = "jq: error: Could not open file missing: No such file or directory\n";
    let rows: Vec<(&str, String, &str, i32)> = vec![
        (r"printf '\x1e1\n\x1e[2]' | jq --seq -c .", format!("{rs}1\n{rs}[2]\n"), "", 0),
        (r"printf '\x1e1\n\x1e[2]' | jq --seq --stream-errors -c .", format!("{rs}[[],1]\n{rs}[[0],2]\n{rs}[[0]]\n"), "", 0),
        (
            r"printf '\x1e1\n' > a; printf '\x1e{}' | jq --seq --stream-errors -c . a missing -",
            format!("{rs}[[],1]\n{rs}[[],{{}}]\n"),
            missing,
            2,
        ),
        ("jq -nc '\"  x \"|trim, ltrim, rtrim, trimstr(\" \")'", "\"x\"\n\"x \"\n\"  x\"\n\" x\"\n".to_owned(), "", 0),
        (
            "jq -nc '\"\\u0085\\u00a0\\u1680\\u2003 x \\u2028\\u202f\\u205f\\u3000\"|trim, ltrim, rtrim|explode|length'",
            "1\n6\n6\n".to_owned(),
            "",
            0,
        ),
        ("jq -nc 'have_literal_numbers, have_decnum'", "true\ntrue\n".to_owned(), "", 0),
        (
            "echo '9007199254740993 -1.50 1E-1000' | jq -c '-., -(-.), abs, length, (-.|tojson)'",
            "-9007199254740993\n9007199254740993\n9007199254740993\n9007199254740993\n\"-9007199254740993\"\n\
             1.50\n-1.50\n1.50\n1.50\n\"1.50\"\n\
             -1E-1000\n1E-1000\n1E-1000\n1E-1000\n\"-1E-1000\"\n"
                .to_owned(),
            "",
            0,
        ),
        (
            "jq -nc '[-9007199254740993, -1.0], -9007199254740993 < -9007199254740992, -1.0 == -1'",
            "[-9007199254740993,-1.0]\ntrue\ntrue\n".to_owned(),
            "",
            0,
        ),
        (
            "jq -nc '{a: if true then 1 else 2 end, b: reduce 1 as $x (0; .+$x), c: -1|abs}'",
            "{\"a\":1,\"b\":1,\"c\":1}\n".to_owned(),
            "",
            0,
        ),
        ("jq -n '0|strftime([])'", String::new(), "jq: error (at <unknown>): strftime/1 requires a string format\n", 5),
        ("echo '{\"a\":1}' | jq --indent 0 .", "{\n\"a\": 1\n}\n".to_owned(), "", 0),
        ("echo nan1 | jq .", String::new(), "jq: parse error: Invalid numeric literal at line 2, column 0\n", 5),
        ("jq -nc '\"\u{e9}xbx\"|indices(\"x\"), index(\"x\"), rindex(\"x\")'", "[1,3]\n1\n3\n".to_owned(), "", 0),
        ("echo '[1]' | jq -C -c .", "\u{1b}[1;39m[\u{1b}[0m\u{1b}[0;39m1\u{1b}[0m\u{1b}[1;39m]\u{1b}[0m\n".to_owned(), "", 0),
        ("jq -nc 'reduce range(9000) as $i (1; [.])' | jq -c '[recurse(.[]?)] | length'", "9001\n".to_owned(), "", 0),
        ("jq -nc 'reduce range(100000) as $i (1; [.])' | wc -c", "200002\n".to_owned(), "", 0),
        #[cfg(not(windows))]
        ("mkdir -p d; echo 1 > a; jq . a d", "1\n".to_owned(), "jq: error: Is a directory\n", 2),
        #[cfg(not(windows))]
        (r"mkdir -p d; printf '\x1e1\n' > a; jq --seq -c . a d a", format!("{rs}1\n{rs}1\n"), "jq: error: Is a directory\n", 2),
        #[cfg(not(windows))]
        (
            r"printf '3\n' > 'x:9.json'; jq -n -c '[inputs,input_filename,input_line_number]' 'x:9.json'",
            "[3,\"x:9.json\",1]\n".to_owned(),
            "",
            0,
        ),
        #[cfg(not(windows))]
        (
            r"printf '4\n' > '<unknown>'; jq -n -c '[inputs,input_filename,input_line_number]' '<unknown>'",
            "[4,\"<unknown>\",1]\n".to_owned(),
            "",
            0,
        ),
    ];
    let mut cases = Vec::new();
    for (cmd, out, err, code) in &rows {
        cases.push((*cmd, out.as_str(), *err, *code));
    }
    let bad = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// Input is read as it is asked for, and output leaves as it is made: neither end needs the other to finish.
#[test]
fn jq_streams_without_an_end() {
    let d = command_fixtures("jq_endless");
    let bad = outcomes_differ(
        &d,
        &[
            ("yes 1 | jq . | head -n 2", "1\n1\n", "", 0),
            ("yes '{\"a\":1}' | jq -nc '[limit(3; inputs)]'", "[{\"a\":1},{\"a\":1},{\"a\":1}]\n", "", 0),
            ("yes 1 | jq -c --stream . | head -n 1", "[[],1]\n", "", 0),
            ("jq -n 'range(infinite)' | head -n 2", "0\n1\n", "", 0),
            ("jq -n 'first(range(infinite) | select(. > 100000))'", "100001\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 5 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `yq` is jq over YAML (as kislyuk's yq is): each document is one input, merge keys give their pairs, the output is JSON as jq writes it. `-y` writes YAML
/// instead, a `---` line between outputs, strings quoted where YAML (1.1 too, so `y` and `on`) would read something else. Git Bash has no `yq`, so these rows are lajush's own.
#[test]
fn yq_is_jq_over_yaml() {
    let d = command_fixtures("yq");
    let f = "printf 'a: 1\\nb: [x, y]\\nc: {d: true}\\n' > f.yaml; ";
    let rows: Vec<(String, &str, &str, i32)> = vec![
        (format!("{f}yq -c . f.yaml"), "{\"a\":1,\"b\":[\"x\",\"y\"],\"c\":{\"d\":true}}\n", "", 0),
        (format!("{f}yq .a f.yaml"), "1\n", "", 0),
        (format!("{f}yq -r '.b[]' < f.yaml"), "x\ny\n", "", 0),
        ("printf 'a: 1\\n---\\na: 2\\n' | yq .a".to_owned(), "1\n2\n", "", 0),
        ("printf 'n: ~\\ns: \"1\"\\nf: 1.5\\n' | yq -c .".to_owned(), "{\"n\":null,\"s\":\"1\",\"f\":1.5}\n", "", 0),
        ("printf 'x: &x {k: 1, j: 2}\\ny: {<<: *x, k: 3}\\n' | yq -c .y".to_owned(), "{\"k\":3,\"j\":2}\n", "", 0),
        (format!("{f}yq -y . f.yaml"), "a: 1\nb:\n  - x\n  - \"y\"\nc:\n  d: true\n", "", 0),
        (format!("{f}yq -y '.a, .b' f.yaml"), "1\n---\n- x\n- \"y\"\n", "", 0),
        (format!("{f}yq -y -S '{{z: 1, a: .c}}' f.yaml"), "a:\n  d: true\nz: 1\n", "", 0),
        ("yq -n -y '{\"k\": null, \"t\": \"true\", \"e\": [], \"o\": {}}'".to_owned(), "k: null\nt: \"true\"\ne: []\no: {}\n", "", 0),
        (
            format!("{f}yq --stream -c . f.yaml"),
            "[[\"a\"],1]\n[[\"b\",0],\"x\"]\n[[\"b\",1],\"y\"]\n[[\"b\",1]]\n[[\"c\",\"d\"],true]\n[[\"c\",\"d\"]]\n[[\"c\"]]\n",
            "",
            0,
        ),
        ("printf 'a: 1\\n' | yq --seq -n -c input".to_owned(), "\u{1e}{\"a\":1}\n", "", 0),
        (
            "printf '1\\n--- [\\n' | yq . -".to_owned(),
            "1\n",
            "jq: while parsing a node, did not find expected node content at byte 8 line 3 column 1 (while parsing -)\n",
            2,
        ),
        ("jq -nr '\"- \" * 100000' | yq . 2> /dev/null; echo $?".to_owned(), "2\n", "", 0),
        ("jq -nr '\"- \" * 5000 + \"x\"' | yq -y . | wc -c".to_owned(), "10002\n", "", 0),
        (f.to_owned() + "yq -R -c . f.yaml", "\"a: 1\"\n\"b: [x, y]\"\n\"c: {d: true}\"\n", "", 0),
        (f.to_owned() + "yq -R -s -c . f.yaml", "\"a: 1\\nb: [x, y]\\nc: {d: true}\\n\"\n", "", 0),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out, err, code)| (c.as_str(), *out, *err, *code)).collect();
    let bad = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// `fd` finds files as fd 10 does, with `/` between names on every system; `tests/oracle/fd.json` has more.
#[test]
fn fd_answers_as_fd_does() {
    let d = command_fixtures("fd");
    let tree = "rm -rf t && mkdir -p t/d1/sub t/d2 && cd t && ";
    let files = "printf 'x\\n' > a.txt && printf 'x\\n' > b.md && : > d1/x.txt && : > d1/sub/y.txt && : > d2/x.txt && : > .hidden.txt; ";
    let make = format!("{tree}{files}");
    let rows: Vec<(String, &str, &str)> = vec![
        (format!("{make}fd | sort"), "a.txt\nb.md\nd1/\nd1/sub/\nd1/sub/y.txt\nd1/x.txt\nd2/\nd2/x.txt\n", ""),
        (format!("{make}fd txt | sort"), "a.txt\nd1/sub/y.txt\nd1/x.txt\nd2/x.txt\n", ""),
        (format!("{make}fd -e md"), "b.md\n", ""),
        (format!("{make}fd -t d | sort"), "d1/\nd1/sub/\nd2/\n", ""),
        (format!("{make}fd -H hidden"), ".hidden.txt\n", ""),
        (format!("{make}fd ^x | sort"), "d1/x.txt\nd2/x.txt\n", ""),
        (format!("{make}fd -g '*.txt' | sort"), "a.txt\nd1/sub/y.txt\nd1/x.txt\nd2/x.txt\n", ""),
        (format!("{make}fd x d1 | sort"), "d1/sub/y.txt\nd1/x.txt\n", ""),
        (format!("{make}fd --max-depth 1 | sort"), "a.txt\nb.md\nd1/\nd2/\n", ""),
        (format!("{make}fd X; echo $?"), "0\n", ""),
        (format!("{make}fd -p sub | sort"), "d1/sub/\nd1/sub/y.txt\n", ""),
        (format!("{make}printf 'd2\\n' > .ignore; fd x | sort"), "a.txt\nd1/sub/y.txt\nd1/x.txt\n", ""),
        (format!("{make}fd -t f -x echo 'got {{/}}' | sort"), "got a.txt\ngot b.md\ngot x.txt\ngot x.txt\ngot y.txt\n", ""),
        (format!("{make}fd -a y | sed 's|.*/t/|/|'"), "/d1/sub/y.txt\n", ""),
        (
            format!("{make}fd x nothere; echo $?"),
            "1\n",
            "[fd error]: Search path \"nothere\" is not a directory.\n[fd error]: No valid search paths given.\n",
        ),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out, err)| (c.as_str(), *out, *err, 0)).collect();
    let bad = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of 15 differ:\n{}", bad.len(), bad.join("\n"));
}

/// Serves fixed answers on 127.0.0.1 for `fetch`'s rows, until the test
/// ends: `/page` (HTML), `/data` (JSON), `/moved` (a redirect to `/page`),
/// `/private` (a redirect to a private address), `/long` (a page of 4 sections), `/count` (how often it was asked),
/// `/tagged` (with an `ETag`, and 304 when asked `If-None-Match` it), anything else 404.
fn serve_pages() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        // How often `/count` and `/tagged` have been answered in full.
        let (mut count, mut tagged) = (0, 0);
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let text = String::from_utf8_lossy(&request);
            let path = text.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let page = concat!(
                "<html><head><title>T</title><style>p{}</style></head><body>",
                "<h1>Hello &amp; welcome</h1><p>Some <b>bold</b> and <a href=\"/data\">a link</a>.</p>",
                "<ul><li>one</li><li>two</li></ul><pre>x = 1\n  y</pre><script>alert(1)</script></body></html>",
            );
            let asked_unchanged = text.to_ascii_lowercase().contains("if-none-match: \"v1\"");
            let (status, kind, body, extra) = match path.split('?').next().unwrap_or("") {
                "/count" => {
                    count += 1;
                    ("200 OK", "text/plain", format!("{count}\n"), String::new())
                }
                "/tagged" if asked_unchanged => ("304 Not Modified", "text/plain", String::new(), "ETag: \"v1\"\r\n".to_owned()),
                "/tagged" => {
                    tagged += 1;
                    ("200 OK", "text/plain", format!("tagged {tagged}\n"), "ETag: \"v1\"\r\n".to_owned())
                }
                "/page" => ("200 OK", "text/html; charset=utf-8", page.to_owned(), String::new()),
                "/data" => ("200 OK", "application/json", "{\"k\":1}\n".to_owned(), String::new()),
                "/long" => {
                    let parts: String = (1..=4).map(|n| format!("<h2>Part {n}</h2><p>{}</p>", "word ".repeat(200))).collect();
                    ("200 OK", "text/html", format!("<html><body>{parts}</body></html>"), String::new())
                }
                "/site" => {
                    let body = format!(
                        "<nav><ul><li><a href=\"/\">Home</a></li></ul></nav><main><h2>Site doc</h2><p>{}</p></main><footer>copyright</footer>",
                        "word ".repeat(60)
                    );
                    ("200 OK", "text/html", format!("<html><body>{body}</body></html>"), String::new())
                }
                "/moved" => ("301 Moved Permanently", "text/plain", String::new(), "Location: /page\r\n".to_owned()),
                "/private" => ("302 Found", "text/plain", String::new(), "Location: http://10.1.2.3/x\r\n".to_owned()),
                // As Marginalia's search API: its one result names the query
                // and the API-Key it was asked with.
                "/search" if path.contains("query=busy") => {
                    ("429 Too Many Requests", "text/plain", "QPM Limit Exceeded".to_owned(), String::new())
                }
                "/search" if path.contains("query=nothing") => ("200 OK", "application/json", "{\"results\":[]}".to_owned(), String::new()),
                "/search" => {
                    let key = text.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("api-key:").map(|_| l[8..].trim().to_owned()));
                    let query = path.split_once('?').map_or("", |(_, q)| q);
                    let title = format!("asked {query} with {}", key.unwrap_or_default());
                    let body = serde_json::json!({"query": query, "license": "CC-BY-NC-SA 4.0", "results": [
                        {"url": "https://a.example/", "title": title, "description": "the first"},
                        {"url": "https://b.example/", "title": "B", "description": ""}]});
                    ("200 OK", "application/json", body.to_string(), String::new())
                }
                _ => ("404 Not Found", "text/plain", "nothing here\n".to_owned(), String::new()),
            };
            let length = body.len();
            let head = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\n{extra}Connection: close\r\n\r\n");
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        }
    });
    port
}

/// `fetch` reads a web page with lajush's own HTTP client and shows HTML as
/// markdown, other text as it is; it follows redirects, reports an HTTP
/// error with status 22 (as `curl -f`), and refuses private addresses.
#[test]
fn fetch_reads_pages_as_markdown() {
    let d = command_fixtures("fetch");
    let port = serve_pages();
    let url = format!("http://127.0.0.1:{port}");
    let run = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let refused = |url: &str, ip: &str| format!("fetch: {url}: refusing a private address ({ip})\n");
    let page = "# Hello & welcome\n\nSome **bold** and [a link](URL/data).\n\n- one\n- two\n\n```\nx = 1\n  y\n```\n".replace("URL", &url);
    let rows: Vec<(String, String, String)> = vec![
        (format!("fetch {url}/page"), page.clone(), String::new()),
        (format!("fetch {url}/moved"), page, String::new()),
        (format!("fetch {url}/data"), "{\"k\":1}\n".to_owned(), String::new()),
        (format!("fetch --raw {url}/page | head -c 6"), "<html>".to_owned(), String::new()),
        (format!("fetch -o got.html {url}/page && head -c 6 got.html"), "<html>".to_owned(), String::new()),
        (format!("fetch {url}/none; echo $?"), "nothing here\n22\n".to_owned(), format!("fetch: {url}/none: HTTP 404 Not Found\n")),
        (format!("fetch {url}/private; echo $?"), "1\n".to_owned(), refused("http://10.1.2.3/x", "10.1.2.3")),
        (
            "fetch http://169.254.169.254/latest; echo $?".to_owned(),
            "1\n".to_owned(),
            refused("http://169.254.169.254/latest", "169.254.169.254"),
        ),
        ("fetch ftp://x/y; echo $?".to_owned(), "2\n".to_owned(), "fetch: ftp://x/y: only http and https URLs can be fetched\n".to_owned()),
        // A page is kept: asked again, its server is not; `--fresh` asks it,
        // and a page it says is unchanged (304, by its ETag) is the copy
        // kept. The query makes the address this run's own, as pages are
        // kept across runs.
        (
            format!("fetch {url}/count?{run}; fetch {url}/count?{run}; fetch --fresh {url}/count?{run}"),
            "1\n1\n2\n".to_owned(),
            String::new(),
        ),
        (format!("fetch {url}/tagged?{run}; fetch --fresh {url}/tagged?{run}"), "tagged 1\ntagged 1\n".to_owned(), String::new()),
        // Of a page only its content is shown: here its main element, not
        // its menu or footer; `--whole-page` shows those too.
        (format!("fetch {url}/site"), format!("## Site doc\n\n{}\n", "word ".repeat(60).trim_end()), String::new()),
        (format!("fetch --whole-page {url}/site | head -1"), format!("- [Home]({url}/)\n"), String::new()),
        // A long page comes as a map of its headings, then a part of it.
        (format!("fetch {url}/long | grep -c '^[0-9]*: ## Part'"), "4\n".to_owned(), String::new()),
        (format!("fetch --section 'part 2' {url}/long | sed -n 2p"), "## Part 2\n".to_owned(), String::new()),
        (format!("fetch --full {url}/long | grep -c '^## Part'"), "4\n".to_owned(), String::new()),
        (
            format!("fetch --find nothing-here {url}/long; echo $?"),
            "1\n".to_owned(),
            format!("fetch: {url}/long: no line holds 'nothing-here'\n"),
        ),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out, err)| (c.as_str(), out.as_str(), err.as_str(), 0)).collect();
    let bad = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// `websearch` asks Marginalia's search API (here a stand-in on 127.0.0.1,
/// by `LAJUSH_WEBSEARCH_URL`) with the shared key `public` or the one in
/// `MARGINALIA_API_KEY`, and prints each result's title, address and
/// description; a busy shared key, no results and a bad `-n` are reported.
#[test]
fn websearch_prints_what_marginalia_finds() {
    let d = command_fixtures("websearch");
    let port = serve_pages();
    let at = format!("export LAJUSH_WEBSEARCH_URL=http://127.0.0.1:{port}/search; ");
    let found = |asked: &str| {
        format!(
            "1. asked {asked}\n   https://a.example/\n   the first\n2. B\n   https://b.example/\n\
             [results from Marginalia Search, CC-BY-NC-SA 4.0]\n"
        )
    };
    let rows: Vec<(String, String, String)> = vec![
        (format!("{at}websearch rust tokio"), found("query=rust+tokio&count=10 with public"), String::new()),
        (format!("{at}websearch -n 2 'a&b'"), found("query=a%26b&count=2 with public"), String::new()),
        (
            format!("{at}MARGINALIA_API_KEY=mine; export MARGINALIA_API_KEY; websearch x"),
            found("query=x&count=10 with mine"),
            String::new(),
        ),
        (
            format!("{at}websearch busy; echo $?"),
            "1\n".to_owned(),
            "websearch: HTTP 429 Too Many Requests; the shared key 'public' is over its limit: try again in a minute, \
             or set MARGINALIA_API_KEY to a key of your own\n"
                .to_owned(),
        ),
        (format!("{at}websearch nothing; echo $?"), "1\n".to_owned(), "websearch: nothing found for 'nothing'\n".to_owned()),
        (
            format!("{at}websearch -n 0 x; echo $?"),
            "2\n".to_owned(),
            "websearch: -n takes 1 to 100, not '0'\nusage: websearch [-n N] QUERY...\n".to_owned(),
        ),
        ("websearch; echo $?".to_owned(), "2\n".to_owned(), "usage: websearch [-n N] QUERY...\n".to_owned()),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out, err)| (c.as_str(), out.as_str(), err.as_str(), 0)).collect();
    let bad = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// `peek` shows a short file whole and a long one as a map of its headings
/// with their line numbers; `--section`, `--find`, `--query` and `--lines` show a part,
/// `--full` all of it.
#[test]
fn peek_reads_a_long_file_in_parts() {
    let d = command_fixtures("peek");
    // 4 headings, each over the numbers 1 to 300: 1204 lines, 4408 bytes.
    let make = "for n in 1 2 3 4; do echo \"## Part $n\"; seq 300; done > a.md; ";
    let map = "[1204 lines, 4408 bytes; read a part with --section TEXT, --find TEXT, --query WORDS or --lines A-B, all of it with --full]\n\
               1: ## Part 1\n302: ## Part 2\n603: ## Part 3\n904: ## Part 4\n";
    let rows: Vec<(String, &str, &str, i32)> = vec![
        (format!("{make}peek a.md"), map, "", 0),
        (format!("{make}peek --section 'part 4' a.md | head -3"), "[lines 904-1204 of 1204]\n## Part 4\n1\n", "", 0),
        (format!("{make}peek --find 299 a.md"), "300: 299\n601: 299\n902: 299\n1203: 299\n", "", 0),
        (format!("{make}peek --lines 2-3 a.md"), "[lines 2-3 of 1204]\n1\n2\n", "", 0),
        // Parts of 40 lines at most; the four holding 299 score the same, so
        // they come in the order they are in.
        (
            format!("{make}peek --query 299 a.md | head -2"),
            "[4 of 4 parts hold a word of '299', best first]\n[lines 281-301, under ## Part 1]\n",
            "",
            0,
        ),
        (format!("{make}peek --full a.md | wc -l"), "1204\n", "", 0),
        (format!("{make}peek --section nope a.md; echo $?"), "1\n", "peek: a.md: no heading holds 'nope'\n", 0),
        (format!("{make}peek --lines 0 a.md; echo $?"), "2\n", "peek: --lines takes A-B, A- or A (lines from 1), not '0'\n", 0),
        ("echo hi > s.md; peek s.md".to_owned(), "hi\n", "", 0),
        ("peek nope.md; echo $?".to_owned(), "1\n", "peek: nope.md: No such file or directory\n", 0),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out, err, code)| (c.as_str(), *out, *err, *code)).collect();
    let bad = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// An MSYS drive path (`/c/dir/f`) names drive C in every command that
/// takes files, as in Git Bash. Before, `ls` and the bundled commands (`cp`,
/// `mv`, `rm`, `mkdir`, `touch`, `tee`, …, run as programs of their own) read
/// it as `\c\dir\f` on the current drive, so `mkdir -p /c/x` made `D:\c\x`.
/// Each row reaches the fixture folder by its MSYS path and checks the
/// result by a relative one.
#[cfg(windows)]
#[test]
fn msys_drive_paths_name_drives_in_file_commands() {
    let d = command_fixtures("msys");
    let text = d.to_str().unwrap().trim_start_matches(r"\\?\").replace('\\', "/");
    let (drive, rest) = text.split_once(':').unwrap();
    let m = format!("/{}{rest}", drive.to_ascii_lowercase());
    let listed = format!("{m}/b\n");
    let found = format!("{m}/q\n{m}/q/r\n");
    let rows: Vec<(String, &str, &str, i32)> = vec![
        (format!("mkdir -p {m}/a && touch {m}/a/t && ls a"), "t\n", "", 0),
        (format!("echo b > b; ls {m}/b"), listed.as_str(), "", 0),
        (format!("echo hi | tee {m}/c >/dev/null; cat c"), "hi\n", "", 0),
        (format!("echo e > e; cp {m}/e {m}/f; cat f"), "e\n", "", 0),
        (format!("echo g > g; mv {m}/g {m}/h; cat h; test -e g; echo $?"), "g\n1\n", "", 0),
        (format!("echo i > i; rm {m}/i; test -e i; echo $?"), "1\n", "", 0),
        (format!("mkdir j; rmdir {m}/j; test -e j; echo $?"), "1\n", "", 0),
        (format!("echo k > k; md5sum {m}/k | cut -c1-8"), "ccc87e72\n", "", 0),
        (format!("echo l > l; nl {m}/l"), "     1\tl\n", "", 0),
        // The value of a `--name=value` option is a path too.
        (format!("mkdir n; echo o > o; cp --target-directory={m}/n o; cat n/o"), "o\n", "", 0),
        (format!("echo p > p; realpath -e {m}/p >/dev/null; echo $?"), "0\n", "", 0),
        (format!("mkdir q; echo r > q/r; find {m}/q"), found.as_str(), "", 0),
        (format!("echo s > s; find s -samefile {m}/s"), "s\n", "", 0),
        (format!("echo t > t; find {m}/t -exec cat {{}} \\;"), "t\n", "", 0),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out, err, code)| (c.as_str(), *out, *err, *code)).collect();
    let bad = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// A name that is not there leads to nothing by `..` either: Windows takes `x/..` away unseen, so `rm -rf x/../dir` emptied `dir` (#166).
#[test]
fn a_missing_folder_has_no_parent() {
    let d = command_fixtures("parents");
    let rows = [
        ("mkdir -p s/deep; rm -rf ./x/../s/deep; ls s", "deep\n"),
        ("mkdir s; echo a > s/f; rm -f x/../s/f; cat s/f", "a\n"),
        ("mkdir s; echo a > s/f; mv x/../s/f g 2>/dev/null; echo $?; ls s", "1\nf\n"),
        ("mkdir s; echo a > s/f; cat x/../s/f 2>/dev/null; echo $?", "1\n"),
        ("mkdir s; echo a > s/f; ls x/../s 2>/dev/null; echo $?", "2\n"),
        ("mkdir s; echo a > s/f; find x/../s 2>/dev/null; echo $?", "1\n"),
        ("mkdir s; { echo a > x/../s/f; } 2>/dev/null; echo $?; ls s", "1\n"),
        ("cd x/.. 2>/dev/null; echo $?", "1\n"),
        ("[ -e x/.. ]; echo $?", "1\n"),
        ("mkdir s; echo a > f; cat s/../f; ls -d s/..", "a\ns/..\n"),
        ("mkdir s; echo a > f; cd s; cp ../f ../g; cd ../s/..; cat g", "a\n"),
        ("mkdir -p x/../y; ls -d x y", "x\ny\n"),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|&(c, out)| (c, out, "", 0)).collect();
    let bad = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// Paths that the shell gives a script have `/` between names on Windows too, so that `${x##*/}` is the last one (#166).
#[cfg(windows)]
#[test]
fn paths_for_scripts_have_slashes() {
    let d = command_fixtures("slashes");
    let rows = [
        ("mkdir s; cd s; x=$(pwd); echo ${x##*/}", "s\n"),
        ("mkdir s; cd s; x=$(pwd -P); echo ${x##*/}", "s\n"),
        ("mkdir s; cd s; echo ${PWD##*/}; cd ..; echo ${OLDPWD##*/}", "s\ns\n"),
        ("mkdir s; cd -P s; echo ${PWD##*/}; case $PWD in [A-Z]:/*) echo drive;; esac", "s\ndrive\n"),
        ("mkdir s; (cd s; bash -c 'echo ${PWD##*/}')", "s\n"),
        ("mkdir h; export HOME=$PWD/h; cd; echo ${PWD##*/}; x=~/f; echo ${x##*/}", "h\nf\n"),
        ("for v in \"$HOME\" \"$TMPDIR\" \"$PWD\" ~; do case $v in *\\\\*) echo \"$v\";; esac; done", ""),
        ("x=$(command -v cmd); echo ${x##*/} | tr A-Z a-z; x=$(type -p cmd); echo ${x##*/} | tr A-Z a-z", "cmd.exe\ncmd.exe\n"),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|&(c, out)| (c, out, "", 0)).collect();
    let bad = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// A read-only file is replaced and removed as on Unix, where only the folder decides; Windows refuses both (#166).
#[test]
fn a_read_only_file_is_replaced() {
    let d = command_fixtures("readonly");
    let make = "echo a > f; chmod 444 f; ";
    let rows = [
        ("sed -i s/a/b/ f; echo $?; cat f; ls -l f | cut -c1-10; ls -A | grep '^sed' || :", "0\nb\n-r--r--r--\n"),
        ("sed -i.old s/a/b/ f; echo $?; cat f f.old", "0\nb\na\n"),
        ("echo b | gzip > g.gz; echo c > g; chmod 444 g; gunzip -f g.gz; echo $?; cat g", "0\nb\n"),
        ("gzip f; echo $?; ls -A f*", "0\nf.gz\n"),
        ("mkdir t; echo b > t/f; tar -cf t.tar -C t f; tar -xf t.tar; echo $?; cat f", "0\nb\n"),
        ("printf -- '--- f\\n+++ f\\n@@ -1 +1 @@\\n-a\\n+b\\n' | patch -s f > said; echo $?; cat f", "0\nb\n"),
        ("find . -name f -delete; echo $?; ls -A f || :", "0\n"),
        ("rm -f f; echo $?; ls -A f || :", "0\n"),
        ("echo b > g; mv -f g f; echo $?; cat f", "0\nb\n"),
        ("echo b > g; cp -f g f; echo $?; cat f", "0\nb\n"),
        ("mkdir s; mv f s; rm -rf s; echo $?; ls -A s || :", "0\n"),
    ];
    let rows: Vec<(String, &str)> = rows.iter().map(|(script, out)| (format!("exec 2>/dev/null; {make}{script}"), *out)).collect();
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out)| (c.as_str(), *out, "", 0)).collect();
    let bad: Vec<String> = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// `bash` and `sh` run lajush itself as a new shell, as Git Bash runs a new
/// bash: exported variables pass, other variables and functions do not, and
/// the caller's folder stays its own. (Before, `bash` reached WSL's bash.exe
/// on PATH and `sh` was not found.) Recorded from Git Bash 5.
#[test]
fn bash_and_sh_run_a_new_shell() {
    let d = command_fixtures("sh");
    let bad = outcomes_differ(
        &d,
        &[
            ("sh -c 'echo hi $0 $1' me arg", "hi me arg\n", "", 0),
            ("sh -c 'echo $0'", "sh\n", "", 0),
            ("bash -c 'echo $0'", "bash\n", "", 0),
            ("x=1; export y=2; bash -c 'echo \"[$x][$y]\"'", "[][2]\n", "", 0),
            ("printf 'echo from script $1\\n' > s.sh; bash s.sh a", "from script a\n", "", 0),
            ("echo 'echo piped' | sh", "piped\n", "", 0),
            ("bash -c 'exit 3'; echo $?", "3\n", "", 0),
            ("bash -e -c 'false; echo no'; echo $?", "1\n", "", 0),
            ("f(){ echo f; }; bash -c 'f' 2>/dev/null; echo $?", "127\n", "", 0),
            ("bash -c 'echo \"$#:$*\"' n a 'b c'", "2:a b c\n", "", 0),
            ("mkdir w && cd w && sh -c 'mkdir sub; cd sub; basename \"$PWD\"'; basename \"$PWD\"", "sub\nw\n", "", 0),
            ("bash -o pipefail -c 'false | true'; echo $?", "1\n", "", 0),
            ("sh -c 'type -t grep'; bash -c 'type -t sh'", "builtin\nbuiltin\n", "", 0),
            ("mkdir sh bash && sh -c 'echo ok' && bash -c 'echo ok'", "ok\nok\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 14 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `egrep`/`fgrep` (GNU grep 3.0's scripts), `gzip`/`gunzip`/`zcat` (GNU
/// gzip) and `dos2unix`/`unix2dos` answer as Git Bash's do. Recorded from
/// Git Bash, standard error joined to standard output.
#[test]
fn egrep_gzip_and_dos2unix_answer_as_git_bash_does() {
    let d = command_fixtures("gz");
    let rows = [
        ("printf 'one\\ntwo\\nthree\\n' > x.txt; egrep 'o|e' x.txt; echo $?", "one\ntwo\nthree\n0\n"),
        ("printf 'a.b\\naxb\\n' > d.txt; fgrep 'a.b' d.txt; echo $?", "a.b\n0\n"),
        (
            "mkdir w && cd w && printf 'hello gzip\\n' > g.txt; gzip g.txt; ls; zcat g.txt.gz; gunzip g.txt.gz; cat g.txt; ls",
            "g.txt.gz\nhello gzip\nhello gzip\ng.txt\n",
        ),
        ("mkdir w && cd w && printf 'x\\n' > k.txt; gzip -k k.txt; ls; gzip -d -c k.txt.gz", "k.txt\nk.txt.gz\nx\n"),
        ("printf 'abc\\n' | gzip | gunzip", "abc\n"),
        ("printf 'x\\n' > k.txt; gzip k.txt; gzip k.txt.gz 2>&1; echo $?", "gzip: k.txt.gz already has .gz suffix -- unchanged\n0\n"),
        ("gunzip nothere.gz 2>&1; echo $?", "gzip: nothere.gz: No such file or directory\n1\n"),
        (
            "printf 'a\\r\\nb\\r\\n' > w.txt; dos2unix w.txt 2>&1; od -c w.txt | head -2",
            "dos2unix: converting file w.txt to Unix format...\n0000000   a  \\n   b  \\n\n0000004\n",
        ),
        (
            "printf 'a\\nb\\n' > u.txt; unix2dos u.txt 2>&1; od -c u.txt | head -2",
            "unix2dos: converting file u.txt to DOS format...\n0000000   a  \\r  \\n   b  \\r  \\n\n0000006\n",
        ),
        ("printf 'a\\r\\n' | dos2unix | od -An -c", "   a  \\n\n"),
        ("printf 'a\\r\\n' > w.txt; dos2unix -q w.txt; echo $?", "0\n"),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|&(c, out)| (c, out, "", 0)).collect();
    let bad = own_tools_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of 11 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `tree` lists folders as `tree` 2 does in a UTF-8 locale, not as Windows'
/// `tree.com`. Expected text recorded from tree 2.1.1 (Ubuntu 24.04), which
/// counts each root it lists as a directory and marks it with `-F` too.
#[test]
fn tree_lists_folders_as_tree_does() {
    let d = command_fixtures("tree");
    let make = "mkdir -p t/d1/sub t/d2 && : > t/a.txt && : > t/d1/x.txt && : > t/d1/sub/y.txt && : > t/.h; ";
    let full = "t\n├── a.txt\n├── d1\n│   ├── sub\n│   │   └── y.txt\n│   └── x.txt\n└── d2\n\n4 directories, 3 files\n";
    let rows: Vec<(String, &str)> = vec![
        (format!("{make}tree t"), full),
        (format!("{make}tree -L 1 t"), "t\n├── a.txt\n├── d1\n└── d2\n\n3 directories, 1 file\n"),
        (format!("{make}tree -d t"), "t\n├── d1\n│   └── sub\n└── d2\n\n4 directories\n"),
        (format!("{make}tree --noreport -I 'd*' t"), "t\n└── a.txt\n"),
        (format!("{make}tree -F --noreport -L 1 t"), "t/\n├── a.txt\n├── d1/\n└── d2/\n"),
        (
            format!("{make}tree -F -f -L 2 t"),
            "t/\n├── t/a.txt\n├── t/d1/\n│   ├── t/d1/sub/\n│   └── t/d1/x.txt\n└── t/d2/\n\n4 directories, 2 files\n",
        ),
        (
            format!("{make}tree t t/d1"),
            "t\n├── a.txt\n├── d1\n│   ├── sub\n│   │   └── y.txt\n│   └── x.txt\n└── d2\nt/d1\n├── sub\n│   └── y.txt\n└── x.txt\n\n6 directories, 5 files\n",
        ),
        (format!("{make}tree -a -i -L 1 t"), "t\n.h\na.txt\nd1\nd2\n\n3 directories, 2 files\n"),
        (
            format!("{make}tree --dirsfirst t"),
            "t\n├── d1\n│   ├── sub\n│   │   └── y.txt\n│   └── x.txt\n├── d2\n└── a.txt\n\n4 directories, 3 files\n",
        ),
        (format!("{make}tree -P 'x*' t"), "t\n├── d1\n│   ├── sub\n│   └── x.txt\n└── d2\n\n4 directories, 1 file\n"),
        (
            format!("{make}tree -L 1 t nothere; echo $?"),
            "t\n├── a.txt\n├── d1\n└── d2\nnothere  [error opening dir]\n\n3 directories, 1 file\n2\n",
        ),
        ("tree nothere; echo $?".to_owned(), "nothere  [error opening dir]\n\n0 directories, 0 files\n2\n"),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out)| (c.as_str(), *out, "", 0)).collect();
    let bad = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// `pgrep`, `pkill` and `killall` find Windows processes by name without
/// `.exe`, as procps and psmisc find them; messages and statuses follow
/// their manuals.
#[cfg(windows)]
#[test]
fn pgrep_and_pkill_find_processes_by_name() {
    let d = command_fixtures("pgrep");
    let bad = outcomes_differ(
        &d,
        &[
            (
                "cp \"$(command -v ping)\" lajushping.exe && { ./lajushping.exe -n 30 127.0.0.1 >/dev/null & }; sleep 1; \
                 pgrep -x lajushping >/dev/null && echo found; pkill -x lajushping; sleep 1; pgrep -x lajushping; echo $?",
                "found\n1\n",
                "",
                0,
            ),
            ("pgrep -c nothing_here_x; echo $?", "0\n1\n", "", 0),
            ("killall nothing_here_x; echo $?", "1\n", "nothing_here_x: no process found\n", 0),
            ("pgrep; echo $?", "2\n", "pgrep: no matching criteria specified\nUsage: pgrep [options] PATTERN\n", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 4 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `chmod`, `tar` (with gzip, xz and bzip2), `xz`, `bzip2` and `iconv`
/// answer as Git Bash's GNU tools do. Recorded from Git Bash, standard
/// error joined to standard output.
#[test]
fn chmod_tar_xz_bzip2_and_iconv_answer_as_git_bash_does() {
    let d = command_fixtures("tar");
    let tree = "mkdir -p d/s && printf 'a\\n' > d/a.txt && printf 'b\\n' > d/s/b.txt";
    let chmod = [
        ("printf 'x\\n' > f; chmod +x f; echo $?; chmod 644 f; echo $?; chmod -R u+w .; echo $?", "0\n0\n0\n", "", 0),
        ("chmod +x nothere 2>&1; echo $?", "chmod: cannot access 'nothere': No such file or directory\n1\n", "", 0),
    ];
    let usage = [("chmod 2>&1; echo $?", "chmod: missing operand\nTry 'chmod --help' for more information.\n1\n", "", 0)];
    let rows: Vec<(String, &str)> = vec![
        (format!("{tree} && tar -cf t.tar d && tar -tf t.tar"), "d/\nd/a.txt\nd/s/\nd/s/b.txt\n"),
        (format!("{tree} && tar -czf t.tgz d && rm -r d && tar -xzvf t.tgz && cat d/s/b.txt"), "d/\nd/a.txt\nd/s/\nd/s/b.txt\nb\n"),
        (
            format!("{tree} && rm -r d/s && tar -cvf t.tar d; tar -tvf t.tar | awk '{{print $1, $3, $6}}'"),
            "d/\nd/a.txt\ndrwxr-xr-x 0 d/\n-rw-r--r-- 2 d/a.txt\n",
        ),
        (format!("{tree} && tar -cf t.tar -C d a.txt && tar -tf t.tar && mkdir o && tar -xf t.tar -C o && cat o/a.txt"), "a.txt\na\n"),
        (
            "tar -xf nothere.tar 2>&1; echo $?".to_owned(),
            "tar: nothere.tar: Cannot open: No such file or directory\ntar: Error is not recoverable: exiting now\n2\n",
        ),
        (
            format!("{tree} && rm -r d/s && tar -cJf t.txz d && tar -tJf t.txz && tar -cjf t.tbz d && tar -tjf t.tbz"),
            "d/\nd/a.txt\nd/\nd/a.txt\n",
        ),
        (
            "printf 'hello xz\\n' > x.txt && xz x.txt && ls x.* && xz -dc x.txt.xz && unxz x.txt.xz && cat x.txt".to_owned(),
            "x.txt.xz\nhello xz\nhello xz\n",
        ),
        (
            "printf 'hello bz\\n' > b.txt && bzip2 b.txt && ls b.* && bzcat b.txt.bz2 && bunzip2 b.txt.bz2 && cat b.txt".to_owned(),
            "b.txt.bz2\nhello bz\nhello bz\n",
        ),
        ("printf 'abc\\n' | xz | xz -d; printf 'abc\\n' | bzip2 | bzip2 -d".to_owned(), "abc\nabc\n"),
        ("printf 'caf\\xe9\\n' | iconv -f latin1 -t utf-8".to_owned(), "café\n"),
        ("printf 'caf\\xc3\\xa9\\n' | iconv -f utf-8 -t utf-16le | od -An -tx1".to_owned(), " 63 00 61 00 66 00 e9 00 0a 00\n"),
        (
            "printf 'x\\n' | iconv -f nothing -t utf-8 2>&1; echo $?".to_owned(),
            "iconv: conversion from nothing unsupported\niconv: try 'iconv -l' to get the list of supported encodings\n1\n",
        ),
        ("printf 'caf\\xc3\\xa9\\n' | iconv -f utf-8 -t ascii 2>&1; echo $?".to_owned(), "caf\niconv: (stdin):1:3: cannot convert\n1\n"),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out)| (c.as_str(), *out, "", 0)).collect();
    let mut bad = own_tools_differ(&d, &cases);
    bad.extend(outcomes_differ(&d, &chmod));
    if cfg!(windows) {
        bad.extend(outcomes_differ(&d, &usage));
    }
    assert!(bad.is_empty(), "{} of 16 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `unzip` answers as Git Bash's Info-ZIP unzip 6.00 does (recorded there,
/// on archives Windows' bsdtar wrote: deflated and stored members, sizes
/// only in the central directory): listing, extracting, `-q`, `-p`,
/// `-d`, `-o`, `-n`, named and wildcard members, a member already
/// there with nobody to ask, and its messages for a missing or bad archive.
#[test]
fn unzip_reads_what_windows_tar_wrote() {
    let d = command_fixtures("unzip_bsdtar");
    let t = "export TZ=UTC-8; echo UEsDBBQAAAAAAG5ui10AAAAAAAAAAAAAAAACACAAZC91eAsAAQQAAAAABAAAAABVVA0AB2CPG2tgjxtrYI8ba1BLAwQUAAgACABubotdAAAAAAAAAAAAAAAABwAgAGQvYS50eHR1eAsAAQQAAAAABAAAAABVVA0AB2CPG2tgjxtrYI8ba0vkAgBQSwcIB6Hq3QQAAAACAAAAUEsDBBQAAAAAAG5ui10AAAAAAAAAAAAAAAAEACAAZC9zL3V4CwABBAAAAAAEAAAAAFVUDQAHYI8ba2CPG2tgjxtrUEsDBBQACAAIAG5ui10AAAAAAAAAAAAAAAAJACAAZC9zL2IudHh0dXgLAAEEAAAAAAQAAAAAVVQNAAdgjxtrYI8ba2CPG2tLSuICAFBLBwhnJgwDBQAAAAMAAABQSwECFAMUAAAAAABubotdAAAAAAAAAAAAAAAAAgAYAAAAAAAAAAAA/0EAAAAAZC91eAsAAQQAAAAABAAAAABVVAUAAWCPG2tQSwECFAMUAAgACABubotdB6Hq3QQAAAACAAAABwAYAAAAAAAAAAAAtoFAAAAAZC9hLnR4dHV4CwABBAAAAAAEAAAAAFVUBQABYI8ba1BLAQIUAxQAAAAAAG5ui10AAAAAAAAAAAAAAAAEABgAAAAAAAAAAAD/QZkAAABkL3MvdXgLAAEEAAAAAAQAAAAAVVQFAAFgjxtrUEsBAhQDFAAIAAgAbm6LXWcmDAMFAAAAAwAAAAkAGAAAAAAAAAAAALaB2wAAAGQvcy9iLnR4dHV4CwABBAAAAAAEAAAAAFVUBQABYI8ba1BLBQYAAAAABAAEAC4BAAA3AQAAAAA= | base64 -d > t.zip; ";
    let s = "export TZ=UTC-8; echo UEsDBBQAAAAAAG5ui10AAAAAAAAAAAAAAAACACAAZC91eAsAAQQAAAAABAAAAABVVA0AB2CPG2tgjxtrYI8ba1BLAwQKAAgAAABubotdAAAAAAAAAAAAAAAABwAgAGQvYS50eHR1eAsAAQQAAAAABAAAAABVVA0AB2CPG2tgjxtrYI8ba2EKUEsHCAeh6t0CAAAAAgAAAFBLAwQUAAAAAABubotdAAAAAAAAAAAAAAAABAAgAGQvcy91eAsAAQQAAAAABAAAAABVVA0AB2CPG2tgjxtrYI8ba1BLAwQKAAgAAABubotdAAAAAAAAAAAAAAAACQAgAGQvcy9iLnR4dHV4CwABBAAAAAAEAAAAAFVUDQAHYI8ba2CPG2tgjxtrYmIKUEsHCGcmDAMDAAAAAwAAAFBLAQIUAxQAAAAAAG5ui10AAAAAAAAAAAAAAAACABgAAAAAAAAAAAD/QQAAAABkL3V4CwABBAAAAAAEAAAAAFVUBQABYI8ba1BLAQIKAwoACAAAAG5ui10HoerdAgAAAAIAAAAHABgAAAAAAAAAAAC2gUAAAABkL2EudHh0dXgLAAEEAAAAAAQAAAAAVVQFAAFgjxtrUEsBAhQDFAAAAAAAbm6LXQAAAAAAAAAAAAAAAAQAGAAAAAAAAAAAAP9BlwAAAGQvcy91eAsAAQQAAAAABAAAAABVVAUAAWCPG2tQSwECCgMKAAgAAABubotdZyYMAwMAAAADAAAACQAYAAAAAAAAAAAAtoHZAAAAZC9zL2IudHh0dXgLAAEEAAAAAAQAAAAAVVQFAAFgjxtrUEsFBgAAAAAEAAQALgEAADMBAAAAAA== | base64 -d > s.zip; ";
    let entries = "        0  2026-12-11 13:51   d/\n        2  2026-12-11 13:51   d/a.txt\n        0  2026-12-11 13:51   d/s/\n        3  2026-12-11 13:51   d/s/b.txt\n";
    let head = "Archive:  t.zip\n  Length      Date    Time    Name\n---------  ---------- -----   ----\n";
    let list = format!("{head}{entries}---------                     -------\n        5                     4 files\n");
    let some = format!(
        "{head}        0  2026-12-11 13:51   d/s/\n        3  2026-12-11 13:51   d/s/b.txt\n---------                     -------\n        3                     2 files\n"
    );
    let made = "Archive:  t.zip\n   creating: d/\n  inflating: d/a.txt                 \n   creating: d/s/\n  inflating: d/s/b.txt               \n";
    let stored = "Archive:  s.zip\n   creating: d/\n extracting: d/a.txt                 \n   creating: d/s/\n extracting: d/s/b.txt               \n";
    let asked = "Archive:  t.zip\nreplace d/a.txt? [y]es, [n]o, [A]ll, [N]one, [r]ename:  NULL\n(EOF or read error, treating as \"[N]one\" ...)\n1\n";
    let bad = "Archive:  bad.zip\n  End-of-central-directory signature not found.  Either this file is not\n  a zipfile, or it constitutes one disk of a multi-part archive.  In the\n  latter case the central directory and zipfile comment will be found on\n  the last disk(s) of this archive.\nunzip:  cannot find zipfile directory in one of bad.zip or\n        bad.zip.zip, and cannot find bad.zip.ZIP, period.\n9\n";
    let rows: Vec<(String, String)> = vec![
        (format!("{t}unzip -l t.zip"), list),
        (format!("{t}unzip -l t.zip 'd/s/*'"), some),
        (format!("{t}unzip t.zip; echo $?; cat d/s/b.txt"), format!("{made}0\nbb\n")),
        (format!("{s}unzip s.zip; cat d/a.txt"), format!("{stored}a\n")),
        (format!("{t}unzip -q t.zip; echo $?; cat d/a.txt"), "0\na\n".to_owned()),
        (format!("{t}unzip -p t.zip d/s/b.txt"), "bb\n".to_owned()),
        (format!("{t}unzip -d x t.zip d/a.txt; cat x/d/a.txt"), "Archive:  t.zip\n  inflating: x/d/a.txt               \na\n".to_owned()),
        (format!("{t}unzip -q t.zip; unzip t.zip 2>&1; echo $?"), asked.to_owned()),
        (
            format!("{t}unzip -q t.zip; unzip -o t.zip; echo $?"),
            "Archive:  t.zip\n  inflating: d/a.txt                 \n  inflating: d/s/b.txt               \n0\n".to_owned(),
        ),
        (format!("{t}unzip -q t.zip; unzip -n t.zip; echo $?"), "Archive:  t.zip\n0\n".to_owned()),
        (format!("{t}unzip t.zip nothere 2>&1; echo $?"), "Archive:  t.zip\ncaution: filename not matched:  nothere\n11\n".to_owned()),
        (
            "unzip nothere.zip 2>&1; echo $?".to_owned(),
            "unzip:  cannot find or open nothere.zip, nothere.zip.zip or nothere.zip.ZIP.\n9\n".to_owned(),
        ),
        ("printf PK > bad.zip; unzip bad.zip 2>&1; echo $?".to_owned(), bad.to_owned()),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out)| (c.as_str(), out.as_str(), "", 0)).collect();
    let bad = own_tools_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of 13 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `zip` writes archives `unzip` reads back whole: `-r` for folders,
/// members deflated when that makes them smaller and stored otherwise,
/// `-q`, `-j` (names without folders), and status 12 when there is
/// nothing to add. Git Bash has no `zip`; its `adding:` lines are Info-ZIP's form.
#[test]
fn zip_writes_what_unzip_reads() {
    let d = command_fixtures("zip");
    let tree = "rm -rf d o z.zip && mkdir -p d/s && printf 'a\\n' > d/a.txt && yes | head -c 2000 > d/s/y.txt && ";
    let rows: Vec<(String, &str)> = vec![
        (
            format!("{tree}zip -r z.zip d"),
            "  adding: d/ (stored 0%)\n  adding: d/a.txt (stored 0%)\n  adding: d/s/ (stored 0%)\n  adding: d/s/y.txt (deflated 99%)\n",
        ),
        (format!("{tree}zip -qr z.zip d && unzip -q -d o z.zip && cmp d/s/y.txt o/d/s/y.txt && cat o/d/a.txt"), "a\n"),
        (format!("{tree}zip -qj z.zip d/a.txt d/s/y.txt && unzip -l z.zip | awk 'NR>3 && NR<6 {{print $1, $4}}'"), "2 a.txt\n2000 y.txt\n"),
        (format!("{tree}zip -q z.zip nothere 2> /dev/null; echo $?"), "12\n"),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out)| (c.as_str(), *out, "", 0)).collect();
    let bad = own_tools_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of 4 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `xz`, `bzip2` and `tar` read what Git Bash's GNU tools wrote (recorded
/// there: xz 5.8.1, bzip2 1.0.8, GNU tar 1.35, names past 100 bytes in GNU
/// and pax form), and `xz` and `bzip2` compress, not only store.
#[test]
fn xz_bzip2_and_tar_read_what_git_bash_wrote() {
    let d = command_fixtures("archive_fixtures");
    let xz = "/Td6WFoAAATm1rRGBMANCSEBFgAAAAAAAAAAAF9PM+QBAAhoZWxsbyB4egoAAAAAwUk6+mNSFFoAASkJZJIcHR+2830BAAAAAARZWg==";
    let bz = "QlpoOTFBWSZTWQ7qzPwAAAJRgAAQQAASRIAQIAAiGmjahDAgHNhR4u5IpwoSAd1Zn4A=";
    let gnu = "H4sIAAAAAAAAA+3W3wqCMBQG8F33FD6B7riz7bbufYnACqkUdEGP34yE/hBY5gz8fjdneOGmZ/tYnn8vEf1Iz2otpPHVcFtJSro+vxGklTTGEpMSMmUmEpHu+f5BTo1b11EkVvmxKIvG1WtX1SEm/g9xEifLrCp3WVHuR5qjbbBh7vr9XCVZ9bAX/C6xlkWUjbSeB13/Z2rA8c+TzQB9wwNGFaL/H+e/YtKM/A/hH/I/vRt3+W8U8j+E6fJ/G7uzm/rzZy9U/l/P/9v816/57+//MsQPmHn+H3z0L6ZeBAAAAAAAAAAAAAAAAPzMBYaQLlMAKAAA";
    let pax = "H4sIAAAAAAAAA+3WS07DMBAGYK97ipwg8WNsJ4su2LHkChYJEIk+lBgpx8dB5aHQpEUBp8D/bWZhqW4ynX+aZjeuu65cWTVtVs7AxvHAEL3UYFi5kMSEVtwYK0goxiVxI1nSTXzmt3lqvWvCV4lx1wWSebLx9aZaC1uYwgiudCrzgow1q3DmJs5ux86WfiY435yRz868o59xqzXjJlRDfRVh6t/mv8+CwfyTFizRP/rkB6/zf1Vu6m3d+sb5XRPj4sswq/8fVkc14VT+KzXovwrFIv9jEEome+cf1rN+CFPdPyVbHd1BhSSTq+M76P3s8w46nC39Xn+LGG3/cv4rkoKQ/zHE6v90/uth/muJ/I9CKLt0/t+lvvNYAsuIOv+j+T+c/5D/4f9/lJn85/n/uNveY04AAAAAAAAAAAAA/p5nKxmPIgAoAAA=";
    let list = "tar -tzf a.tgz | awk '{print length}' && tar -xzf a.tgz && cat d*/e*/f.txt";
    let rows = [
        format!("echo {xz} | base64 -d | xz -d"),
        format!("echo {bz} | base64 -d | bzip2 -d"),
        format!("echo {gnu} | base64 -d > a.tgz && {list}"),
        format!("echo {pax} | base64 -d > a.tgz && {list}"),
        // Git Bash: 160 and 45 bytes.
        "n=$(yes | head -c 100000 | xz | wc -c); [ \"$n\" -lt 1000 ] && echo small".to_owned(),
        "n=$(yes | head -c 100000 | bzip2 | wc -c); [ \"$n\" -lt 1000 ] && echo small".to_owned(),
    ];
    let wants = ["hello xz\n", "hello bz\n", "61\n122\n127\nlong\n", "61\n122\n127\nlong\n", "small\n", "small\n"];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().zip(wants).map(|(c, want)| (c.as_str(), want, "", 0)).collect();
    let bad = own_tools_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of 6 differ:\n{}", bad.len(), bad.join("\n"));
}

/// A member whose name climbs out of the folder (`..\x`: GNU tar on
/// Windows writes `\` as a separator) is not unpacked outside it.
#[test]
fn tar_keeps_members_inside_the_folder() {
    let d = command_fixtures("tar_climb");
    let climbs = "H4sIAAAAAAAAA+3OMQrCQBSE4Vd7ij1BmJfdvNTewyZgk0KFzQo5vhpvIEQt/q8ZmGam606r7UxPUYoppDG2dMm3/q03H7IiRi8xmNz7nC1p72Mv96VNNSU7ni/zdV5andqtfmP4P6yHXz8AAAAAAAAAAAAAAAAAAHziAUKP0UAAKAAA";
    let row = format!("echo {climbs} | base64 -d > e.tgz && mkdir -p w/o && cd w && tar -xzf ../e.tgz -C o >/dev/null 2>&1; ls -A");
    let bad = own_tools_differ(&d, &[(row.as_str(), "o\n", "", 0)]);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A folder for one command's rows.
fn command_fixtures(name: &str) -> TempDir {
    fresh_dir(&format!("cmd_{name}"))
}

/// Runs each row in freshly made fixtures; returns the rows whose
/// stdout, stderr or status differ from the expected ones.
fn outcomes_differ(dir: &Path, cases: &[(&str, &str, &str, i32)]) -> Vec<String> {
    outcomes_differ_with(dir, |_| {}, cases)
}

/// As [`outcomes_differ`], with lajush's own tools alone.
/// @param dir: the folder to run in. @param cases: the rows.
fn own_tools_differ(dir: &Path, cases: &[(&str, &str, &str, i32)]) -> Vec<String> {
    own_tools_differ_with(dir, |_| {}, cases)
}

/// As [`outcomes_differ_with`], with lajush's own tools alone.
/// @param dir: the folder to run in. @param extra: adds files for each row. @param cases: the rows.
fn own_tools_differ_with(dir: &Path, extra: impl Fn(&Path), cases: &[(&str, &str, &str, i32)]) -> Vec<String> {
    let own: Vec<String> = cases.iter().map(|(script, ..)| format!("{OWN_TOOLS}{script}")).collect();
    let own: Vec<_> = own.iter().zip(cases).map(|(script, (_, out, err, code))| (script.as_str(), *out, *err, *code)).collect();
    outcomes_differ_with(dir, extra, &own)
}

/// As [`outcomes_differ`], with `extra` adding files after the fixtures are
/// made for each row.
fn outcomes_differ_with(dir: &Path, extra: impl Fn(&Path), cases: &[(&str, &str, &str, i32)]) -> Vec<String> {
    cases
        .iter()
        .filter_map(|&(script, out, err, code)| {
            fill_command_fixtures(dir);
            extra(dir);
            let o = lajush_in(dir, &["run", script]);
            let got = (o.code, o.stdout.as_str(), o.stderr.as_str());
            (got != (Some(code), out, err)).then(|| format!("{script}\n  want: {:?}\n  got:  {got:?}", (code, out, err)))
        })
        .collect()
}

/// The rights of everything below a folder.
/// @param dir: the folder.
#[cfg(unix)]
fn rights_below(dir: &Path) -> Rights {
    use std::os::unix::fs::MetadataExt;
    let mut found = Rights::new();
    let mut folders = vec![dir.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            let meta = path.symlink_metadata().unwrap();
            if meta.is_dir() {
                folders.push(path.clone());
            }
            found.insert(path.strip_prefix(dir).unwrap().to_owned(), (meta.mode(), meta.mtime(), std::fs::read_link(&path).ok()));
        }
    }
    found
}

/// Makes files, folders and links in `d`, each with its own mode and time.
/// @param dir: where to make them.
#[cfg(unix)]
fn tree_with_rights(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let root = dir.join("d");
    // @param seconds: since 1970.
    let at = |seconds: u64| std::time::UNIX_EPOCH + Duration::from_secs(seconds);
    std::fs::create_dir_all(root.join("s/shut")).unwrap();
    for (name, mode, time) in [
        ("run.sh", 0o755, 1_600_000_000),
        ("s/secret", 0o600, 1_600_086_402),
        ("s/read only", 0o444, 1_600_172_804),
        ("s/shut/f", 0o640, 1),
    ] {
        let path = root.join(name);
        std::fs::write(&path, "x\n").unwrap();
        std::fs::File::open(&path).unwrap().set_modified(at(time)).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(mode)).unwrap();
    }
    std::os::unix::fs::symlink("run.sh", root.join("link")).unwrap();
    std::os::unix::fs::symlink("nowhere/at all", root.join("s/broken")).unwrap();
    for (name, mode, time) in [("s/shut", 0o700, 1_500_000_000), ("s", 0o750, 1_500_003_600), ("", 0o755, 1_500_007_200)] {
        std::fs::set_permissions(root.join(name), PermissionsExt::from_mode(mode)).unwrap();
        std::fs::File::open(root.join(name)).unwrap().set_modified(at(time)).unwrap();
    }
}

/// The mode, time and link target of everything below a folder, by name.
#[cfg(unix)]
type Rights = std::collections::BTreeMap<PathBuf, (u32, i64, Option<PathBuf>)>;

/// What lajush's own `tar`, `zip` and `unzip` pack and unpack has the modes, times and links it had;
/// Info-ZIP's format has no time for a link.
#[cfg(unix)]
#[test]
fn own_archives_keep_modes_times_and_links() {
    let dir = fresh_dir("own_rights");
    tree_with_rights(&dir);
    let want = rights_below(&dir.join("d"));
    for (n, pack) in [
        "tar -cf t.tar d && tar -xpf t.tar -C",
        "tar -czf t.tgz d && tar -xpzf t.tgz -C",
        "tar -cJf t.txz d && tar -xpf t.txz -C",
        "zip -qry t.zip d && unzip -q t.zip -d",
    ]
    .into_iter()
    .enumerate()
    {
        let o = lajush_in(&dir, &["run", &format!("{OWN_TOOLS}mkdir out{n} && {pack} out{n}")]);
        assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "", ""), "{pack}");
        let mut got = rights_below(&dir.join(format!("out{n}/d")));
        if pack.starts_with("zip") {
            got.iter_mut().filter(|(_, rights)| rights.2.is_some()).for_each(|(name, rights)| rights.1 = want[name].1);
        }
        assert_eq!(got, want, "{pack}");
    }
}

/// What lajush's own tools write anew keeps its mode, and after `gzip` and the like its time.
#[cfg(unix)]
#[test]
fn own_tools_keep_the_mode_of_what_they_rewrite() {
    let dir = fresh_dir("own_rewrites");
    tree_with_rights(&dir);
    let want = rights_below(&dir.join("d"));
    // @param command: runs in `d`. @returns the rights there after it.
    let after = |command: &str| {
        let o = lajush_in(&dir, &["run", &format!("{OWN_TOOLS}cd d && {command}")]);
        assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "", ""), "{command}");
        rights_below(&dir.join("d"))
    };
    let (run, secret) = (Path::new("run.sh"), Path::new("s/secret"));
    for tool in ["gzip", "xz", "bzip2"] {
        let got = after(&format!("{tool} run.sh s/secret && {tool} -d run.sh.* s/secret.*"));
        assert_eq!((&got[run], &got[secret]), (&want[run], &want[secret]), "{tool}");
    }
    let diff = r"printf -- '--- run.sh\n+++ run.sh\n@@ -1 +1 @@\n-x\n+z\n' | patch -s -p0";
    for command in [diff, "sed -i s/z/y/ run.sh", "dos2unix -q run.sh"] {
        assert_eq!(after(command)[run].0, 0o100_755, "{command}");
    }
}

/// On Linux `chmod` is the system's: v0.0.10 answered 0 there and changed nothing.
#[cfg(unix)]
#[test]
fn chmod_changes_modes() {
    let dir = fresh_dir("chmod_modes");
    let o = lajush_in(&dir, &["run", "umask 022; echo x > f; for m in +x 600 u+s,go=rX a-w; do chmod $m f; stat -c %a f; done"]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "755\n600\n4644\n4444\n", ""));
}

/// A command line that a built-in does not know, or that needs all of the real program, goes as it
/// stands to the one `PATH` names; where there is none, the built-in answers.
#[cfg(unix)]
#[test]
fn what_a_built_in_cannot_do_goes_to_the_systems_program() {
    let dir = fresh_dir("handed_over");
    let bin = dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let program = "#!/bin/sh\nprintf '%s:' \"${0##*/}\"; printf ' <%s>' \"$@\"; echo; cat; echo oops >&2; exit 7\n";
    for tool in ["cmp", "diff", "tar", "zip"] {
        std::fs::write(bin.join(tool), program).unwrap();
        std::fs::set_permissions(bin.join(tool), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    std::fs::write(dir.join("a"), "a\n").unwrap();
    // @param command: runs with those programs first in `PATH`.
    let handed = |command: &str| {
        let o = lajush_in(&dir, &["run", &format!("PATH={}:/usr/bin:/bin; {command}", bin.display())]);
        (o.code.unwrap(), o.stdout, o.stderr)
    };
    // @param code: the status. @param out: standard output. @param err: standard error.
    let expected = |code: i32, out: &str, err: &str| (code, out.to_owned(), err.to_owned());
    assert_eq!(handed("echo in | cmp --frob 'a b' ''"), expected(7, "cmp: <--frob> <a b> <>\nin\n", "oops\n"));
    assert_eq!(handed("cmp a a"), expected(0, "", ""));
    assert_eq!(handed("diff --color=always a a; echo in | diff -l - a"), expected(7, "diff: <-l> <-> <a>\nin\n", "oops\n"));
    assert_eq!(handed("tar cf x.tar a < /dev/null"), expected(7, "tar: <cf> <x.tar> <a>\n", "oops\n"));
    assert_eq!(handed("x=$(echo in | zip -9 z a 2> /dev/null); echo \"$x $?\""), expected(0, "zip: <-9> <z> <a>\nin 7\n", ""));
    let o = lajush_in(&dir, &["run", &format!("{OWN_TOOLS}cmp --frob a a; echo $?")]);
    assert!(o.stdout == "2\n" && o.stderr.contains("--frob"), "{} {}", o.stdout, o.stderr);
}

/// A pipe, a device and a link are named by `file`, `stat` and `ls`, and not read.
#[cfg(unix)]
#[test]
fn special_files_are_named_and_not_read() {
    let dir = fresh_dir("special_files");
    let script = "mkfifo p; ln -s p l; file p l /dev/null; stat -c '%F %t,%T' p l /dev/null; ls -l p /dev/null | cut -c1; chmod 4755 .; stat -c %A .";
    let o = lajush_in(&dir, &["run", script]);
    let want = concat!(
        "p:         fifo (named pipe)\nl:         symbolic link to p\n/dev/null: character special (1/3)\n",
        "fifo 0,0\nsymbolic link 0,0\ncharacter special file 1,3\nc\np\ndrwsr-xr-x\n"
    );
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), want, ""));
}

/// A patch cannot write outside its folder by first planting a link where `patch` is about to write; 2.8.1 refuses the same.
#[cfg(unix)]
#[test]
fn patch_writes_nothing_through_a_link_it_planted() {
    // @param name: the link. @param to: what it names.
    let link = |name: &str, to: &str| {
        format!(
            "diff --git a/{name} b/{name}\nnew file mode 120000\n--- /dev/null\n+++ b/{name}\n@@ -0,0 +1 @@\n+{to}\n\\ No newline at end of file\n"
        )
    };
    let git = "diff --git a/a b/a\nindex 1..2 100644\n";
    // @param old: the line that is there, or not.
    let hunk = |old: &str| format!("--- a/a\n+++ b/a\n@@ -1,2 +1,2 @@\n one\n-{old}\n+evil\n");
    let (fits, fails) = (hunk("two"), hunk("2"));
    for (n, (options, patch)) in [
        ("", format!("{}{fails}", link("a.rej", "../v"))),
        ("", format!("{}{git}{fails}", link("a.rej", "../v"))),
        ("", format!("{}{fails}", link("a.orig", "../v"))),
        ("", format!("{}{git}{fails}", link("a.orig", "../new"))),
        ("-b", format!("{}{fits}", link("a.orig", "../v"))),
        ("-b", format!("{}--- /dev/null\n+++ b/n\n@@ -0,0 +1 @@\n+evil\n", link("n.orig", "../v"))),
        ("-r x", format!("{}{fails}", link("x", "../v"))),
        ("-o x", format!("{}{fits}", link("x", "../v"))),
        ("-r d/rej", format!("{}{fails}", link("d", ".."))),
        ("", format!("{}--- /dev/null\n+++ b/d/new\n@@ -0,0 +1 @@\n+evil\n", link("d", ".."))),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = fresh_dir(&format!("planted_link_{n}"));
        std::fs::create_dir(dir.join("in")).unwrap();
        std::fs::write(dir.join("in/a"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("v"), "safe\n").unwrap();
        std::fs::write(dir.join("p"), &patch).unwrap();
        let o = lajush_in(&dir, &["run", &format!("{OWN_TOOLS}cd in && patch -p1 {options} -i ../p")]);
        let mut names: Vec<_> = std::fs::read_dir(&*dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["in", "p", "v"], "{options} {patch}\n{}{}", o.stdout, o.stderr);
        assert_eq!(std::fs::read_to_string(dir.join("v")).unwrap(), "safe\n", "{options} {patch}\n{}{}", o.stdout, o.stderr);
    }
}

/// A series that removes a file and makes it again leaves the new file, where GNU patch 2.8.1 reports a failed hunk and leaves none.
#[test]
fn patch_makes_a_file_again_that_it_removed() {
    let dir = fresh_dir("patch_again");
    std::fs::write(dir.join("a"), "one\n").unwrap();
    std::fs::write(dir.join("p"), "--- a\n+++ /dev/null\n@@ -1 +0,0 @@\n-one\n--- /dev/null\n+++ a\n@@ -0,0 +1 @@\n+two\n").unwrap();
    let o = lajush_in(&dir, &["run", &format!("{OWN_TOOLS}patch -p0 -b -i p; cat a a.orig")]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "patching file a\npatching file a\ntwo\none\n", ""));
}

/// The times that the archive tools and `stat` show are in the zone `TZ` names in the shell.
#[test]
fn times_are_shown_in_the_zone_of_the_shell() {
    let dir = fresh_dir("shell_zone");
    std::fs::File::create(dir.join("f")).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000)).unwrap();
    for (zone, day, time) in [
        ("UTC", "13", "12:26"),
        ("UTC-8", "13", "20:26"),
        ("EST5EDT", "13", "08:26"),
        ("XST5XDT", "13", "08:26"),
        ("UTC-12", "14", "00:26"),
        ("", "13", "12:26"),
    ] {
        let script =
            format!("{OWN_TOOLS}export TZ={zone}; tar -cf - f | tar -tvf -; zip -q - f > z; unzip -l z | grep ' f$'; stat -c %y f; rm z");
        let o = lajush_in(&dir, &["run", &script]);
        let got: Vec<bool> = o.stdout.lines().map(|line| line.contains(&format!("2020-09-{day} {time}"))).collect();
        assert_eq!((got, o.stderr.as_str()), (vec![true; 3], ""), "TZ={zone}: {}", o.stdout);
    }
}

/// An option that a command does not know is worded as getopt does: a long one whole, else its first unknown letter.
#[test]
fn unknown_options_are_worded_as_getopt_does() {
    let dir = fresh_dir("unknown_options");
    std::fs::write(dir.join("a"), "a\n").unwrap();
    for tool in ["cmp", "column", "diff", "file", "iconv", "patch", "stat", "strings"] {
        for (option, words) in [("--frob", "unrecognized option '--frob'"), ("-@", "invalid option -- '@'")] {
            let o = lajush_in(&dir, &["run", &format!("{OWN_TOOLS}{tool} {option} a a")]);
            assert_eq!(o.stderr.lines().next(), Some(format!("{tool}: {words}").as_str()), "{tool} {option}");
            assert!(o.code != Some(0) && o.stdout.is_empty(), "{tool} {option}");
        }
    }
}

/// `diff` answers as GNU's (Git Bash) does.
#[test]
fn diff_answers_as_gnu_does() {
    let d = command_fixtures("diff");
    let bad = outcomes_differ(
        &d,
        &[
            ("diff a.txt b.txt; echo $?", "2c2\n< two\n---\n> 2\n3a4\n> four\n1\n", "", 0),
            ("diff a.txt same.txt; echo $?", "0\n", "", 0),
            ("diff -q a.txt b.txt; echo $?", "Files a.txt and b.txt differ\n1\n", "", 0),
            ("diff -u a.txt b.txt | tail -n +3", "@@ -1,3 +1,4 @@\n one\n-two\n+2\n three\n+four\n", "", 0),
            ("diff -U1 a.txt b.txt | tail -n +3", "@@ -1,3 +1,4 @@\n one\n-two\n+2\n three\n+four\n", "", 0),
            ("diff -c a.txt b.txt | tail -n +4", "*** 1,3 ****\n  one\n! two\n  three\n--- 1,4 ----\n  one\n! 2\n  three\n+ four\n", "", 0),
            ("diff -i a.txt case.txt; echo $?", "0\n", "", 0),
            ("diff -w a.txt space.txt; echo $?", "0\n", "", 0),
            ("diff - a.txt < b.txt", "2c2\n< 2\n---\n> two\n4d3\n< four\n", "", 1),
            (
                "diff -r d1 d2; echo $?",
                "Only in d1: only1.txt\nOnly in d2: only2.txt\ndiff -r d1/sub/y.txt d2/sub/y.txt\n1c1\n< left\n---\n> right\n1\n",
                "",
                0,
            ),
            (
                "diff -rq d1 d2; echo $?",
                "Only in d1: only1.txt\nOnly in d2: only2.txt\nFiles d1/sub/y.txt and d2/sub/y.txt differ\n1\n",
                "",
                0,
            ),
            ("diff -N a.txt nothere.txt | head -3", "1,3d0\n< one\n< two\n", "", 0),
            ("diff missing.txt a.txt; echo $?", "2\n", "diff: missing.txt: No such file or directory\n", 0),
            ("diff --brief a.txt same.txt; echo $?", "0\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 14 differ:\n{}", bad.len(), bad.join("\n"));
}

/// A folder's files are opened under the names it gives, also where those are not UTF-8, and named as GNU 3.12 names them; a shell command cannot make such a file for the recorded answers.
#[cfg(target_os = "linux")]
#[test]
fn diff_opens_files_whose_names_are_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let d = fresh_dir("diff_raw_names");
    for (folder, name, text) in [("p", b"a\xffb".as_slice(), "1\n"), ("q", b"a\xffb", "2\n"), ("p", b"za\xffb", "3\n")] {
        std::fs::create_dir_all(d.join(folder)).unwrap();
        std::fs::write(d.join(folder).join(std::ffi::OsStr::from_bytes(name)), text).unwrap();
    }
    let o = lajush_in(&d, &["run", "diff -r p q; diff -rq p q; diff -ru p q | sed -n '2,3s/\t.*//p'"]);
    let alone = "Only in p: 'za'$'\\377''b'\n";
    let changed = "diff -r \"p/a\\377b\" \"q/a\\377b\"\n1c1\n< 1\n---\n> 2\n";
    let brief = "Files 'p/a'$'\\377''b' and 'q/a'$'\\377''b' differ\n";
    assert_eq!(o.stdout, format!("{changed}{alone}{brief}{alone}--- \"p/a\\377b\"\n+++ \"q/a\\377b\"\n"), "stderr: {}", o.stderr);
}

/// White space at the end of a line does not count under `-Z`, however much there is, and `-E` counts beside it: GNU 3.12 fails in both, so its recorded answers say nothing of them.
#[test]
fn diff_leaves_out_all_white_space_at_the_end_of_lines() {
    let d = fresh_dir("diff_trailing");
    // @param dir: the folder of a row.
    let files = |dir: &Path| {
        std::fs::write(dir.join("a"), "b\na  \n\na  \na\tb\n\na\nb\na  b\n").unwrap();
        std::fs::write(dir.join("b"), "b\n  \na\na  \na\tb\na\tb\n\na\na\nb\n").unwrap();
    };
    let changes = "2d1\n< a  \n4a4,5\n> a  \n> a\tb\n7a9\n> a\n9d10\n< a  b\n";
    let bad = outcomes_differ_with(
        &d,
        files,
        &[
            ("diff -Z a b", changes, "", 1),
            ("diff -E -Z a b", changes, "", 1),
            ("printf 'x \\v\\f\\r \\n' | diff -Z - <(echo x)", "", "", 0),
            ("printf 'a\\tb  \\n' | diff -E -Z - <(echo 'a       b')", "", "", 0),
            ("printf 'a\\tb  \\n' | diff -q -Z - <(echo 'a       b') > /dev/null", "", "", 1),
        ],
    );
    assert!(bad.is_empty(), "{} of 5 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `cmp` answers as GNU's (Git Bash) does.
#[test]
fn cmp_answers_as_gnu_does() {
    let d = command_fixtures("cmp");
    let bad = outcomes_differ(
        &d,
        &[
            ("cmp a.txt b.txt; echo $?", "a.txt b.txt differ: byte 5, line 2\n1\n", "", 0),
            ("cmp -s a.txt b.txt; echo $?", "1\n", "", 0),
            ("cmp a.txt same.txt; echo $?", "0\n", "", 0),
            ("cmp -l a.txt b.txt | head -3; echo $?", " 5 164  62\n 6 167  12\n 7 157 164\n0\n", "cmp: EOF on 'a.txt' after byte 14\n", 0),
            ("cmp a.txt hex.txt; echo $?", "a.txt hex.txt differ: byte 1, line 1\n1\n", "", 0),
            ("cmp b.txt empty; echo $?", "1\n", "cmp: EOF on 'empty' which is empty\n", 0),
            ("cmp missing.txt a.txt; echo $?", "2\n", "cmp: missing.txt: No such file or directory\n", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 7 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `xargs` answers as GNU's (Git Bash) does.
#[test]
fn xargs_answers_as_gnu_does() {
    let d = command_fixtures("xargs");
    let bad = outcomes_differ(
        &d,
        &[
            ("printf 'a\\nb\\nc\\n' | xargs echo", "a b c\n", "", 0),
            ("printf 'a\\nb\\nc\\n' | xargs -n1 echo x", "x a\nx b\nx c\n", "", 0),
            ("printf 'a\\nb\\n' | xargs -I{} echo '<{}>'", "<a>\n<b>\n", "", 0),
            ("printf 'a b\\0c\\0' | xargs -0 -n1 echo", "a b\nc\n", "", 0),
            ("printf '' | xargs echo hi; echo $?", "hi\n0\n", "", 0),
            ("printf '' | xargs -r echo hi; echo $?", "0\n", "", 0),
            ("printf 'a.txt\\nb.txt\\n' | xargs grep -l two", "a.txt\n", "", 0),
            ("printf 'a.txt\\nmissing.txt\\n' | xargs cat 2>/dev/null; echo $?", "one\ntwo\nthree\n123\n", "", 0),
            ("printf 'x,y,z' | xargs -d, -n2 echo", "x y\nz\n", "", 0),
            ("printf 'a b\\nc d\\n' | xargs -L1 echo line", "line a b\nline c d\n", "", 0),
            ("printf 'a\\nb\\n' | xargs -t echo 2>&1", "echo a b\na b\n", "", 0),
            ("printf \"'quoted arg' plain\\n\" | xargs -n1 echo", "quoted arg\nplain\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 12 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `-P` runs programs at the same time, and `-p`, which has nobody to ask, runs nothing.
#[test]
fn xargs_runs_as_many_commands_at_a_time_as_asked() {
    let dir = fresh_dir("xargs_p");
    let start = Instant::now();
    let o = lajush_in(&dir, &["run", "seq 6 | xargs -P6 -I{} sleep 1; echo $?"]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "0\n", ""));
    assert!(start.elapsed() < Duration::from_secs(5), "took {:?}", start.elapsed());
    let o = lajush_in(&dir, &["run", "echo a | xargs -p touch; echo $?"]);
    assert_eq!((o.code, o.stdout.as_str(), dir.join("a").exists()), (Some(0), "1\n", false), "{}", o.stderr);
}

/// Commands that run in lajush itself run at the same time too: the first of these waits for what the second lets go on.
#[cfg(unix)]
#[test]
fn xargs_runs_its_own_commands_at_the_same_time() {
    let dir = fresh_dir("xargs_own");
    let script = "mkfifo p q; { echo two > q; sleep 0.5; echo one > p; } & printf 'p q' | xargs -n1 -P2 cat; wait; echo $?";
    let o = lajush_in(&dir, &["run", script]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "two\none\n0\n", ""));
}

/// Every item reaches a command, however long the list: no command line is longer than the system takes.
#[test]
fn xargs_splits_a_long_list_as_the_system_needs() {
    let dir = fresh_dir("xargs_long");
    let o = lajush_in(&dir, &["run", "seq 30000 | xargs sh -c 'echo $(($# + 1))' | awk '{s += $1} END {print s, (NR > 1)}'"]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "30000 1\n", ""));
}

/// What `find -ok` runs reads nothing: the answers to its next questions stay for `find`.
#[test]
fn find_ok_keeps_its_input_from_the_command() {
    let dir = fresh_dir("find_ok");
    for name in ["a", "b"] {
        std::fs::write(dir.join(name), name).unwrap();
    }
    let o = lajush_in(&dir, &["run", "printf 'y\\ny\\n' | find a b -ok sh -c 'cat; echo $0' {} \\;"]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "a\nb\n", "< sh ... a > ? < sh ... b > ? "));
}

/// `rev` answers as GNU's (Git Bash) does.
#[test]
fn rev_answers_as_gnu_does() {
    let d = command_fixtures("rev");
    let bad = outcomes_differ(
        &d,
        &[
            ("printf 'abc\\nxyz\\n' | rev", "cba\nzyx\n", "", 0),
            ("printf 'caf\\xc3\\xa9\\n' | rev", "éfac\n", "", 0),
            ("rev a.txt", "eno\nowt\neerht\n", "", 0),
            ("printf 'no newline' | rev", "enilwen on", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 4 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `strings` answers as GNU's (Git Bash) does.
#[test]
fn strings_answers_as_gnu_does() {
    let d = command_fixtures("strings");
    let bad = outcomes_differ(
        &d,
        &[
            ("strings bin.dat", "hello world\nlonger string here\n", "", 0),
            ("strings -n 3 bin.dat", "hello world\nabc\nlonger string here\n", "", 0),
            ("printf 'ab\\0hello world\\0x' | strings", "hello world\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 3 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `stat` answers as GNU's (Git Bash) does.
#[test]
fn stat_answers_as_gnu_does() {
    let d = command_fixtures("stat");
    let bad = outcomes_differ(
        &d,
        &[
            ("stat -c '%s %n' a.txt b.txt", "14 a.txt\n17 b.txt\n", "", 0),
            ("stat -c %F a.txt d1", "regular file\ndirectory\n", "", 0),
            ("stat --printf='%s|%n\\n' a.txt", "14|a.txt\n", "", 0),
            ("stat missing.txt; echo $?", "1\n", "stat: cannot stat 'missing.txt': No such file or directory\n", 0),
            ("stat -c '%s' empty", "0\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 5 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `xxd` answers as GNU's (Git Bash) does.
#[test]
fn xxd_answers_as_gnu_does() {
    let d = command_fixtures("xxd");
    let bad = outcomes_differ(
        &d,
        &[
            ("xxd hex.txt", "00000000: 6865 6c6c 6f0a                           hello.\n", "", 0),
            ("printf 'hello' | xxd -p", "68656c6c6f\n", "", 0),
            ("xxd -l 3 hex.txt", "00000000: 6865 6c                                  hel\n", "", 0),
            ("xxd -c 4 hex.txt", "00000000: 6865 6c6c  hell\n00000004: 6f0a       o.\n", "", 0),
            ("xxd -g 1 hex.txt", "00000000: 68 65 6c 6c 6f 0a                                hello.\n", "", 0),
            ("xxd -u -p bin.dat", "000168656C6C6F20776F726C6400FF616263006C6F6E6765722073747269\n6E6720686572650A\n", "", 0),
            ("printf '68656c6c6f0a' | xxd -r -p", "hello\n", "", 0),
            ("xxd -s 2 hex.txt", "00000002: 6c6c 6f0a                                llo.\n", "", 0),
            (
                "xxd -i hex.txt",
                "unsigned char hex_txt[] = {\n  0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x0a\n};\nunsigned int hex_txt_len = 6;\n",
                "",
                0,
            ),
        ],
    );
    assert!(bad.is_empty(), "{} of 9 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `column` answers as GNU's (Git Bash) does.
#[test]
fn column_answers_as_gnu_does() {
    let d = command_fixtures("column");
    let bad = outcomes_differ(
        &d,
        &[
            ("column -t table.txt", "name   size  kind\nalpha  10    file\nb      2000  dir\n", "", 0),
            ("column -t -s, csv.txt", "a       b  c\nlonger  x  y\n", "", 0),
            ("column -t -s, -o ' | ' csv.txt", "a      | b | c\nlonger | x | y\n", "", 0),
            ("printf 'a\\nb\\nc\\nd\\n' | column -c 10", "a\nb\nc\nd\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 4 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `file` answers as GNU's (Git Bash) does.
#[test]
fn file_answers_as_gnu_does() {
    let d = command_fixtures("file");
    let bad = outcomes_differ(
        &d,
        &[
            ("file a.txt", "a.txt: ASCII text\n", "", 0),
            ("file -b a.txt", "ASCII text\n", "", 0),
            ("file d1", "d1: directory\n", "", 0),
            ("file empty", "empty: empty\n", "", 0),
            ("file crlf.txt", "crlf.txt: ASCII text, with CRLF line terminators\n", "", 0),
            ("file utf8.txt", "utf8.txt: Unicode text, UTF-8 text\n", "", 0),
            ("file png.png", "png.png: PNG image data, 1 x 1, 8-bit/color RGB, non-interlaced\n", "", 0),
            ("file -i a.txt", "a.txt: text/plain; charset=us-ascii\n", "", 0),
            ("file missing.txt; echo $?", "missing.txt: cannot open `missing.txt' (No such file or directory)\n0\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 9 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `cygpath` answers as GNU's (Git Bash) does.
#[test]
fn cygpath_answers_as_gnu_does() {
    let d = command_fixtures("cygpath");
    let bad = outcomes_differ(
        &d,
        &[
            ("cygpath -w /c/Data/x", "C:\\Data\\x\n", "", 0),
            ("cygpath -u 'C:\\Windows\\System32'", "/c/Windows/System32\n", "", 0),
            ("cygpath -m 'C:\\Windows'", "C:/Windows\n", "", 0),
            ("cygpath -w 'C:/a/b'", "C:\\a\\b\n", "", 0),
            ("cygpath -u 'D:\\x y\\z'", "/d/x y/z\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 5 differ:\n{}", bad.len(), bad.join("\n"));
}

/// `rg` without a path searches standard input where that is a file or a pipe, as ripgrep does, and the folder where it is not.
#[test]
fn rg_searches_what_it_is_given() {
    let dir = fresh_dir("rg_input");
    std::fs::write(dir.join("f.txt"), "foo in a file\n").unwrap();
    // @param stdin: what standard input has, if anything. @param cmd: the command.
    let rg = |stdin: Option<&[u8]>, cmd: &str| {
        let out = lajush_raw(&dir, &["run", cmd], &[], stdin);
        (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap(), out.code)
    };
    let file = "f.txt:foo in a file\n";
    assert_eq!(rg(None, "rg foo"), (file.to_owned(), String::new(), Some(0)));
    assert_eq!(rg(Some(b"a foo\nb\n"), "rg foo"), ("a foo\n".to_owned(), String::new(), Some(0)));
    assert_eq!(rg(Some(b""), "rg foo").2, Some(1));
    assert_eq!(rg(Some(b"a foo\n"), "rg foo ."), (format!("./{file}"), String::new(), Some(0)));
    assert_eq!(rg(Some(b"in\n"), "rg -f - f.txt; rg --files"), ("foo in a file\nf.txt\n".to_owned(), String::new(), Some(0)));
    assert_eq!(rg(None, "printf 'x foo\\n' | rg foo; rg foo < f.txt"), ("x foo\nfoo in a file\n".to_owned(), String::new(), Some(0)));
}

/// A program that starts lajush may leave a socket as its standard input that it never writes to: `rg` then searches the folder. One with text in it is read.
#[cfg(unix)]
#[test]
fn rg_does_not_wait_for_a_socket_with_nothing_in_it() {
    let dir = fresh_dir("rg_socket");
    std::fs::write(dir.join("f.txt"), "foo in a file\n").unwrap();
    // @param text: what the socket has. @returns the output.
    let rg = |text: &[u8]| {
        let (mut ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        ours.write_all(text).unwrap();
        if !text.is_empty() {
            ours.shutdown(std::net::Shutdown::Write).unwrap();
        }
        let theirs = Stdio::from(std::os::fd::OwnedFd::from(theirs));
        let mut command = Command::new(env!("CARGO_BIN_EXE_lajush"));
        let out = command.args(["run", "timeout 20 rg foo"]).current_dir(&*dir).env("PATH", system_path()).stdin(theirs).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!([rg(b""), rg(b"a foo\n")], ["f.txt:foo in a file\n", "a foo\n"]);
}

/// `rg` and `fd` find the same in the same order with one thread as with several, in a tree that is large enough for them to use those.
#[test]
fn a_search_with_several_threads_keeps_the_order_of_the_paths() {
    let top = fresh_dir("search_threads");
    let dir = top.join("tree");
    for (a, b) in (0..60).flat_map(|a| (0..12).map(move |b| (a, b))) {
        let folder = dir.join(format!("d{}/e {}", a % 7, a));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("f{b}.txt")), format!("line {a}\nfoo {b}\n").repeat(b + 1)).unwrap();
    }
    // @param cmd: a command.
    let run = |cmd: &str| lajush_in(&dir, &["run", cmd]);
    let searches = [
        "rg -n foo",
        "rg -c 'foo 1'",
        "rg --files",
        "rg -l 'line 3'",
        "rg --heading -C1 'foo 7'",
        "fd",
        "fd -t f 1",
        "fd -t d -a e",
        "fd -e txt -x echo",
    ];
    for cmd in searches {
        let (tool, rest) = cmd.split_once(' ').unwrap_or((cmd, ""));
        let [one, many] = [1, 8]
            .map(|threads| run(&format!("{tool} -j{threads} {rest} > ../out{threads}; wc -l < ../out{threads}; cksum < ../out{threads}")));
        assert!(one.stdout.lines().next().is_some_and(|lines| lines.parse::<u32>().unwrap() > 50), "{cmd}: {}", one.stdout);
        assert_eq!((one.stdout, one.stderr, one.code), (many.stdout, many.stderr, many.code), "{cmd}");
    }
    assert_eq!(run("fd -1 -t f; fd --max-results 3 -t f f1").stdout, "d0/e 0/f0.txt\nd0/e 0/f1.txt\nd0/e 0/f10.txt\nd0/e 0/f11.txt\n");
    assert_eq!(run("fd -q f11; echo $?; fd -q f12; echo $?").stdout, "0\n1\n");
}

/// `fd -x` runs commands at the same time, so that one may wait for another, and writes what each says in the order of the names.
#[test]
fn fd_runs_commands_at_the_same_time() {
    let dir = fresh_dir("fd_together");
    let wait = "for i in {1..400}; do [ -e b.up ] && break; sleep 0.05; done";
    std::fs::write(dir.join("a.go"), format!("{wait}; [ -e b.up ] && echo a met b; echo a err >&2")).unwrap();
    std::fs::write(dir.join("b.go"), ": > b.up; echo b is here").unwrap();
    let lajush = env!("CARGO_BIN_EXE_lajush").replace('\\', "/");
    let out = lajush_in(&dir, &["run", &format!("fd -j 2 -e go -x '{lajush}' run '. {{}}'")]);
    assert_eq!((out.stdout.as_str(), out.stderr.as_str(), out.code), ("a met b\nb is here\n", "a err\n", Some(0)));
}

/// Links to nothing, and what a user may not read, for `rg` and `fd`.
#[cfg(unix)]
#[test]
fn rg_and_fd_know_links_and_owners() {
    let d = command_fixtures("rg_fd_unix");
    let make = "rm -rf u && mkdir -p u/d && cd u && echo foo > d/f && ln -s d ld && ln -s nowhere bad && ln -s .. d/up; ";
    let rows: Vec<(String, &str, &str)> = vec![
        (format!("{make}fd"), "bad\nd/\nd/f\nd/up\nld\n", ""),
        (format!("{make}fd -t l"), "bad\nd/up\nld\n", ""),
        (format!("{make}fd -L -d 2"), "bad\nd/\nd/f\nld/\nld/f\n", ""),
        (
            format!("{make}fd -L --show-errors f"),
            "d/f\nld/f\n",
            "[fd error]: File system loop found: ./d/up points to an ancestor ./\n[fd error]: File system loop found: ./ld/up points to an ancestor ./\n",
        ),
        (format!("{make}fd -L -t l"), "bad\n", ""),
        (format!("{make}chmod +x d/f; fd -t x"), "d/f\n", ""),
        (format!("{make}fd -o \"$(id -un)\" f; fd -o '!'\"$(id -u)\" f; fd -o \":$(id -g)\" f"), "d/f\nd/f\n", ""),
        (
            format!("{make}fd -o zz_nobody; echo $?"),
            "2\n",
            "error: invalid value 'zz_nobody' for '--owner <user:group>': 'zz_nobody' is not a recognized user name\n\nFor more information, try '--help'.\n",
        ),
        (
            format!("{make}fd -o 0:0:0; echo $?"),
            "2\n",
            "error: invalid value '0:0:0' for '--owner <user:group>': more than one ':' present in owner string '0:0:0'. See 'fd --help'.\n\nFor more information, try '--help'.\n",
        ),
        (format!("{make}rg foo"), "d/f:foo\n", ""),
        (format!("{make}rg foo ld bad; echo $?"), "ld/f:foo\n2\n", "rg: bad: No such file or directory (os error 2)\n"),
        (
            format!("{make}rg -L foo; echo $?"),
            "d/f:foo\nld/f:foo\n2\n",
            "rg: ./bad: No such file or directory (os error 2)\nrg: File system loop found: ./d/up points to an ancestor ./\n\
             rg: File system loop found: ./ld/up points to an ancestor ./\n",
        ),
    ];
    let cases: Vec<(&str, &str, &str, i32)> = rows.iter().map(|(c, out, err)| (c.as_str(), *out, *err, 0)).collect();
    let bad = outcomes_differ(&d, &cases);
    assert!(bad.is_empty(), "{} of {} differ:\n{}", bad.len(), cases.len(), bad.join("\n"));
}

/// `rg` answers as ripgrep does, with `/` between names on every system; `tests/oracle/rg.json` has more.
#[test]
fn rg_answers_as_gnu_does() {
    let d = command_fixtures("rg");
    let bad = outcomes_differ(
        &d,
        &[
            ("rg two | sort", "a.txt:two\ncrlf.txt:two\r\nsame.txt:two\n", "", 0),
            ("rg -n two a.txt", "2:two\n", "", 0),
            ("rg -i ONE a.txt", "one\n", "", 0),
            ("rg -l two | sort", "a.txt\ncrlf.txt\nsame.txt\n", "", 0),
            ("rg -c e a.txt", "2\n", "", 0),
            ("rg -w one a.txt b.txt | sort", "a.txt:one\nb.txt:one\n", "", 0),
            ("rg -v one a.txt", "two\nthree\n", "", 0),
            (
                "rg --files | sort",
                "a.txt\nb.txt\nbin.dat\ncase.txt\ncrlf.txt\ncsv.txt\nd1/only1.txt\nd1/sub/y.txt\nd1/x.txt\nd2/only2.txt\nd2/sub/y.txt\nd2/x.txt\nempty\nhex.txt\npng.png\nsame.txt\nspace.txt\ntable.txt\nutf8.txt\n",
                "",
                0,
            ),
            ("rg -g '*.txt' -l three | sort", "a.txt\nb.txt\ncase.txt\nsame.txt\nspace.txt\n", "", 0),
            ("rg -o 't[a-z]+' a.txt", "two\nthree\n", "", 0),
            ("rg nomatch; echo $?", "1\n", "", 0),
            ("rg -A1 one a.txt", "one\ntwo\n", "", 0),
            ("rg -B1 three a.txt", "two\nthree\n", "", 0),
            ("rg -m1 e a.txt", "one\n", "", 0),
            ("rg -e one -e two a.txt", "one\ntwo\n", "", 0),
            ("rg -F 'o.e' a.txt; echo $?", "1\n", "", 0),
            ("rg -q two a.txt; echo $?", "0\n", "", 0),
            ("rg -n left d1", "d1/sub/y.txt:1:left\n", "", 0),
            ("rg --files d1 | sort", "d1/only1.txt\nd1/sub/y.txt\nd1/x.txt\n", "", 0),
            ("rg -l right d2", "d2/sub/y.txt\n", "", 0),
            ("printf 'd2\\n' > .ignore; rg -l right; echo $?", "1\n", "", 0),
            ("printf 'x\\n' | rg x", "x\n", "", 0),
            ("rg -c two a.txt b.txt same.txt | sort", "a.txt:1\nsame.txt:1\n", "", 0),
            ("rg -N two a.txt", "two\n", "", 0),
            ("rg --hidden --files d1 | sort", "d1/only1.txt\nd1/sub/y.txt\nd1/x.txt\n", "", 0),
            ("rg -S One a.txt; rg -S one a.txt", "one\n", "", 0),
            ("rg 'tw(o|x)' a.txt", "two\n", "", 0),
            ("rg -t txt -l three | sort", "a.txt\nb.txt\ncase.txt\nsame.txt\nspace.txt\n", "", 0),
            ("rg missing.txt-pattern missing.txt; echo $?", "2\n", "rg: missing.txt: No such file or directory (os error 2)\n", 0),
            ("rg -x 'one' a.txt", "one\n", "", 0),
        ],
    );
    assert!(bad.is_empty(), "{} of 30 differ:\n{}", bad.len(), bad.join("\n"));
}

/// On Unix `ls -l`, `stat` and `find` read the file system's own mode, link
/// count, owner and group: a private file must not look world-readable.
#[cfg(unix)]
#[test]
fn unix_modes_owners_and_links_are_the_file_systems() {
    use std::os::unix::fs::PermissionsExt;
    let dir = fresh_dir("unix_modes");
    for (name, mode) in [("p600", 0o600), ("p640", 0o640), ("p755", 0o755), ("p777", 0o777)] {
        let path = dir.join(name);
        std::fs::write(&path, "x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    std::fs::create_dir(dir.join("sub")).unwrap();
    std::fs::set_permissions(dir.join("sub"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let id = |flag: &str| {
        let out = Command::new("id").arg(flag).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let (user, group) = (id("-un"), id("-gn"));
    let out = lajush_in(&dir, &["run", "ls -l p600 p640 p755 p777 && ls -ld sub"]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let rows: Vec<Vec<&str>> = out.stdout.lines().map(|l| l.split_whitespace().collect()).collect();
    let modes: Vec<&str> = rows.iter().map(|r| r[0]).collect();
    assert_eq!(modes, ["-rw-------", "-rw-r-----", "-rwxr-xr-x", "-rwxrwxrwx", "drwxr-xr-x"], "{}", out.stdout);
    for r in &rows {
        assert_eq!((r[2], r[3]), (user.as_str(), group.as_str()), "{}", out.stdout);
    }
    assert_eq!(rows[4][1], "2", "a new directory has two links: {}", out.stdout);
    let stat = lajush_in(&dir, &["run", "stat -c '%A %a %U' p600 p777"]);
    assert_eq!(stat.stdout, format!("-rw------- 600 {user}\n-rwxrwxrwx 777 {user}\n"), "{}", stat.stderr);
    let find = lajush_in(&dir, &["run", "find . -perm 600 -o -perm -o+w -type f | sort"]);
    assert_eq!(find.stdout, "./p600\n./p777\n", "{}", find.stderr);
}

/// A built-in whose reader leaves early reports 141 (128 + `SIGPIPE`), as
/// bash reports a GNU producer that signal ended.
#[test]
fn a_closed_reader_gives_the_sigpipe_status() {
    let o = run(
        "sigpipe_status",
        "set -o pipefail; seq 1 1000000 | head -1; echo $?; yes | head -c 2 >/dev/null; seq 1 1000000 | head -1 >/dev/null; echo ${PIPESTATUS[0]}",
    );
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (Some(0), "1\n141\n141\n", ""));
}
