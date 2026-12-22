//! The system's own programs, which a built-in of the same name leaves a command line to on Linux: see `docs/file-tools.md`.
//! Windows has other programs under these names (`tar`, `sort`, `find`), so there the built-in always answers.

use std::path::PathBuf;

use brush_core::ExecutionResult;
use brush_core::commands::{self, CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;

/// The program `PATH` names for the running command, if there is one.
/// @param context: the running command.
pub(crate) fn program<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>) -> Option<PathBuf> {
    if cfg!(windows) {
        return None;
    }
    context.shell.find_first_executable_in_path(&context.command_name)
}

/// Runs `program` in place of the built-in `context` is for; returns its status.
/// @param context: the built-in's execution context; @param program: what [`program`] found; @param args: what follows the name.
pub(crate) async fn run<SE: ShellExtensions>(
    context: ExecutionContext<'_, SE>,
    program: PathBuf,
    args: Vec<CommandArg>,
) -> Result<ExecutionResult, brush_core::Error> {
    let name = context.command_name.clone();
    let mut words = vec![CommandArg::String(String::new())];
    words.extend(args);
    let mut command = commands::SimpleCommand::new(
        commands::ShellForCommand::ParentShell(context.shell),
        context.params,
        program.to_string_lossy().into_owned(),
        words,
    );
    command.use_functions = false;
    command.argv0 = Some(name);
    Ok(command.execute().await?.wait().await?.into())
}

/// Whether this process may use a file, or what it links to, in one way.
/// @param path: the file. @param how: `R_OK`, `W_OK` or `X_OK`.
#[cfg(unix)]
pub(crate) fn may(path: &std::path::Path, how: libc::c_int) -> bool {
    let path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()));
    // SAFETY: a NUL-terminated path; the call only reads it.
    path.is_ok_and(|path| unsafe { libc::access(path.as_ptr(), how) } == 0)
}

/// Whether this process may write to a file.
/// @param path: the file.
pub(crate) fn may_write(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    return may(path, libc::W_OK);
    #[cfg(windows)]
    return std::fs::metadata(path).is_ok_and(|m| !m.permissions().readonly());
}
