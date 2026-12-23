//! Call stack management for the shell.

use crate::{callstack, env, error, functions, namedoptions, options, trace_categories, traps};

impl<SE: crate::extensions::ShellExtensions> crate::Shell<SE> {
    /// Returns whether or not the shell is actively executing in a sourced script.
    pub fn in_sourced_script(&self) -> bool {
        self.call_stack.in_sourced_script()
    }

    /// Returns whether or not the shell is actively executing in a shell function.
    pub fn in_function(&self) -> bool {
        self.call_stack.in_function()
    }

    /// Updates the shell's internal tracking state to reflect that a new interactive
    /// session is being started.
    pub fn start_interactive_session(&mut self) -> Result<(), error::Error> {
        self.call_stack.push_interactive_session();
        Ok(())
    }

    /// Updates the shell's internal tracking state to reflect that the current
    /// interactive session is ending.
    pub fn end_interactive_session(&mut self) -> Result<(), error::Error> {
        if self
            .call_stack
            .current_frame()
            .is_none_or(|frame| !frame.frame_type.is_interactive_session())
        {
            return Err(error::ErrorKind::NotInInteractiveSession.into());
        }

        self.call_stack.pop();

        Ok(())
    }

    /// Updates the shell's internal tracking state to reflect that command
    /// string mode is being started.
    pub fn start_command_string_mode(&mut self) {
        self.options.command_string_mode = true;
        self.call_stack.push_command_string();
    }

    /// Returns whether the shell runs what it was given with `-c`, and isn't a subshell.
    pub(crate) fn runs_command_string(&self) -> bool {
        let is_command_string =
            |frame: &crate::callstack::Frame| frame.frame_type.is_command_string();
        !self.is_subshell() && self.call_stack.iter().any(is_command_string)
    }

    /// Updates the shell's internal tracking state to reflect that command
    /// string mode is ending.
    pub fn end_command_string_mode(&mut self) -> Result<(), error::Error> {
        if self
            .call_stack
            .current_frame()
            .is_none_or(|frame| !frame.frame_type.is_command_string())
        {
            return Err(error::ErrorKind::NotExecutingCommandString.into());
        }

        self.call_stack.pop();

        Ok(())
    }

    /// Enters a trap handler for `signal` on the shell, until the returned guard is dropped.
    /// Leaving it restores `$?` and `PIPESTATUS`, so the handler doesn't change the status that triggered it.
    pub(crate) fn enter_trap_handler(
        &mut self,
        signal: crate::traps::TrapSignal,
        handler: Option<&crate::traps::TrapHandler>,
    ) -> ShellGuard<'_, SE> {
        let last_exit_status = self.last_exit_status;
        let status_before_trap = self.status_before_trap;
        let pipeline_statuses = self.last_pipeline_statuses.clone();
        if !matches!(signal, traps::TrapSignal::Debug) {
            self.status_before_trap = Some(last_exit_status);
        }
        self.call_stack.push_trap_handler(signal, handler);
        let frames = self.call_stack.depth();
        ShellGuard::new(
            self,
            Leave::TrapHandler {
                frames,
                last_exit_status,
                status_before_trap,
                pipeline_statuses,
            },
        )
    }

    /// Enters a script on the shell, until the returned guard is dropped.
    pub(crate) fn enter_script(
        &mut self,
        call_type: callstack::ScriptCallType,
        source_info: &crate::SourceInfo,
        args: impl IntoIterator<Item = String>,
    ) -> ShellGuard<'_, SE> {
        // A sourced script doesn't run the `DEBUG` trap for its commands, unless that's traced.
        let suspended = match call_type {
            callstack::ScriptCallType::Source => self
                .traps
                .suspend(&[traps::TrapSignal::Debug], &self.options),
            callstack::ScriptCallType::Run => vec![],
        };
        self.call_stack.push_script(call_type, source_info, args);
        let frames = self.call_stack.depth();
        ShellGuard::new(self, Leave::Script { frames, suspended })
    }

    /// Enters a text of commands that starts where the shell is now, for the lines of its commands,
    /// until the returned guard is dropped.
    pub(crate) fn enter_text(&mut self) -> ShellGuard<'_, SE> {
        let outer = self.call_stack.enter_text();
        ShellGuard::new(self, Leave::Text(outer))
    }

    /// Enters a loop on the shell, which `break` and `continue` then reach, until the returned
    /// guard is dropped.
    pub(crate) const fn enter_loop(&mut self) -> ShellGuard<'_, SE> {
        let depth = self.loop_depth;
        self.loop_depth += 1;
        ShellGuard::new(self, Leave::Loop { depth })
    }

    /// Enters a call to the shell function `name` on the shell, with its own scope for local
    /// variables, until the returned guard is dropped.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the function being entered.
    /// * `function` - The function being entered.
    /// * `args` - The arguments being passed to the function.
    pub(crate) fn enter_function(
        &mut self,
        name: &str,
        function: &functions::Registration,
        args: impl IntoIterator<Item = String>,
    ) -> Result<ShellGuard<'_, SE>, error::Error> {
        if let Some(max_call_depth) = self.options.max_function_call_depth
            && self.call_stack.function_call_depth() >= max_call_depth
        {
            return Err(error::ErrorKind::MaxFunctionCallDepthExceeded.into());
        }

        if tracing::enabled!(target: trace_categories::FUNCTIONS, tracing::Level::DEBUG) {
            let depth = self.call_stack.function_call_depth();
            let prefix = repeated_char_str(' ', depth);
            tracing::debug!(target: trace_categories::FUNCTIONS, "Entering func [depth={depth}]: {prefix}{name}");
        }

        let inherited: &[_] = if function.is_traced() {
            &[traps::TrapSignal::Err]
        } else {
            &[
                traps::TrapSignal::Debug,
                traps::TrapSignal::Err,
                traps::TrapSignal::Return,
            ]
        };
        let suspended = self.traps.suspend(inherited, &self.options);
        self.call_stack.push_function(name, function, args);
        self.env.push_scope(env::EnvironmentScope::Local);
        let leave = Leave::Function {
            frames: self.call_stack.depth(),
            scopes: self.env.scope_depth(),
            loop_depth: std::mem::take(&mut self.loop_depth),
            suspended,
        };

        Ok(ShellGuard::new(self, leave))
    }

    /// Has the options `set` changes be those of now again once the current function ends.
    pub fn make_options_local(&mut self) {
        let options = self.options.clone();
        if let Some(frame) = self.call_stack.current_function_mut() {
            frame.outer_options.get_or_insert_with(|| Box::new(options));
        }
    }

    /// Enters a new variable scope on the shell, until the returned guard is dropped.
    pub(crate) fn enter_scope(&mut self, scope: env::EnvironmentScope) -> ShellGuard<'_, SE> {
        self.env.push_scope(scope);
        let scopes = self.env.scope_depth();
        ShellGuard::new(self, Leave::Scope { scopes, scope })
    }

    /// Blocks the delivery of traps until the returned guard is dropped. Blocks nest: traps
    /// are delivered again only once every block is dropped.
    pub(crate) const fn block_trap_delivery(&mut self) -> ShellGuard<'_, SE> {
        self.call_stack.acquire_trap_delivery_block();
        ShellGuard::new(self, Leave::TrapBlock)
    }

    /// Returns the *current* positional arguments for the shell ($1 and beyond).
    /// Influenced by the current call stack.
    pub fn current_shell_args(&self) -> &[String] {
        let frame = self.call_stack.parameters();
        frame.map_or(&self.args, |frame| &frame.args)
    }

    /// Returns a mutable reference to *current* positional parameters for the shell
    /// ($1 and beyond).
    pub fn current_shell_args_mut(&mut self) -> &mut Vec<String> {
        let frame = self.call_stack.parameters_mut();
        frame.map_or(&mut self.args, |frame| &mut frame.args)
    }

    /// Sets the *current* positional parameters, as `set` does. What a sourced script sets that
    /// has some of its own stays set after it, unless it's a function that reads it.
    ///
    /// # Arguments
    ///
    /// * `args` - The parameters.
    pub fn set_current_shell_args(&mut self, args: Vec<String>) {
        let is_in_function = self.call_stack.in_function();
        if let Some(frame) = self.call_stack.parameters_mut()
            && !is_in_function
        {
            frame.parameters = callstack::Parameters::OwnAndOuter;
        }
        *self.current_shell_args_mut() = args;
    }
}

fn repeated_char_str(c: char, count: usize) -> String {
    (0..count).map(|_| c).collect()
}

/// Guards something entered on a shell -- a function call, a script, a trap handler, a
/// variable scope, or a block on trap delivery -- and leaves it when dropped: when
/// whatever runs in it returns, fails, or is cancelled (its future dropped, as when the
/// user hits Ctrl-C during completion).
///
/// It dereferences to the shell, for running whatever's entered.
pub(crate) struct ShellGuard<'a, SE: crate::extensions::ShellExtensions> {
    shell: &'a mut crate::Shell<SE>,
    leave: Leave,
}

/// What a [`ShellGuard`] leaves when it's dropped, with how deep the call stack (`frames`)
/// and variable scopes (`scopes`) were once it was entered.
#[derive(Debug)]
enum Leave {
    Function {
        frames: usize,
        scopes: usize,
        loop_depth: usize,
        /// The traps the function doesn't inherit.
        suspended: Vec<(traps::TrapSignal, traps::TrapHandler)>,
    },
    Script {
        frames: usize,
        /// The traps the script doesn't inherit.
        suspended: Vec<(traps::TrapSignal, traps::TrapHandler)>,
    },
    Loop {
        depth: usize,
    },
    TrapHandler {
        frames: usize,
        last_exit_status: u8,
        status_before_trap: Option<u8>,
        pipeline_statuses: Vec<u8>,
    },
    Scope {
        scopes: usize,
        scope: env::EnvironmentScope,
    },
    TrapBlock,
    Text(Option<callstack::OuterText>),
    /// It has been left.
    Nothing,
}

impl<'a, SE: crate::extensions::ShellExtensions> ShellGuard<'a, SE> {
    const fn new(shell: &'a mut crate::Shell<SE>, leave: Leave) -> Self {
        Self { shell, leave }
    }
}

impl<SE: crate::extensions::ShellExtensions> std::ops::Deref for ShellGuard<'_, SE> {
    type Target = crate::Shell<SE>;

    fn deref(&self) -> &Self::Target {
        self.shell
    }
}

impl<SE: crate::extensions::ShellExtensions> std::ops::DerefMut for ShellGuard<'_, SE> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.shell
    }
}

impl<SE: crate::extensions::ShellExtensions> ShellGuard<'_, SE> {
    /// Returns whether this guard's frame is on top of the call stack, `depth` frames deep.
    fn frame_on_top(&self, depth: usize, is_expected: fn(&callstack::FrameType) -> bool) -> bool {
        let stack = &self.shell.call_stack;
        stack.depth() == depth
            && stack
                .current_frame()
                .is_some_and(|frame| is_expected(&frame.frame_type))
    }

    /// Pops this guard's frame if it's on top, `depth` frames deep; returns whether it was.
    fn pop_frame(&mut self, depth: usize, is_expected: fn(&callstack::FrameType) -> bool) -> bool {
        let on_top = self.frame_on_top(depth, is_expected);
        if on_top {
            self.shell.call_stack.pop();
        }
        on_top
    }

    /// Pops this guard's variable scope if it's on top, `depth` scopes deep; returns whether
    /// it was.
    fn pop_scope(&mut self, depth: usize, scope_type: env::EnvironmentScope) -> bool {
        self.shell.env.scope_depth() == depth && self.shell.env.pop_scope(scope_type).is_ok()
    }

    /// Has the options `set` changes be those given again.
    fn restore_options(&mut self, outer: &options::RuntimeOptions) {
        for option in namedoptions::options(namedoptions::ShellOptionKind::SetO).iter() {
            let value = option.definition.get(outer);
            option.definition.set(&mut self.shell.options, value);
        }
    }

    /// Reports that what ran in this guard didn't leave everything it entered.
    fn report_imbalance(&self) {
        tracing::error!(
            "shell state out of balance: call stack {} deep, {} variable scopes",
            self.shell.call_stack.depth(),
            self.shell.env.scope_depth()
        );
    }
}

impl<SE: crate::extensions::ShellExtensions> Drop for ShellGuard<'_, SE> {
    fn drop(&mut self) {
        // Whatever was entered on top of this has been left already, since its guard
        // borrowed this one; so unless something left the shell out of balance, what this
        // entered is on top. If it isn't, report that and pop nothing, rather than risk
        // popping something else.
        let left = match std::mem::replace(&mut self.leave, Leave::Nothing) {
            Leave::Function {
                frames,
                scopes,
                loop_depth,
                suspended,
            } => {
                self.shell.loop_depth = loop_depth;
                self.shell.traps.restore(suspended);

                // Pop the frame and its scope together, or neither.
                let left = self.frame_on_top(frames, callstack::FrameType::is_function)
                    && self.pop_scope(scopes, env::EnvironmentScope::Local);
                if left
                    && let Some(frame) = self.shell.call_stack.pop()
                    && let callstack::FrameType::Function(call) = frame.frame_type
                {
                    if let Some(outer) = &frame.outer_options {
                        self.restore_options(outer);
                    }
                    if tracing::enabled!(target: trace_categories::FUNCTIONS, tracing::Level::DEBUG)
                    {
                        let depth = self.shell.call_stack.function_call_depth();
                        let prefix = repeated_char_str(' ', depth);
                        tracing::debug!(target: trace_categories::FUNCTIONS, "Exiting func  [depth={depth}]: {prefix}{}", call.function_name);
                    }
                }
                left
            }
            Leave::Script { frames, suspended } => {
                self.shell.traps.restore(suspended);
                let frame = self.shell.call_stack.iter_mut().next();
                let set = frame
                    .filter(|frame| frame.parameters == callstack::Parameters::OwnAndOuter)
                    .map(|frame| std::mem::take(&mut frame.args));
                let left = self.pop_frame(frames, callstack::FrameType::is_script);
                if let Some(args) = set {
                    *self.shell.current_shell_args_mut() = args;
                }
                left
            }
            Leave::Loop { depth } => {
                self.shell.loop_depth = depth;
                true
            }
            Leave::TrapHandler {
                frames,
                last_exit_status,
                status_before_trap,
                pipeline_statuses,
            } => {
                self.shell.last_exit_status = last_exit_status;
                self.shell.last_pipeline_statuses = pipeline_statuses;
                self.shell.status_before_trap = status_before_trap;
                self.pop_frame(frames, callstack::FrameType::is_trap_handler)
            }
            Leave::Scope { scopes, scope } => self.pop_scope(scopes, scope),
            Leave::TrapBlock => {
                let blocked = self.shell.call_stack.is_trap_delivery_suppressed();
                self.shell.call_stack.release_trap_delivery_block();
                blocked
            }
            Leave::Text(outer) => {
                self.shell.call_stack.leave_text(outer);
                true
            }
            Leave::Nothing => true,
        };

        if !left {
            self.report_imbalance();
        }
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
mod tests {
    use super::*;

    /// Guards pop nothing -- not even part of what they entered -- if what ran in them left
    /// the call stack or variable scopes out of balance (as a buggy builtin could).
    #[tokio::test]
    async fn guards_pop_nothing_when_out_of_balance() -> Result<(), error::Error> {
        let mut shell = crate::Shell::builder()
            .profile(crate::ProfileLoadBehavior::Skip)
            .rc(crate::RcLoadBehavior::Skip)
            .build()
            .await?;
        let params = shell.default_exec_params();
        let result = shell
            .run_string("f() { :; }", &crate::SourceInfo::default(), &params)
            .await?;
        assert!(result.is_success());
        let f = shell
            .funcs()
            .get("f")
            .cloned()
            .ok_or_else(|| error::ErrorKind::FunctionNotFound("f".into()))?;
        let frames = shell.call_stack.depth();
        let scopes = shell.env.scope_depth();

        // A function whose scope has another left on top of it.
        let mut function = shell.enter_function("f", &f, std::iter::empty())?;
        function.env_mut().push_scope(env::EnvironmentScope::Local);
        drop(function);
        assert_eq!(shell.call_stack.depth(), frames + 1);
        assert_eq!(shell.env.scope_depth(), scopes + 2);

        // A script whose frame was replaced by another.
        let mut script = shell.enter_script(
            callstack::ScriptCallType::Source,
            &crate::SourceInfo::default(),
            std::iter::empty(),
        );
        script.call_stack.pop();
        script.start_command_string_mode();
        drop(script);
        assert_eq!(shell.call_stack.depth(), frames + 2);

        Ok(())
    }
}
