//! I/O support for shell instances.

use std::io::Write;

use crate::{error, extensions, ioutils, openfiles::OpenFile};

impl<SE: extensions::ShellExtensions> crate::Shell<SE> {
    /// Returns a value that can be used to write to the shell's currently configured
    /// standard output stream using `write!` et al.
    pub fn stdout(&self) -> impl std::io::Write + 'static {
        self.open_files.try_stdout().cloned().unwrap_or_else(|| {
            ioutils::FailingReaderWriter::new("standard output not available").into()
        })
    }

    /// Returns a value that can be used to write to the shell's currently configured
    /// standard error stream using `write!` et al.
    pub fn stderr(&self) -> impl std::io::Write + 'static {
        self.open_files.try_stderr().cloned().unwrap_or_else(|| {
            ioutils::FailingReaderWriter::new("standard error not available").into()
        })
    }

    /// Outputs `set -x` style trace output for a command. Intentionally does not return
    /// a result or error to avoid risk that a caller treats an error as fatal. Tracing
    /// failure should generally always be ignored to avoid interfering with execution
    /// flows.
    ///
    /// # Arguments
    ///
    /// * `command` - The command to trace.
    pub(crate) async fn trace_command<S: AsRef<str>>(
        &mut self,
        params: &crate::interp::ExecutionParameters,
        command: S,
    ) {
        // Expand the PS4 prompt variable to get our prefix; any error it reports goes to the
        // command's stderr, as in bash.
        let mut prefix = self
            .as_mut()
            .expand_prompt_var("PS4", "", params)
            .await
            .unwrap_or_default();

        // Add additional depth-based prefixes using the first character of PS4.
        let additional_depth = self.call_stack.script_source_depth() + self.depth;
        if let Some(c) = prefix.chars().next() {
            for _ in 0..additional_depth {
                prefix.insert(0, c);
            }
        }

        // Resolve which file descriptor to use for tracing. We default to stderr,
        // but if BASH_XTRACEFD is set and refers to a valid file descriptor, use that instead.
        let trace_file = if let Some((_, xtracefd_var)) = self.env.get("BASH_XTRACEFD")
            && let Ok(fd) = xtracefd_var
                .value()
                .to_cow_str(self)
                .parse::<super::ShellFd>()
            && let Some(file) = self.open_files.try_fd(fd)
        {
            Some(file.clone())
        } else {
            params.try_stderr(self)
        };

        // If we have a valid trace file, write to it.
        if let Some(mut trace_file) = trace_file {
            let _ = writeln!(trace_file, "{prefix}{}", command.as_ref());
        }
    }

    /// Displays the given error to the user, using the shell's error display mechanisms, unless
    /// it has been shown before.
    ///
    /// # Arguments
    ///
    /// * `file_table` - The open file table to use for any file descriptor references.
    /// * `err` - The error to display.
    pub fn display_error(
        &self,
        file: &mut impl std::io::Write,
        err: &error::Error,
    ) -> Result<(), error::Error> {
        use crate::extensions::ErrorFormatter as _;
        if err.is_reported() {
            return Ok(());
        }
        let str = self.error_formatter.format_error(err, self);
        write!(file, "{str}")?;

        Ok(())
    }

    /// Reports an error where the standard error goes, if anywhere.
    pub(crate) fn report_error(&self, file: Option<OpenFile>, err: &error::Error) {
        if let Some(mut file) = file {
            let _ = self.display_error(&mut file, err);
        }
    }

    /// Reports the error that ends a command where that command sent its errors, and returns it
    /// as reported.
    ///
    /// # Arguments
    ///
    /// * `params` - The command's parameters.
    /// * `err` - The error.
    pub(crate) fn reported_to(
        &self,
        params: &crate::ExecutionParameters,
        err: error::Error,
    ) -> error::Error {
        self.report_error(params.try_stderr(self), &err);
        err.reported()
    }

    /// Leaves the loops the parent of a new subshell is in: `break` and `continue` in it can't
    /// reach them. A command substitution still takes a `break` meant for them, and ends.
    pub(crate) const fn leave_loops(&mut self) {
        self.loop_depth = 0;
    }

    /// Ends a subshell (a `( … )` command, or a pipeline stage that runs in a
    /// shell of its own) with its body's result, returning what leaves it:
    /// its exit status, and nothing else. An error is reported on the
    /// subshell's standard error, if it's open, and its exit code is the
    /// status. The result also says which signal ended the subshell, if one did.
    /// Whatever else the result would do to a shell (exit it, return
    /// from a function, break a loop) ends the subshell alone.
    ///
    /// The subshell's own `EXIT` trap runs first, with the traps of signals that arrived and
    /// haven't run yet, and may change the status.
    ///
    /// # Arguments
    ///
    /// * `result` - The result of the subshell's body.
    /// * `params` - Execution parameters of the subshell.
    pub(crate) async fn end_subshell(
        &mut self,
        result: Result<crate::ExecutionResult, error::Error>,
        params: &crate::ExecutionParameters,
    ) -> crate::ExecutionResult {
        let mut ended_by = None;
        let mut exit_code = match result {
            Ok(result) => {
                ended_by = result.ended_by;
                result.exit_code
            }
            Err(error) => {
                if let Some(mut stderr) = params.try_stderr(self) {
                    let _ = self.display_error(&mut stderr, &error);
                }
                crate::ExecutionExitCode::from(&error)
            }
        };
        if self.signals().has_pending() || self.traps.handles(crate::traps::TrapSignal::Exit) {
            exit_code = self.run_last_traps(exit_code, params).await;
        }
        if let Some(signal) = self.signals().ended_by() {
            ended_by = i32::try_from(signal).ok();
        }
        crate::ExecutionResult {
            ended_by,
            ..crate::ExecutionResult::from(exit_code)
        }
    }
}
