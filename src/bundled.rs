//! Bundled GNU coreutils (uutils) that ship inside the lajush binary.
//!
//! uutils write to the process's own standard streams, so each one runs as a
//! child process, busybox-style: `lajush <name> <args>`. That way shell
//! redirections, pipes and the shell's working directory apply to it exactly
//! as they do to any external program. This form is internal, not part of the
//! documented CLI.
//!
//! The name goes in argv\[1\], not argv\[0\], because Windows cannot set a
//! child's argv\[0\]; uutils is told to read its name from argv\[1\] so its
//! messages say `ls:`, not `lajush.exe:`.
//!
//! The shim builtin follows brush-shell's
//! `src/bundled.rs`, used under its MIT license:
//!
//! ```text
//! MIT License
//!
//! Copyright (c) 2024 reuben olinsky
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.
//! ```

use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{self, CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::results::ExecutionSpawnResult;
use brush_core::{ExecutionExitCode, ExecutionResult};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write;
use std::sync::OnceLock;

/// Names that stay with the native program of the same name, unbundled:
/// their output is compatible enough, and agents rarely need the GNU form.
pub const NATIVE_NAMES: &[&str] = &["hostname", "whoami", "more"];

type BundledFn = fn(Vec<OsString>) -> i32;

/// All bundled commands, keyed by name.
pub fn registry() -> &'static HashMap<String, BundledFn> {
    static REGISTRY: OnceLock<HashMap<String, BundledFn>> = OnceLock::new();
    REGISTRY.get_or_init(brush_coreutils_builtins::bundled_commands)
}

/// The bundled commands the shell runs, each in a process of its own: all but [`NATIVE_NAMES`] and those it has a version of.
/// @param taken: whether the shell has its own version of a command, the same for every shell.
pub fn shim_names(taken: impl Fn(&str) -> bool) -> &'static HashSet<&'static str> {
    SHIMS.get_or_init(|| registry().keys().map(String::as_str).filter(|name| !NATIVE_NAMES.contains(name) && !taken(name)).collect())
}

/// Whether the shell starts lajush again for this command, so that it runs in a process of its own. @param name: the command.
pub(crate) fn is_shim(name: &str) -> bool {
    crate::bash_cli::SHELL_NAMES.contains(&name) || SHIMS.get().is_some_and(|names| names.contains(name))
}

/// What [`shim_names`] found.
static SHIMS: OnceLock<HashSet<&'static str>> = OnceLock::new();

/// Whether [`dispatch`] runs `name` as a bundled command.
pub fn is_bundled(name: &str) -> bool {
    !crate::SUBCOMMANDS.contains(&name) && registry().contains_key(name)
}

/// If the first of `args` (argv without argv\[0\]) names a bundled command and is not one of [`crate::SUBCOMMANDS`], runs it with `args` as its argv and returns its exit code; otherwise returns `None`.
/// @param args: the process's arguments.
pub fn dispatch(args: &[OsString]) -> Option<i32> {
    let name = args.first()?.to_str()?;
    if !is_bundled(name) {
        return None;
    }
    let func = registry().get(name)?;
    // Must run before the command first asks uucore for its name (it is cached).
    uucore::set_utility_is_second_arg();
    if name == "cp" && args.iter().any(|a| a.eq_ignore_ascii_case("NUL")) {
        return Some(quiet_broken_pipe(name, || cp_with_null(*func, args)));
    }
    let mut args = args.to_vec();
    if name == "touch" && touches_links_now(&args) {
        args.push("--date=now".into());
    }
    Some(quiet_broken_pipe(name, || func(args)))
}

/// Whether these arguments of `touch` give links themselves the present time. uutils would write its mark for "now" there as if it were a time (in 1970).
/// @param args: `touch`'s arguments.
fn touches_links_now(args: &[OsString]) -> bool {
    let mut links = false;
    let mut value = false;
    for arg in args.iter().skip(1).map(|a| a.to_string_lossy()).take_while(|a| a != "--") {
        if std::mem::take(&mut value) {
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            if ["d", "r"].iter().any(|first| long.starts_with(first)) {
                return false;
            }
            links |= long.starts_with("no-d");
        } else if let Some(short) = arg.strip_prefix('-') {
            if short.contains(['d', 'r', 't']) {
                return false;
            }
            links |= short.contains('h');
        }
        value = arg == "--time";
    }
    links
}

/// Runs a bundled command as a GNU program runs when its reader goes away
/// (`seq 9 | od | head -1`): `SIGPIPE` ends it, with status 141 and no
/// message. Unix: `SIGPIPE` is put back to its default, which Rust's runtime
/// changed to ignored.
#[cfg(unix)]
fn quiet_broken_pipe(_name: &str, run: impl FnOnce() -> i32) -> i32 {
    // SAFETY: setting a signal's disposition to its default.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    run()
}

/// Windows has no `SIGPIPE`: a write to a pipe with no reader fails, and the
/// command says so on stderr and exits 1. While stdout is a pipe and stderr
/// is not a console, stderr goes through a filter that drops those messages;
/// a command that had one ends with 141.
#[cfg(windows)]
fn quiet_broken_pipe(name: &str, run: impl FnOnce() -> i32) -> i32 {
    use std::io::{BufRead, Write};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_CHAR, FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
    // SAFETY: plain queries of this process's standard handles.
    let (out, err) = unsafe { (GetStdHandle(STD_OUTPUT_HANDLE), GetStdHandle(STD_ERROR_HANDLE)) };
    // SAFETY: as above; an invalid handle gives FILE_TYPE_UNKNOWN.
    if unsafe { GetFileType(out) != FILE_TYPE_PIPE || GetFileType(err) == FILE_TYPE_CHAR } {
        return run();
    }
    let Ok((reader, writer)) = std::io::pipe() else { return run() };
    // SAFETY: the handle stays this process's stderr, put back below.
    if unsafe { SetStdHandle(STD_ERROR_HANDLE, writer.as_raw_handle()) } == 0 {
        return run();
    }
    let prefix = format!("{name}: ");
    let raw_err = err as usize;
    let filter = std::thread::spawn(move || {
        // SAFETY: the original stderr outlives this thread (joined below)
        // and is never closed through this File.
        let target = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_handle(raw_err as _) });
        let mut target: &std::fs::File = &target;
        let mut lines = std::io::BufReader::new(reader);
        let mut line = Vec::new();
        let mut dropped = false;
        while lines.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            if is_broken_pipe_message(&line, &prefix) {
                dropped = true;
            } else {
                let _ = target.write_all(&line);
            }
            line.clear();
        }
        dropped
    });
    let code = run();
    // SAFETY: putting back the handle taken above.
    unsafe { SetStdHandle(STD_ERROR_HANDLE, err) };
    drop(writer);
    let dropped = filter.join().unwrap_or(false);
    if dropped && code != 0 { i32::from(crate::builtin_io::BROKEN_PIPE_STATUS) } else { code }
}

/// Whether `line` is a command's (`prefix`) or its runtime's message that
/// its stdout's reader went away.
#[cfg(any(windows, test))]
fn is_broken_pipe_message(line: &[u8], prefix: &str) -> bool {
    let text = String::from_utf8_lossy(line);
    let text = text.trim_end();
    (text.starts_with(prefix) || text.starts_with("brush: error flushing stdout: "))
        && (text.ends_with(": Broken pipe") || text.contains("The pipe is being closed") || text.ends_with("(os error 232)"))
}

/// Runs `cp` with each `NUL` source operand (what `/dev/null` reaches a
/// started program as) taken by an empty file named `null` in a temporary
/// folder of its own, removed afterwards: Windows cannot copy from its null
/// device. A `NUL` destination is left alone: copying into it works.
fn cp_with_null(func: BundledFn, args: &[OsString]) -> i32 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("lajush-null-{}-{n}", std::process::id()));
    let empty = dir.join("null");
    if let Err(e) = std::fs::create_dir(&dir).and_then(|()| std::fs::File::create(&empty)) {
        eprintln!("cp: cannot stand in for the null device: {e}");
        return 1;
    }
    // With a target-directory option every operand is a source; else the last is the destination.
    let targeted = args.iter().map(|a| a.to_string_lossy()).any(|a| a.starts_with("-t") || a.starts_with("--target-directory"));
    let last = args.len() - 1;
    let args = args
        .iter()
        .enumerate()
        .map(|(i, a)| if a.eq_ignore_ascii_case("NUL") && (targeted || i != last) { empty.clone().into_os_string() } else { a.clone() })
        .collect();
    let code = func(args);
    let _ = std::fs::remove_dir_all(&dir);
    code
}

/// Bundled commands whose operands name files. Run as programs of their own,
/// they would read an MSYS drive path (`/c/dir/f`) as `\c\dir\f` on the
/// current drive, so [`relaunch`] gives them the path the shell reads
/// (`C:/dir/f`, by [`brush_core::sys::fs::msys_drive_path`]). Commands whose
/// arguments are text, not files (`echo`, `printf`, `expr`, `basename`, …),
/// get theirs as written.
const FILE_NAMES: &[&str] = &[
    "b2sum",
    "base32",
    "base64",
    "basenc",
    "cksum",
    "comm",
    "cp",
    "csplit",
    "dd",
    "df",
    "dir",
    "du",
    "expand",
    "fmt",
    "fold",
    "join",
    "link",
    "ln",
    "md5sum",
    "mkdir",
    "mktemp",
    "mv",
    "nl",
    "od",
    "paste",
    "pr",
    "ptx",
    "readlink",
    "realpath",
    "rm",
    "rmdir",
    "sha1sum",
    "sha224sum",
    "sha256sum",
    "sha384sum",
    "sha512sum",
    "shred",
    "shuf",
    "split",
    "sum",
    "tac",
    "tee",
    "touch",
    "truncate",
    "tsort",
    "unexpand",
    "unlink",
    "vdir",
];

/// `arg` with an MSYS drive path in it made the Windows path it names: the
/// whole argument, or the value of `--name=value` (and of `dd`'s `if=` and
/// `of=`). Anything else, and every argument off Windows, is kept.
fn drive_arg(name: &str, arg: CommandArg) -> CommandArg {
    let CommandArg::String(text) = &arg else { return arg };
    let (option, value) = match text.split_once('=') {
        Some((option, value)) if option.starts_with("--") || (name == "dd" && matches!(option, "if" | "of")) => (Some(option), value),
        _ => (None, text.as_str()),
    };
    let Some(path) = brush_core::sys::fs::msys_drive_path(std::path::Path::new(value)) else { return arg };
    let path = path.to_string_lossy();
    CommandArg::String(option.map_or_else(|| path.to_string(), |option| format!("{option}={path}")))
}

/// The builtin behind every bundled name: relaunches this binary to run it.
pub struct Shim {
    args: Vec<CommandArg>,
}

impl ParseArgs for Shim {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - bundled GNU command\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

impl<SE: ShellExtensions> Builtin<SE> for Shim {
    type Error = brush_core::Error;

    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        relaunch(context, self.args).await
    }
}

/// Runs a bundled command by starting this binary again; returns its status.
/// @param context: the running command, whose name says which. @param args: its arguments.
async fn relaunch<SE: ShellExtensions>(
    context: ExecutionContext<'_, SE>,
    args: Vec<CommandArg>,
) -> Result<ExecutionResult, brush_core::Error> {
    let Ok(exe) = crate::self_exe::path() else {
        let _ = writeln!(context.stderr(), "lajush: cannot find its own executable");
        return Ok(ExecutionExitCode::CannotExecute.into());
    };
    let name = context.command_name.clone();
    // args[0] is dropped by the external-command path; argv0 below names the child.
    let mut child_args = vec![CommandArg::String(String::new()), CommandArg::String(name.clone())];
    if FILE_NAMES.contains(&name.as_str()) {
        child_args.extend(args.into_iter().map(|arg| drive_arg(&name, arg)));
    } else {
        child_args.extend(args);
    }
    let mut cmd = commands::SimpleCommand::new(
        commands::ShellForCommand::ParentShell(context.shell),
        context.params,
        exe.to_string_lossy().into_owned(),
        child_args,
    );
    cmd.use_functions = false;
    // On Unix the child keeps this program's path as argv[0], as it does on
    // Windows (which has no separate argv[0]): named `sh` or `bash` there,
    // it would read its first argument as a script when a file of that name
    // is in the folder.
    #[cfg(windows)]
    {
        cmd.argv0 = Some(name);
    }
    match cmd.execute().await? {
        ExecutionSpawnResult::StartedProcess(child) => crate::launch::wait(child).await,
        other => Ok(other.wait().await?.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn drive_paths_become_the_windows_paths_they_name() {
        let given = |name: &str, text: &str| drive_arg(name, CommandArg::String(text.to_owned())).to_string();
        assert_eq!(given("cp", "/c/dir/f"), "C:/dir/f");
        assert_eq!(given("rm", "/d"), "D:\\");
        assert_eq!(given("cp", "--target-directory=/c/x"), "--target-directory=C:/x");
        assert_eq!(given("dd", "of=/c/x"), "of=C:/x");
        // Not a drive path, or not where the command reads a path.
        assert_eq!(given("cp", "if=/c/x"), "if=/c/x");
        assert_eq!(given("cp", "/cd/x"), "/cd/x");
        assert_eq!(given("cp", "dir/f"), "dir/f");
        assert_eq!(given("cp", "-r"), "-r");
    }

    #[test]
    fn a_link_touched_without_a_time_is_told_apart() {
        // @param line: `touch`'s arguments.
        let now = |line: &str| touches_links_now(&line.split(' ').map(OsString::from).collect::<Vec<_>>());
        for line in
            ["touch -h l", "touch -cmh l", "touch l --no-dereference", "touch --no-deref l", "touch -h --time atime l", "touch -h -- -d"]
        {
            assert!(now(line), "{line}");
        }
        for line in ["touch f", "touch -c f", "touch -hd 2020-01-01 l", "touch -h --date=now l", "touch -h --ref f l", "touch -- -h"] {
            assert!(!now(line), "{line}");
        }
    }

    #[test]
    fn broken_pipe_messages_are_told_apart() {
        let p = "od: ";
        assert!(is_broken_pipe_message(b"od: Broken pipe\n", p));
        assert!(is_broken_pipe_message(b"od: error writing 'standard output': The pipe is being closed.\r\n", p));
        assert!(is_broken_pipe_message(b"brush: error flushing stdout: The pipe is being closed. (os error 232)\n", p));
        assert!(!is_broken_pipe_message(b"base64: Broken pipe\n", p), "another command's message");
        assert!(!is_broken_pipe_message(b"od: x: No such file or directory\n", p));
        assert!(!is_broken_pipe_message(b"Broken pipe\n", p));
    }

    #[test]
    fn no_subcommand_is_a_bundled_name() {
        for sub in crate::SUBCOMMANDS {
            assert!(!registry().contains_key(*sub), "subcommand {sub} collides with a bundled command");
        }
    }

    #[test]
    fn native_names_are_not_bundled_or_shimmed() {
        for n in NATIVE_NAMES {
            assert!(!registry().contains_key(*n), "{n} is bundled again; the native program owns it");
            assert!(!is_shim(n));
            assert!(!is_bundled(n));
        }
    }
}
