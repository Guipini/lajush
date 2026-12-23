//! `lajush.exe` copied as `bash.exe` takes bash's command line, the way coding agents and
//! other tools call Git Bash: `bash -c '<command>' [name [args]]`, `bash -lc ...`,
//! `bash script args`, or a script on standard input.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(30);

struct Out {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// The lajush binary copied as `bash.exe`, once per test process.
fn bash_exe() -> &'static Path {
    static EXE: OnceLock<PathBuf> = OnceLock::new();
    EXE.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("lajush_bash_mode_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("bash.exe");
        std::fs::copy(env!("CARGO_BIN_EXE_lajush"), &exe).unwrap();
        exe
    })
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

/// Runs `bash.exe` with `args` in `dir`, feeding `stdin` if given (else the null device).
fn bash(dir: &Path, args: &[&str], stdin: Option<&str>) -> Out {
    let mut child = Command::new(bash_exe())
        .args(args)
        .current_dir(dir)
        .env("PATH", system_path())
        .env_remove("PWD")
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bash.exe");
    let feeder = stdin.map(|text| {
        let mut w = child.stdin.take().unwrap();
        let bytes = text.as_bytes().to_vec();
        std::thread::spawn(move || {
            let _ = w.write_all(&bytes);
        })
    });
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let to = std::thread::spawn(move || {
        let mut s = String::new();
        so.read_to_string(&mut s).ok();
        s
    });
    let te = std::thread::spawn(move || {
        let mut s = String::new();
        se.read_to_string(&mut s).ok();
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().expect("wait") {
            break st;
        }
        if start.elapsed() > DEADLINE {
            child.kill().ok();
            panic!("bash.exe {args:?} did not finish within {DEADLINE:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if let Some(f) = feeder {
        f.join().unwrap();
    }
    Out { code: status.code(), stdout: to.join().unwrap(), stderr: te.join().unwrap() }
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
    let d = std::env::temp_dir().join(format!("lajush_bash_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    TempDir(d)
}

/// `C:\dir\f` as Git Bash writes it: `/c/dir/f`.
#[cfg(windows)]
fn msys(p: &Path) -> String {
    let s = p.to_str().unwrap().replace('\\', "/");
    let (drive, rest) = s.split_once(':').unwrap();
    format!("/{}{rest}", drive.to_ascii_lowercase())
}

/// `dir`'s real path the way `pwd -W` prints it: `C:/dir`.
#[cfg(windows)]
fn windows_form(dir: &Path) -> String {
    let real = std::fs::canonicalize(dir).unwrap();
    let text = real.to_str().unwrap();
    text.strip_prefix(r"\\?\").unwrap_or(text).replace('\\', "/")
}

#[test]
fn dash_c_takes_a_name_and_arguments() {
    let d = fresh_dir("dash_c");
    let o = bash(&d, &["-c", r#"echo "$0|$1|$2|$#""#, "zero", "a", "b c"], None);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "zero|a|b c|2\n"), "stderr: {}", o.stderr);
    let o = bash(&d, &["-c", "exit 7"], None);
    assert_eq!((o.code, o.stdout.as_str()), (Some(7), ""), "stderr: {}", o.stderr);
}

#[test]
fn option_clusters_and_long_options() {
    let d = fresh_dir("options");
    let o = bash(&d, &["-lc", "echo ok"], None);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "ok\n"), "stderr: {}", o.stderr);
    let o = bash(&d, &["--login", "--noprofile", "--norc", "-c", "echo ok"], None);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "ok\n"), "stderr: {}", o.stderr);
    let o = bash(&d, &["-ec", "false; echo not reached"], None);
    assert_eq!((o.code, o.stdout.as_str()), (Some(1), ""), "stderr: {}", o.stderr);
    let o = bash(&d, &["-o", "pipefail", "-c", "false | true; echo $?"], None);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "1\n"), "stderr: {}", o.stderr);
}

#[test]
fn bad_invocations_fail_with_status_2() {
    let d = fresh_dir("bad");
    let o = bash(&d, &["-c"], None);
    assert_eq!(o.code, Some(2), "stdout: {} stderr: {}", o.stdout, o.stderr);
    assert!(o.stderr.contains("-c: option requires an argument"), "{}", o.stderr);
    let o = bash(&d, &["-Z", "-c", "true"], None);
    assert_eq!(o.code, Some(2), "stdout: {} stderr: {}", o.stdout, o.stderr);
    assert!(o.stderr.contains("-Z: invalid option"), "{}", o.stderr);
    let o = bash(&d, &["-i", "-c", "true"], None);
    assert_eq!(o.code, Some(2), "stdout: {} stderr: {}", o.stdout, o.stderr);
}

#[test]
fn a_script_comes_from_a_file_or_standard_input() {
    let d = fresh_dir("script");
    std::fs::write(d.join("s.sh"), "echo \"$0 $1 $#\"\n").unwrap();
    let o = bash(&d, &["s.sh", "x"], None);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "s.sh x 1\n"), "stderr: {}", o.stderr);
    let o = bash(&d, &[], Some("echo one\necho two\nexit 4\n"));
    assert_eq!((o.code, o.stdout.as_str()), (Some(4), "one\ntwo\n"), "stderr: {}", o.stderr);
    let o = bash(&d, &["-s", "p", "q"], Some("echo \"$1$2\"\n"));
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "pq\n"), "stderr: {}", o.stderr);
}

#[test]
fn the_exit_trap_runs_however_the_script_is_given() {
    let d = fresh_dir("exit_trap");
    for (script, code, stdout) in [
        ("trap 'echo bye:$?' EXIT\necho hi\n", 0, "hi\nbye:0\n"),
        ("trap 'echo bye:$?' EXIT\nexit 4\n", 4, "bye:4\n"),
        ("trap 'exit 7' EXIT\nexit 4\n", 7, ""),
    ] {
        std::fs::write(d.join("t.sh"), script).unwrap();
        for (args, stdin) in [(vec!["-c", script], None), (vec!["t.sh"], None), (vec![], Some(script))] {
            let o = bash(&d, &args, stdin);
            assert_eq!((o.code, o.stdout.as_str()), (Some(code), stdout), "{args:?} stderr: {}", o.stderr);
        }
    }
}

/// The shape of a coding agent's tool call: source the shell snapshot by its MSYS path, run
/// the command, and leave the working directory in a file named by its MSYS path.
#[cfg(windows)]
#[test]
fn agent_tool_call_shape() {
    let d = fresh_dir("tool_call");
    let snapshot = d.join("snapshot.sh");
    std::fs::write(&snapshot, "f() { echo from-snapshot; }\nexport SNAP=1\n").unwrap();
    let cwd_file = d.join("cwd.txt");
    let command = format!(
        "source {} 2>/dev/null || true && \\builtin shopt -u extglob 2>/dev/null || true && \
         {{ eval 'f; echo $SNAP' < /dev/null; }} && {{ case ${{PWD-}} in /?|/?/*|//*) false;; esac \
         && pwd -PW 2>/dev/null >| '{cwd}' || pwd -P >| '{cwd}'; }}",
        msys(&snapshot),
        cwd = msys(&cwd_file),
    );
    let o = bash(&d, &["-c", &command], None);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "from-snapshot\n1\n"), "stderr: {}", o.stderr);
    let cwd = std::fs::read_to_string(&cwd_file).unwrap();
    assert_eq!(cwd, format!("{}\n", windows_form(&d)));
}

/// Commands lajush runs by starting itself again (`timeout`, bundled `factor`) work
/// under the name `bash.exe` too.
#[test]
fn commands_lajush_starts_itself_for_still_run() {
    let d = fresh_dir("self");
    #[cfg(windows)]
    let (program, hi) = ("cmd /c echo hi", "hi\r\n");
    #[cfg(unix)]
    let (program, hi) = ("/bin/echo hi", "hi\n");
    let o = bash(&d, &["-c", &format!("timeout 20 {program}; factor 6")], None);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), format!("{hi}6: 2 3\n").as_str()), "stderr: {}", o.stderr);
    let o = bash(&d, &["-c", "bash -c 'echo $0 $1' x y; sh -c 'echo $0'"], None);
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "x y\nsh\n"), "stderr: {}", o.stderr);
}

/// A hook: `bash -c "<program>"` with JSON on standard input, read by the program.
#[test]
fn dash_c_passes_standard_input_on() {
    let d = fresh_dir("hook");
    let o = bash(&d, &["-c", "cat"], Some("{\"tool\":\"x\"}\n"));
    assert_eq!((o.code, o.stdout.as_str()), (Some(0), "{\"tool\":\"x\"}\n"), "stderr: {}", o.stderr);
}

#[test]
fn a_shell_named_sh_starts_in_posix_mode() {
    let dir = fresh_dir("sh");
    let script = "shopt -qo posix && echo posix; sh -c 'shopt -qo posix && echo posix; export -Z; echo on'; echo $?; bash -c 'shopt -qo posix; echo $?'";
    let got = bash(&dir, &["-c", script], None);
    assert_eq!((got.code, got.stdout.as_str()), (Some(0), "posix\n2\n1\n"), "{}", got.stderr);
}
