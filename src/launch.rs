//! Runs a program for a built-in that needs to know how it ended, not only its status: `xargs` stops when a signal ended a command, and says which.

use std::cell::Cell;

use brush_core::commands::{CommandArg, ShellForCommand, SimpleCommand};
use brush_core::extensions::ShellExtensions;
use brush_core::processes::{ChildProcess, ProcessWaitResult};
use brush_core::results::ExecutionSpawnResult;
use brush_core::{ErrorKind, ExecutionParameters, ExecutionResult, Shell};

use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::program::{CANNOT_INVOKE, NOT_FOUND, findable};

tokio::task_local! {
    /// The signal that ended the process [`wait`] waited for, inside [`run`].
    static SIGNAL: Cell<Option<i32>>;
}

/// `SIGPIPE`, which ends a GNU program whose reader is gone.
const PIPE: i32 = 13;

/// How a command ended.
pub(crate) enum Ended {
    Exited(u8),
    /// By this signal.
    Killed(i32),
    /// It did not start: the status for that, and why.
    NotRun(u8, String),
    /// It did not start because its arguments are too long for the system.
    TooLong,
    /// It did not start for want of processes, memory or descriptors.
    Busy(String),
}

/// Whether a command of this name is a process of its own: a program, or a built-in that lajush starts itself again for.
/// @param shell: the shell that would run it. @param name: the command.
pub(crate) fn is_process<SE: ShellExtensions>(shell: &Shell<SE>, name: &str) -> bool {
    let builtin = shell.builtins().get(name).is_some_and(|b| b.is_enabled());
    !builtin || name == "timeout" || crate::bundled::is_bundled(name) || crate::bash_cli::SHELL_NAMES.contains(&name)
}

/// Runs a program, or the built-in that stands for one, and waits for it: never a function, nor a built-in only a shell has.
/// @param shell: the shell it runs in; @param params: its open files; @param words: its name and arguments.
pub(crate) async fn run<SE: ShellExtensions>(shell: &mut Shell<SE>, params: ExecutionParameters, words: Vec<String>) -> Ended {
    if let Err((status, why)) = findable(shell, &words[0]) {
        return Ended::NotRun(status, why.to_owned());
    }
    let own = shell.builtins().get(&words[0]).is_some_and(|b| b.is_enabled());
    let name = words[0].clone();
    let mut command = SimpleCommand::new(ShellForCommand::ParentShell(shell), params, name, words.into_iter().map(CommandArg::String));
    command.use_functions = false;
    let work = async move {
        let done = match command.execute().await {
            Ok(ExecutionSpawnResult::StartedProcess(child)) => wait(child).await,
            Ok(other) => other.wait().await.map(ExecutionResult::from),
            Err(e) => Err(e),
        };
        match done {
            Ok(result) => ended(result.exit_code.into(), own),
            Err(e) => not_run(&e),
        }
    };
    SIGNAL.scope(Cell::new(None), work).await
}

/// What a status means. lajush's commands end with 141 where a signal ends GNU's because the reader is gone, and on Windows,
/// which has no signals, its `kill` ends a process with 128 plus the signal. @param status: the status. @param own: whether the command is lajush's.
fn ended(status: u8, own: bool) -> Ended {
    if let Some(signal) = SIGNAL.with(Cell::get) {
        return Ended::Killed(signal);
    }
    match status {
        BROKEN_PIPE_STATUS if own => Ended::Killed(PIPE),
        129..=159 if cfg!(windows) => Ended::Killed(i32::from(status) - 128),
        _ => Ended::Exited(status),
    }
}

/// @param e: why a command has no status. @returns what that means.
fn not_run(e: &brush_core::Error) -> Ended {
    match e.kind() {
        ErrorKind::CommandNotFound(_) => Ended::NotRun(NOT_FOUND, "No such file or directory".to_owned()),
        ErrorKind::FailedToExecuteCommand(_, e) if is_too_long(e) => Ended::TooLong,
        ErrorKind::FailedToExecuteCommand(_, e) if is_shortage(e) => Ended::Busy(os_error_text(e)),
        ErrorKind::FailedToExecuteCommand(_, e) => Ended::NotRun(CANNOT_INVOKE, os_error_text(e)),
        _ => Ended::NotRun(CANNOT_INVOKE, e.to_string()),
    }
}

/// Whether the system refused a command line for its length. @param e: its answer.
fn is_too_long(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::ArgumentListTooLong || (cfg!(windows) && e.raw_os_error() == Some(206))
}

/// Whether the system had no room for one more process, which another's end may make. @param e: its answer.
fn is_shortage(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    return matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EMFILE | libc::ENFILE | libc::ENOMEM));
    #[cfg(windows)]
    return matches!(e.kind(), std::io::ErrorKind::OutOfMemory);
}

/// Waits for a process, and inside [`run`] notes the signal that ended it: a status of 137 alone may also be the program's own.
/// @param child: the process.
pub(crate) async fn wait(mut child: ChildProcess) -> Result<ExecutionResult, brush_core::Error> {
    #[cfg(unix)]
    if SIGNAL.try_with(|_| ()).is_ok()
        && let Some(pid) = child.pid()
    {
        let signal = signal_that_ended(pid).await;
        SIGNAL.with(|s| s.set(signal));
    }
    Ok(match child.wait().await? {
        ProcessWaitResult::Completed(result) => result,
        ProcessWaitResult::Stopped => ExecutionResult::stopped(),
    })
}

/// Waits until a child has ended, and leaves it to be waited for. @param pid: the child.
/// @returns the signal that ended it, if one did.
#[cfg(unix)]
async fn signal_that_ended(pid: i32) -> Option<i32> {
    let mut children = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()).ok()?;
    loop {
        match look_at(pid) {
            Child::Runs => children.recv().await?,
            Child::Ended(signal) => return signal,
        }
    }
}

/// What a child does, and the signal that ended it.
#[cfg(unix)]
enum Child {
    Runs,
    Ended(Option<i32>),
}

/// Looks at a child without waiting for it. @param pid: the child.
#[cfg(unix)]
fn look_at(pid: i32) -> Child {
    // SAFETY: an all-zero siginfo_t is valid, and waitid only writes to it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let options = libc::WEXITED | libc::WNOWAIT | libc::WNOHANG;
    // SAFETY: `info` lives across the call; WNOWAIT leaves the child to its owner.
    if unsafe { libc::waitid(libc::P_PID, pid.cast_unsigned(), &raw mut info, options) } != 0 {
        return Child::Ended(None);
    }
    // SAFETY: waitid filled `info` for a child, or left it zero.
    let (ended, status) = unsafe { (info.si_pid() != 0, info.si_status()) };
    if !ended {
        return Child::Runs;
    }
    Child::Ended(matches!(info.si_code, libc::CLD_KILLED | libc::CLD_DUMPED).then_some(status))
}
