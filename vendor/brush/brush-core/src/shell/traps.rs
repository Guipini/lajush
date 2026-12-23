//! Trap handling for the shell.

use std::sync::Arc;

use futures::future::BoxFuture;

use crate::{
    ExecutionControlFlow, ExecutionExitCode, ExecutionParameters, ExecutionResult, error,
    signals::{self, Taken},
    sys::signal::Signal,
    traps::TrapSignal,
};

impl<SE: crate::extensions::ShellExtensions> crate::Shell<SE> {
    /// Runs any exit steps for the shell.
    ///
    /// This currently includes running the traps of signals that arrived last, and the `EXIT`
    /// trap handler, if any. If one exits the shell, its exit status becomes the shell's last
    /// exit status.
    pub async fn on_exit(&mut self) -> Result<(), error::Error> {
        let params = self.default_exec_params();
        let status = self
            .run_last_traps(self.last_exit_status.into(), &params)
            .await;
        self.set_last_exit_status(status.into());
        Ok(())
    }

    /// Runs what's left to run when the shell is done with a status: the traps of signals
    /// that arrived last, and its `EXIT` trap. Returns the status the shell ends with.
    ///
    /// # Arguments
    ///
    /// * `exit_code` - The status the shell is done with.
    /// * `params` - Execution parameters to use for the handlers.
    pub(crate) fn run_last_traps<'a>(
        &'a mut self,
        mut exit_code: ExecutionExitCode,
        params: &'a ExecutionParameters,
    ) -> BoxFuture<'a, ExecutionExitCode> {
        // Boxed, since a handler may run subshells that come through here in turn.
        Box::pin(async move {
            self.set_last_exit_status(exit_code.into());
            drop(self.signals().take_reports());

            // Only a handler that leaves the shell changes its status.
            if self.signals().has_pending()
                && let Ok(Some(result)) = self.run_pending_traps(params).await
            {
                exit_code = result.exit_code;
                self.set_last_exit_status(exit_code.into());
            }

            let signals = Arc::clone(self.signals());
            let is_killed = signals.ended_by() == Some(TrapSignal::Signal(Signal::SIGKILL));
            if !is_killed && self.traps.handles(TrapSignal::Exit) {
                // From here on, a signal ends the shell for good.
                signals.set_handler(TrapSignal::Exit, None);
                let result = signals
                    .run(self.invoke_trap_handler(TrapSignal::Exit, params))
                    .await;
                if let Ok(result) = result
                    && result.is_exit()
                {
                    exit_code = result.exit_code;
                }
                while signals.take(false).is_some() {}
            }

            // A shell that a signal ended has the status that says so, whatever its traps did.
            signals
                .ended_by()
                .map_or(exit_code, |signal| signals::status_of(signal).into())
        })
    }

    /// Runs the traps of the signals that have arrived. Returns how the shell goes on, where
    /// that's not with its next command: a handler left the shell, function or loop, or a
    /// signal without a handler ends the shell. Says first which signals ended which jobs.
    ///
    /// # Arguments
    ///
    /// * `params` - Execution parameters to use for the handlers.
    pub fn run_pending_traps<'a>(
        &'a mut self,
        params: &'a ExecutionParameters,
    ) -> BoxFuture<'a, Result<Option<ExecutionResult>, error::Error>> {
        Box::pin(async move {
            use std::io::Write as _;
            const CHLD: TrapSignal = TrapSignal::Signal(Signal::SIGCHLD);

            for line in self.signals().take_reports() {
                if let Some(mut stderr) = params.try_stderr(self) {
                    let _ = writeln!(stderr, "{line}");
                }
            }

            // The end of what the handler for children runs doesn't have it run once more, there
            // or right after: bash gets to it when the next child ends.
            let mut leaves_children = self.call_stack().is_trap_signal_active(CHLD);
            while let Some(taken) = self.signals().take(leaves_children) {
                match taken {
                    Taken::Ends(signal) => return Ok(Some(signals::ended(signal))),
                    Taken::Runs(signal, times) => {
                        leaves_children |= signal == CHLD;
                        for _ in 0..times {
                            let result = self.invoke_trap_handler(signal, params).await?;
                            if !result.is_normal_flow() {
                                return Ok(Some(result));
                            }
                        }
                    }
                }
            }
            Ok(None)
        })
    }

    /// See [`crate::signals::Signals::child_ended`].
    pub(crate) fn note_child_ended(&self) {
        self.signals().child_ended();
    }

    /// Notes the command the shell is about to run, for `$BASH_COMMAND`. The `DEBUG` trap
    /// comes next: see [`Self::run_debug_trap`].
    ///
    /// # Arguments
    ///
    /// * `command` - The command.
    pub(crate) fn note_command(&mut self, command: impl std::fmt::Display) {
        use std::fmt::Write as _;

        // In a trap, it stays the command that the trap came after.
        if !self.call_stack.is_in_trap_handler() {
            self.command_text.clear();
            let _ = write!(self.command_text, "{command}");
        }
    }

    /// Runs the `DEBUG` trap, if any, before a command. Returns the result to go on with in
    /// place of the command's, where the command isn't to run: the handler left the shell,
    /// function or loop, or failed with the option `extdebug` on.
    ///
    /// # Arguments
    ///
    /// * `params` - Execution parameters to use for the handler.
    pub(crate) async fn run_debug_trap(
        &mut self,
        params: &ExecutionParameters,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        /// The status that has the function the command is in return.
        const RETURNS: u8 = 2;

        if !self.traps.handles(TrapSignal::Debug) {
            return Ok(None);
        }
        let result = Box::pin(self.invoke_trap_handler(TrapSignal::Debug, params)).await?;
        if !result.is_normal_flow() {
            return Ok(Some(result));
        }
        if !self.options.enable_debugger || result.is_success() {
            return Ok(None);
        }

        let status = u8::from(result.exit_code);
        if status != RETURNS || !(self.in_function() || self.in_sourced_script()) {
            return Ok(Some(ExecutionResult::success()));
        }
        let mut result = ExecutionResult::new(status);
        result.next_control_flow = ExecutionControlFlow::ReturnFromFunctionOrScript;
        Ok(Some(result))
    }

    /// Runs the `RETURN` trap, if any, at the end of a function or sourced script. Returns the
    /// result of that function or script, which the handler replaces if it exits the shell or
    /// returns a status of its own.
    ///
    /// # Arguments
    ///
    /// * `result` - The result of the function or script.
    /// * `params` - Execution parameters to use for the handler.
    pub(crate) async fn run_return_trap(
        &mut self,
        result: ExecutionResult,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        if result.is_exit() || !self.traps.handles(TrapSignal::Return) {
            return Ok(result);
        }

        // The handler sees the status before the `return`, as in bash.
        let status = self.last_exit_status;
        if matches!(
            result.next_control_flow,
            ExecutionControlFlow::ReturnFromFunctionOrScript
        ) {
            self.last_exit_status = self.status_before_return;
        }
        let trap_result = self.invoke_trap_handler(TrapSignal::Return, params).await;
        self.last_exit_status = status;

        let trap_result = trap_result?;
        Ok(if trap_result.is_return_or_exit() {
            trap_result
        } else {
            result
        })
    }

    /// Invokes the handler registered for `signal`, if any.
    ///
    /// * **Per-signal recursion guard** — each trap guards against its own self-recursion, but
    ///   different traps *can* fire from within each other's handlers (matching bash semantics).
    ///
    /// * **Inheritance** — a function or subshell that doesn't inherit a trap doesn't have it
    ///   registered; see [`crate::traps::TrapHandlerConfig`].
    ///
    /// * **`$?` preservation** — `last_exit_status` is saved before and restored after the handler
    ///   runs so the trap does not clobber the status that triggered it.
    ///
    /// # Arguments
    ///
    /// * `signal`: Signal to run handler for.
    ///
    /// * `params`: Execution parameters to use for handler.
    pub(crate) async fn invoke_trap_handler(
        &mut self,
        signal: TrapSignal,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        // Per-trap self-recursion guard: don't re-enter a trap that is
        // already being handled. Different traps *can* fire from each
        // other's handlers (e.g. ERR inside EXIT, EXIT inside ERR), and a
        // signal's trap from its own, where that sends the signal again.
        if !matches!(signal, TrapSignal::Signal(_))
            && self.call_stack().is_trap_signal_active(signal)
        {
            return Ok(ExecutionResult::success());
        }

        // Don't fire traps that have been explicitly suppressed (e.g. DEBUG
        // during programmable completion).
        if self.call_stack().is_trap_delivery_suppressed() {
            return Ok(ExecutionResult::success());
        }

        // A handler without a command ignores its signal.
        let Some(handler) = self
            .traps
            .get_handler(signal)
            .filter(|handler| !handler.command.is_empty())
            .cloned()
        else {
            return Ok(ExecutionResult::success());
        };

        let mut params = params.clone();
        params.stay_in_process_group();

        // A handler that doesn't parse says so, and changes nothing.
        if let Err(error) = self.parse_string(handler.command.as_str()) {
            let error = error::ErrorKind::ParseError(error, handler.source_info.clone()).into();
            let _ = self.display_error(&mut params.stderr(self), &error);
            return Ok(ExecutionResult::success());
        }

        // The guard leaves the handler, restoring `$?`, once this finishes -- or is cancelled.
        self.enter_trap_handler(signal, Some(&handler))
            .run_string(&handler.command, &handler.source_info, &params)
            .await
    }
}
