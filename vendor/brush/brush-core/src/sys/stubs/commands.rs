//! Command execution utilities.

use std::ffi::OsStr;

use crate::{ShellFd, error, openfiles};

/// Extension trait for Unix-like command extensions.
pub trait CommandExt {
    /// Sets the zeroth argument (argv[0]) of the command.
    ///
    /// # Arguments
    ///
    /// * `arg` - The argument to set as argv[0].
    fn arg0<S>(&mut self, arg: S) -> &mut Self
    where
        S: AsRef<OsStr>;

    /// Sets the process group ID of the command.
    ///
    /// # Arguments
    ///
    /// * `pgroup` - The process group ID to set.
    fn process_group(&mut self, pgroup: i32) -> &mut Self;
}

impl CommandExt for std::process::Command {
    fn arg0<S>(&mut self, _arg: S) -> &mut Self
    where
        S: AsRef<OsStr>,
    {
        // NOTE: no-op.
        self
    }

    fn process_group(&mut self, _pgroup: i32) -> &mut Self {
        // NOTE: no-op.
        self
    }
}

/// Extension trait for Unix-like exit status extensions.
pub trait ExitStatusExt {
    /// Returns the signal that terminated the process, if any.
    fn signal(&self) -> Option<i32>;
}

impl ExitStatusExt for std::process::ExitStatus {
    fn signal(&self) -> Option<i32> {
        None
    }
}

/// Extension trait for the signals commands start with ignored.
pub(crate) trait CommandSignalsExt {
    /// Arranges for the command to start with the given signals ignored; this platform has
    /// none.
    fn ignore_signals(&mut self, signals: Vec<i32>);
}

impl CommandSignalsExt for std::process::Command {
    fn ignore_signals(&mut self, _signals: Vec<i32>) {}
}

/// Extension trait for the limits commands start with.
pub(crate) trait CommandLimitsExt {
    /// Arranges for the command to start with the given limits on resources; this platform has
    /// none.
    fn limit(&mut self, resources: Vec<(i32, crate::limits::Limit)>);
}

impl CommandLimitsExt for std::process::Command {
    fn limit(&mut self, _resources: Vec<(i32, crate::limits::Limit)>) {}
}

/// Extension trait for the standard streams commands start without.
pub(crate) trait CommandClosedStreamsExt {
    /// Arranges for the command to start with the given descriptors closed; on this platform
    /// they're the null device.
    fn close_streams(&mut self, fds: Vec<ShellFd>);
}

impl CommandClosedStreamsExt for std::process::Command {
    fn close_streams(&mut self, _fds: Vec<ShellFd>) {}
}

/// Whether the system starts what a script's `#!` line names.
pub(crate) const RUNS_INTERPRETER_LINES: bool = false;

/// Returns whether the system refused to start a file because it's no program.
pub(crate) fn is_no_program(error: &std::io::Error) -> bool {
    /// Windows' `ERROR_BAD_EXE_FORMAT`.
    const BAD_EXE_FORMAT: i32 = 193;

    cfg!(windows) && error.raw_os_error() == Some(BAD_EXE_FORMAT)
}

/// Replaces the current process with `command`; not supported on this platform.
pub(crate) fn exec(_command: std::process::Command) -> std::io::Error {
    std::io::ErrorKind::Unsupported.into()
}

/// Returns the standard stream for a process to have `file` as.
pub(crate) fn stdio_for(file: openfiles::OpenFile) -> std::io::Result<std::process::Stdio> {
    use std::process::Stdio;

    match file {
        // The shell's own output streams go to whichever stream the process has them as;
        // e.g., the shell's stderr as the process's stdout, for `>&2`.
        // TODO(redirection): the shell's stdin as an output stream (e.g., `>&0`) is
        // inherited from the stream it replaces instead.
        openfiles::OpenFile::Stdin(_) => Ok(Stdio::inherit()),
        openfiles::OpenFile::Stdout(s) => Ok(s.into()),
        openfiles::OpenFile::Stderr(s) => Ok(s.into()),
        openfiles::OpenFile::File(f) => Ok(f.try_clone()?.into()),
        openfiles::OpenFile::PipeReader(r) => Ok(r.try_clone()?.into()),
        openfiles::OpenFile::PipeWriter(w) => Ok(w.try_clone()?.into()),
        // A custom stream has no handle to give a process.
        openfiles::OpenFile::Stream(_) => Ok(Stdio::null()),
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
        _open_files: impl Iterator<Item = (ShellFd, openfiles::OpenFile)>,
    ) -> Result<(), error::Error> {
        // A child process here gets only its standard streams; there is no way
        // to hand it more. The shell keeps its other descriptors, and the
        // child starts without them, as a Windows program run from bash on
        // Windows does.
        Ok(())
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
        // NOTE: This is a no-op.
    }

    fn lead_session(&mut self) {
        // NOTE: This is a no-op.
    }
}
