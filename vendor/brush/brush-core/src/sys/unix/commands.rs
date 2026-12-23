//! Command execution utilities.

pub use std::os::unix::process::CommandExt;
pub use std::os::unix::process::ExitStatusExt;

use command_fds::{CommandFdExt, FdMapping};

use crate::ShellFd;
use crate::error;
use crate::limits::Limit;
use crate::openfiles;
use crate::sys;

/// Whether the system starts what a script's `#!` line names.
pub(crate) const RUNS_INTERPRETER_LINES: bool = true;

/// Returns whether the system refused to start a file because it's no program.
pub(crate) fn is_no_program(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ENOEXEC)
}

/// Replaces the current process with `command`. Returns only if that fails, with
/// the reason why.
pub(crate) fn exec(mut command: std::process::Command) -> std::io::Error {
    CommandExt::exec(&mut command)
}

/// Returns the standard stream for a process to have `file` as: the shell's own
/// output streams as they are, and any other file as a duplicate of its descriptor,
/// so that the shell's stdin can be an output stream of the process's (e.g., for
/// `>&0`), and a custom stream the process's too.
pub(crate) fn stdio_for(file: openfiles::OpenFile) -> std::io::Result<std::process::Stdio> {
    match file {
        openfiles::OpenFile::Stdout(s) => Ok(s.into()),
        openfiles::OpenFile::Stderr(s) => Ok(s.into()),
        file => Ok(file
            .try_clone_to_owned()
            .map_err(std::io::Error::other)?
            .into()),
    }
}

/// Extension trait for injecting file descriptors into commands.
pub trait CommandFdInjectionExt {
    /// Injects the given open files as file descriptors into the command.
    ///
    /// # Arguments
    ///
    /// * `open_files` - A mapping of child file descriptors to open files.
    fn inject_fds(
        &mut self,
        open_files: impl Iterator<Item = (ShellFd, openfiles::OpenFile)>,
    ) -> Result<(), error::Error>;
}

impl CommandFdInjectionExt for std::process::Command {
    fn inject_fds(
        &mut self,
        open_files: impl Iterator<Item = (ShellFd, openfiles::OpenFile)>,
    ) -> Result<(), error::Error> {
        let fd_mappings: Vec<FdMapping> = open_files
            .map(|(child_fd, open_file)| -> Result<FdMapping, error::Error> {
                let parent_fd = open_file.try_clone_to_owned()?;
                Ok(FdMapping {
                    child_fd,
                    parent_fd,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Mapping descriptors takes a `pre_exec` hook, even for none, and with a
        // hook the process starts through `fork` instead of `posix_spawn`.
        if fd_mappings.is_empty() {
            return Ok(());
        }

        self.fd_mappings(fd_mappings)
            .map_err(|_e| error::ErrorKind::ChildCreationFailure)?;

        Ok(())
    }
}

/// Extension trait for the signals commands start with ignored.
pub(crate) trait CommandSignalsExt {
    /// Arranges for the command to start with the given signals ignored.
    fn ignore_signals(&mut self, signals: Vec<i32>);
}

impl CommandSignalsExt for std::process::Command {
    fn ignore_signals(&mut self, signals: Vec<i32>) {
        // With a `pre_exec` hook the process starts through `fork` instead of `posix_spawn`.
        if signals.is_empty() {
            return;
        }

        let ignore = move || {
            for signal in &signals {
                // SAFETY:
                // It may be called between `fork` and `exec`, and takes plain numbers.
                unsafe { libc::signal(*signal, libc::SIG_IGN) };
            }
            Ok(())
        };
        // SAFETY:
        // The hook does nothing but what may be done between `fork` and `exec`.
        unsafe { self.pre_exec(ignore) };
    }
}

/// Extension trait for the limits commands start with.
pub(crate) trait CommandLimitsExt {
    /// Arranges for the command to start with the given limits on resources.
    fn limit(&mut self, resources: Vec<(i32, Limit)>);
}

impl CommandLimitsExt for std::process::Command {
    fn limit(&mut self, resources: Vec<(i32, Limit)>) {
        // With a `pre_exec` hook the process starts through `fork` instead of `posix_spawn`.
        if resources.is_empty() {
            return;
        }

        let limit = move || {
            resources
                .iter()
                .try_for_each(|(resource, limit)| sys::limits::set_process_limit(*resource, *limit))
        };
        // SAFETY:
        // The hook does nothing but what may be done between `fork` and `exec`.
        unsafe { self.pre_exec(limit) };
    }
}

/// Extension trait for the standard streams commands start without.
pub(crate) trait CommandClosedStreamsExt {
    /// Arranges for the command to start with the given descriptors closed.
    fn close_streams(&mut self, fds: Vec<ShellFd>);
}

impl CommandClosedStreamsExt for std::process::Command {
    fn close_streams(&mut self, fds: Vec<ShellFd>) {
        // With a `pre_exec` hook the process starts through `fork` instead of `posix_spawn`.
        if fds.is_empty() {
            return;
        }

        let close = move || {
            for fd in &fds {
                // SAFETY:
                // It may be called between `fork` and `exec`, where nothing of this process
                // uses its standard streams.
                unsafe { libc::close(*fd) };
            }
            Ok(())
        };
        // SAFETY:
        // The hook does nothing but what may be done between `fork` and `exec`.
        unsafe { self.pre_exec(close) };
    }
}

/// Extension trait for arranging for commands to take the foreground.
pub trait CommandFgControlExt {
    /// Arranges for the command to take the foreground when it is executed.
    fn take_foreground(&mut self);
    /// Arranges for the command to become a session leader when it is executed.
    fn lead_session(&mut self);
}

impl CommandFgControlExt for std::process::Command {
    fn take_foreground(&mut self) {
        // SAFETY:
        // This arranges for a provided function to run in the context of
        // the forked process before it exec's the target command. In general,
        // rust can't guarantee safety of code running in such a context.
        unsafe {
            self.pre_exec(pre_exec_take_foreground);
        }
    }

    fn lead_session(&mut self) {
        // SAFETY:
        // This arranges for a provided function to run in the context of
        // the forked process before it exec's the target command. In general,
        // rust can't guarantee safety of code running in such a context.
        unsafe {
            self.pre_exec(pre_exec_lead_session);
        }
    }
}

fn pre_exec_take_foreground() -> Result<(), std::io::Error> {
    use crate::sys;

    sys::terminal::move_self_to_foreground()?;
    Ok(())
}

fn pre_exec_lead_session() -> Result<(), std::io::Error> {
    if let Err(e) = nix::unistd::setsid() {
        return Err(std::io::Error::other(format!(
            "failed to become session leader: {e}"
        )));
    }

    #[cfg(not(target_os = "macos"))]
    let control = libc::TIOCSCTTY;
    #[cfg(target_os = "macos")]
    let control: u64 = libc::TIOCSCTTY.into();

    // SAFETY:
    // This is calling a libc function to set the controlling terminal.
    let result = unsafe { libc::ioctl(0, control, 0) };
    if result != 0 {
        return Err(std::io::Error::other("failed to set controlling terminal"));
    }

    Ok(())
}
