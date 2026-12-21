//! bash's command line, for `lajush.exe` copied (or linked) as `bash.exe` or
//! `sh.exe`: tools that run Git Bash (`bash -c '<command>' [name [args]]`,
//! `bash -lc ...`, `bash script args`, a script on standard input) run lajush
//! instead, with no change on their side.
//!
//! The command runs as written: unlike `lajush run`, Windows paths are not
//! rewritten (see [`crate::winpath`]); MSYS paths (`/c/dir`) name drives, as
//! in Git Bash.
//!
//! Differences from bash: `-l`/`--login` reads no profile (nor does any run
//! read `~/.bashrc`), so a login shell is a plain one; interactive (`-i`) and
//! restricted (`-r`) shells are refused; a script on standard input is read
//! whole before it runs, so its commands cannot read the rest of it; program
//! arguments (beyond the built-in file commands) are passed as written,
//! with no MSYS path conversion. `bash.exe seq 2` runs the bundled `seq`
//! (lajush starts itself that way) unless a script named `seq` exists.

use std::ffi::OsString;
use std::path::Path;

/// The shells the `bash` and `sh` built-ins run: lajush itself, started
/// again with the name first (`lajush sh -c ...`).
pub const SHELL_NAMES: &[&str] = &["bash", "sh"];

/// Whether this binary was started under bash's name (`bash.exe`, `sh`, any case).
pub fn invoked_as_bash(argv0: &Path) -> bool {
    argv0.file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("bash") || s.eq_ignore_ascii_case("sh"))
}

/// The shell name `argv0` was invoked under, lowercased (`bash` or
/// `sh`), whatever its case: `BASH.EXE` and `Sh` count, as they do in
/// [`invoked_as_bash`]. The shim passes this name on, so the current
/// version still runs as that shell.
pub fn shell_name(argv0: &Path) -> Option<&'static str> {
    let stem = argv0.file_stem().and_then(|s| s.to_str())?;
    if stem.eq_ignore_ascii_case("bash") {
        Some("bash")
    } else if stem.eq_ignore_ascii_case("sh") {
        Some("sh")
    } else {
        None
    }
}

/// What to run, as bash's command line gives it.
#[derive(Debug, PartialEq, Eq)]
enum Script {
    /// `-c`: the command text.
    Command(String),
    /// A script file.
    File(String),
    /// Standard input (`-s`, or no operand).
    Stdin,
}

#[derive(Debug, PartialEq, Eq)]
struct Invocation {
    script: Script,
    /// `$0`, if the command line sets it.
    name: Option<String>,
    /// The positional parameters.
    args: Vec<String>,
    /// `set` arguments for the options given (`-e`, `+x`, `-o pipefail`).
    set: Vec<String>,
    /// `shopt` options turned on (`-O name`) or off (`+O name`).
    shopt: Vec<(bool, String)>,
}

/// What the command line asks for instead of running something.
#[derive(Debug, PartialEq, Eq)]
enum Other {
    Version,
    Help,
    /// A usage error: its message.
    Usage(String),
}

const USAGE: &str = "Usage:\tbash [option] ...\n\tbash [option] script-file ...\n\
                     bash options: -c command, -s, -l (no profile is read), -e, -u, -x, -o option, -O shopt_option, ...";

/// The `set` options bash takes as single letters on its command line.
const SET_LETTERS: &str = "abefhkmnptuvxBCEHPT";

fn parse(args: &[String]) -> Result<Invocation, Other> {
    let mut set = Vec::new();
    let mut shopt = Vec::new();
    let mut command = false;
    let mut stdin = false;
    let mut i = 0;
    // Long options come first, as in bash.
    while let Some(arg) = args.get(i).filter(|a| a.starts_with("--") && a.len() > 2) {
        match arg.as_str() {
            "--login" | "--noprofile" | "--norc" | "--noediting" | "--posix" => {}
            "--verbose" => set.push("-v".to_owned()),
            "--rcfile" | "--init-file" => {
                i += 1;
                if args.get(i).is_none() {
                    return Err(Other::Usage(format!("{arg}: option requires an argument")));
                }
            }
            "--version" => return Err(Other::Version),
            "--help" => return Err(Other::Help),
            _ => return Err(Other::Usage(format!("{arg}: invalid option"))),
        }
        i += 1;
    }
    while let Some(arg) = args.get(i) {
        let (on, letters) = match arg.as_bytes().first() {
            Some(b'-') if arg == "-" || arg == "--" => {
                i += 1;
                break;
            }
            Some(b'-') => (true, &arg[1..]),
            Some(b'+') if arg.len() > 1 => (false, &arg[1..]),
            _ => break,
        };
        i += 1;
        let sign = if on { '-' } else { '+' };
        for letter in letters.chars() {
            match letter {
                'c' if on => command = true,
                's' if on => stdin = true,
                'l' => {}
                'i' => return Err(Other::Usage("-i: interactive shells are not supported".to_owned())),
                'r' => return Err(Other::Usage("-r: restricted shells are not supported".to_owned())),
                'o' | 'O' => {
                    let Some(name) = args.get(i) else {
                        return Err(Other::Usage(format!("{sign}{letter}: option requires an argument")));
                    };
                    i += 1;
                    if letter == 'o' {
                        set.push(format!("{sign}o"));
                        set.push(name.clone());
                    } else {
                        shopt.push((on, name.clone()));
                    }
                }
                l if SET_LETTERS.contains(l) => set.push(format!("{sign}{l}")),
                l => return Err(Other::Usage(format!("{sign}{l}: invalid option"))),
            }
        }
    }
    let operands = &args[i.min(args.len())..];
    let (script, name, rest) = if command {
        let Some((text, rest)) = operands.split_first() else {
            return Err(Other::Usage("-c: option requires an argument".to_owned()));
        };
        match rest.split_first() {
            Some((name, rest)) => (Script::Command(text.clone()), Some(name.clone()), rest),
            None => (Script::Command(text.clone()), None, rest),
        }
    } else if stdin || operands.is_empty() {
        (Script::Stdin, None, operands)
    } else {
        (Script::File(operands[0].clone()), Some(operands[0].clone()), &operands[1..])
    };
    Ok(Invocation { script, name, args: rest.to_vec(), set, shopt })
}

/// Runs a script read from standard input and then its EXIT trap, whose own `exit` replaces the status.
/// @param shell: the shell, used for nothing after this; @param text: the script; @param params: its streams.
async fn run_to_exit(
    shell: &mut crate::engine::Shell,
    text: String,
    params: &brush_core::ExecutionParameters,
) -> Result<brush_core::ExecutionResult, brush_core::Error> {
    let mut ran = shell.run_string(text, &brush_core::SourceInfo::from("stdin"), params).await?;
    shell.set_last_exit_status(ran.exit_code.into());
    let _ = shell.on_exit().await;
    ran.exit_code = shell.last_exit_status().into();
    Ok(ran)
}

/// Runs bash's command line as a shell of the given name (`$0` when the line gives none); returns the exit status.
/// @param shell_name: the shell's name; @param args: the command line without the program name.
pub fn main(shell_name: &str, args: &[OsString]) -> u8 {
    let Some(args) = args.iter().map(|a| a.to_str().map(str::to_owned)).collect::<Option<Vec<String>>>() else {
        eprintln!("bash: arguments must be valid Unicode");
        return 2;
    };
    let invocation = match parse(&args) {
        Ok(invocation) => invocation,
        Err(Other::Version) => {
            return crate::cli::print_stdout_line("bash", &format!("lajush {}, a bash-compatible shell", env!("CARGO_PKG_VERSION")));
        }
        Err(Other::Help) => {
            return crate::cli::print_stdout_line("bash", USAGE);
        }
        Err(Other::Usage(message)) => {
            eprintln!("bash: {message}\n{USAGE}");
            return 2;
        }
    };
    let script = match &invocation.script {
        Script::Stdin => {
            let mut text = Vec::new();
            if let Err(e) = std::io::Read::read_to_end(&mut std::io::stdin(), &mut text) {
                eprintln!("bash: cannot read standard input: {e}");
                return 2;
            }
            Some(String::from_utf8_lossy(&text).into_owned())
        }
        _ => None,
    };
    let cap = match crate::config::Config::max_shell_tasks_from_env() {
        Ok(cap) => cap,
        Err(e) => {
            eprintln!("bash: {e}");
            return 2;
        }
    };
    let runtime =
        match tokio::runtime::Builder::new_multi_thread().enable_all().max_blocking_threads(crate::config::MAX_BLOCKING_THREADS).build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("bash: cannot start runtime: {e}");
                return 2;
            }
        };
    let code = runtime.block_on(async {
        let name = invocation.name.clone().or_else(|| Some(shell_name.to_owned()));
        let spawner = crate::spawner::ShellTaskSpawner::new(cap);
        let mut shell = match crate::engine::new_named_shell_with_spawner(name, invocation.args.clone(), spawner).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("bash: cannot create shell: {e}");
                return 2;
            }
        };
        let params = shell.default_exec_params();
        let source = brush_core::SourceInfo::from("bash");
        if !invocation.set.is_empty() {
            let words: Vec<String> = invocation.set.iter().map(|w| quote(w)).collect();
            if let Err(e) = shell.run_string(format!("set {}", words.join(" ")), &source, &params).await {
                eprintln!("bash: {e}");
                return 2;
            }
        }
        for (on, name) in &invocation.shopt {
            let flag = if *on { "-s" } else { "-u" };
            if let Err(e) = shell.run_string(format!("shopt {flag} {}", quote(name)), &source, &params).await {
                eprintln!("bash: {e}");
                return 2;
            }
        }
        let result = match (&invocation.script, script) {
            (Script::Command(text), _) => shell.run_dash_c_command(text.as_str()).await,
            (Script::File(path), _) => shell.run_script(Path::new(path), invocation.args.iter().cloned()).await,
            (Script::Stdin, Some(text)) => run_to_exit(&mut shell, text, &params).await,
            (Script::Stdin, None) => unreachable!("standard input was read above"),
        };
        match result {
            Ok(result) => result.exit_code.into(),
            Err(e) => {
                eprintln!("bash: {e}");
                2
            }
        }
    });
    crate::spawner::shutdown_runtime(runtime);
    code
}

/// `word` single-quoted for the shell.
fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn bash_names_start_bash_mode() {
        let windows_path = cfg!(windows).then_some(r"C:\Git\bin\BASH.EXE");
        for name in ["bash.exe", "/usr/bin/bash", "sh.exe", "sh"].into_iter().chain(windows_path) {
            assert!(invoked_as_bash(Path::new(name)), "{name}");
        }
        for name in ["lajush.exe", "bashful.exe", "zsh"] {
            assert!(!invoked_as_bash(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn shell_names_match_whatever_their_case() {
        assert_eq!(shell_name(Path::new("BASH.EXE")), Some("bash"));
        assert_eq!(shell_name(Path::new("/usr/bin/Sh")), Some("sh"));
        assert_eq!(shell_name(Path::new("bash")), Some("bash"));
        assert_eq!(shell_name(Path::new("lajush.exe")), None);
        assert_eq!(shell_name(Path::new("bashful.exe")), None);
    }

    #[test]
    fn dash_c_takes_its_name_and_arguments() {
        let got = parse(&args(&["-c", "echo", "zero", "a", "b"])).unwrap();
        assert_eq!(got.script, Script::Command("echo".into()));
        assert_eq!((got.name.as_deref(), got.args), (Some("zero"), args(&["a", "b"])));
        let got = parse(&args(&["-lc", "echo"])).unwrap();
        assert_eq!((got.script, got.name), (Script::Command("echo".into()), None));
    }

    #[test]
    fn options_become_set_and_shopt() {
        let got = parse(&args(&["--login", "-e", "+x", "-o", "pipefail", "-O", "extglob", "+O", "failglob", "-c", ":"])).unwrap();
        assert_eq!(got.set, args(&["-e", "+x", "-o", "pipefail"]));
        assert_eq!(got.shopt, vec![(true, "extglob".to_owned()), (false, "failglob".to_owned())]);
    }

    #[test]
    fn scripts_come_from_files_or_stdin() {
        let got = parse(&args(&["s.sh", "x"])).unwrap();
        assert_eq!((got.script, got.name.as_deref(), got.args), (Script::File("s.sh".into()), Some("s.sh"), args(&["x"])));
        assert_eq!(parse(&args(&[])).unwrap().script, Script::Stdin);
        let got = parse(&args(&["-s", "p"])).unwrap();
        assert_eq!((got.script, got.args), (Script::Stdin, args(&["p"])));
        let got = parse(&args(&["--", "-x.sh"])).unwrap();
        assert_eq!(got.script, Script::File("-x.sh".into()));
    }

    #[test]
    fn usage_errors() {
        let usage = |list: &[&str]| match parse(&args(list)) {
            Err(Other::Usage(m)) => m,
            other => panic!("{list:?}: {other:?}"),
        };
        assert_eq!(usage(&["-c"]), "-c: option requires an argument");
        assert_eq!(usage(&["-Z"]), "-Z: invalid option");
        assert_eq!(usage(&["--bogus"]), "--bogus: invalid option");
        assert_eq!(usage(&["-o"]), "-o: option requires an argument");
        assert!(usage(&["-i"]).starts_with("-i:"));
        assert_eq!(parse(&args(&["--version"])), Err(Other::Version));
    }
}
