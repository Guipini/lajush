//! Execution support for shell.

use std::io::Write as _;
use std::path::Path;

use crate::{
    ExecutionControlFlow, ExecutionParameters, ExecutionResult, ProcessGroupPolicy, SourceInfo,
    arithmetic::Evaluatable as _, callstack, error, interp::Execute as _, openfiles::OpenFile,
};

/// A script to run.
enum Script<'a> {
    /// A program parsed already.
    Parsed(&'a brush_parser::ast::Program),
    /// The text of a file, whose commands are read as they're run.
    Text(Box<brush_parser::ProgramReader<std::io::BufReader<crate::rawbytes::Decoder<OpenFile>>>>),
}

impl<SE: crate::extensions::ShellExtensions> crate::Shell<SE> {
    /// Returns the default execution parameters for this shell.
    pub fn default_exec_params(&self) -> ExecutionParameters {
        let mut params = ExecutionParameters::default();

        params.process_group_policy = self.process_group_policy();
        params.follows_job_control = true;

        params
    }

    /// Returns the parameters of the next command, given those of the one before it: `set -m`
    /// and `set +m` count from there on.
    ///
    /// # Arguments
    ///
    /// * `params` - The parameters so far.
    pub(crate) fn next_params(&self, params: &ExecutionParameters) -> ExecutionParameters {
        let mut params = params.clone();
        if params.follows_job_control {
            params.process_group_policy = self.process_group_policy();
        }
        params
    }

    /// Returns where programs run: in groups of their own under job control.
    const fn process_group_policy(&self) -> ProcessGroupPolicy {
        if self.options.enable_job_control {
            ProcessGroupPolicy::NewProcessGroup
        } else {
            ProcessGroupPolicy::SameProcessGroup
        }
    }

    pub(super) async fn source_if_exists(
        &mut self,
        path: impl AsRef<Path>,
        params: &ExecutionParameters,
    ) -> Result<bool, error::Error> {
        let path = path.as_ref();
        if path.exists() {
            // TODO(startup): an `exit` in a startup file should end the shell, but
            // `load_config` has no way to tell its caller to stop; until it does, the
            // file's result is dropped. Tracked by the compat case "exit in an rc file
            // ends the shell".
            let _ = self
                .source_script(path, std::iter::empty::<String>(), params)
                .await?;
            Ok(true)
        } else {
            tracing::debug!("skipping non-existent file: {}", path.display());
            Ok(false)
        }
    }

    /// Source the given file as a shell script, returning the execution result.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the file to source.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    pub async fn source_script<S: Into<String>, P: AsRef<Path>, I: Iterator<Item = S>>(
        &mut self,
        path: P,
        args: I,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        self.parse_and_execute_script_file(
            path.as_ref(),
            args,
            params,
            callstack::ScriptCallType::Source,
        )
        .await
    }

    /// Source an already parsed program, as [`Self::source_script`] sources a file: in a
    /// script's call frame, with `args` as its positional parameters. A library sourced by
    /// many scripts then needs parsing only once.
    ///
    /// Parsing is the caller's job. A parse error never reaches this function, so it is not
    /// reported as fatal the way [`Self::source_script`] reports one. The program also keeps
    /// the [`Self::parser_options`] it was parsed with (e.g., extended globbing), so a cache
    /// of parsed programs should be keyed on them.
    ///
    /// # Arguments
    ///
    /// * `program` - The parsed program to run.
    /// * `source_info` - Where the program came from, for its call frame and errors.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    pub async fn source_program<S: Into<String>, I: Iterator<Item = S>>(
        &mut self,
        program: &brush_parser::ast::Program,
        source_info: &crate::SourceInfo,
        args: I,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        self.run_in_script_frame(
            callstack::ScriptCallType::Source,
            source_info,
            args,
            Script::Parsed(program),
            params,
        )
        .await
    }

    /// Parse and execute the given file as a shell script, returning the execution result.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the file to source.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    /// * `call_type` - The type of script call being made.
    async fn parse_and_execute_script_file<
        S: Into<String>,
        P: AsRef<Path>,
        I: Iterator<Item = S>,
    >(
        &mut self,
        path: P,
        args: I,
        params: &ExecutionParameters,
        call_type: callstack::ScriptCallType,
    ) -> Result<ExecutionResult, error::Error> {
        let path = path.as_ref();
        tracing::debug!("sourcing: {}", path.display());

        let mut options = std::fs::File::options();
        options.read(true);

        let opened_file: OpenFile = self.open_file(&options, path, params).map_err(|e| {
            // Windows says of a folder only that access to it is denied.
            let name = path.to_string_lossy().into_owned();
            if self.absolute_path(path).is_dir() {
                error::ErrorKind::ScriptIsADirectory(name)
            } else {
                error::ErrorKind::FailedSourcingFile(name, e)
            }
        })?;

        if opened_file.is_dir() {
            let name = path.to_string_lossy().into_owned();
            return Err(error::ErrorKind::ScriptIsADirectory(name).into());
        }

        let source_info = crate::SourceInfo::from(path.to_owned());
        let text = std::io::BufReader::new(crate::rawbytes::Decoder::new(opened_file));
        let script = Script::Text(Box::new(brush_parser::ProgramReader::new(text)));

        self.run_in_script_frame(call_type, &source_info, args, script, params)
            .await
    }

    /// Runs a script's program in a new call frame for the script, as every way of running
    /// a script file or a parsed program as a script does: enters the frame, runs the
    /// program (or reports why it failed to parse), reports any error, and ends the
    /// script's `return` at the script's boundary.
    ///
    /// # Arguments
    ///
    /// * `call_type` - The type of script call being made.
    /// * `source_info` - Where the script came from, for its call frame and errors.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `script` - The script itself.
    /// * `params` - Execution parameters.
    async fn run_in_script_frame<S: Into<String>, I: Iterator<Item = S>>(
        &mut self,
        call_type: callstack::ScriptCallType,
        source_info: &crate::SourceInfo,
        args: I,
        script: Script<'_>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let is_sourced = matches!(call_type, callstack::ScriptCallType::Source);
        let mut result = {
            let mut shell = self.enter_script(call_type, source_info, args.map(Into::into));
            let result = match script {
                Script::Parsed(program) => {
                    shell
                        .run_parsed_result(Ok(program), source_info, params)
                        .await?
                }
                Script::Text(mut commands) => {
                    shell
                        .run_commands(&mut commands, source_info, params)
                        .await?
                }
            };
            if is_sourced {
                shell.run_return_trap(result, params).await?
            } else {
                result
            }
        };

        // A `return` that ended the script has been used up at the script's boundary. All
        // other control flow is preserved.
        if matches!(
            result.next_control_flow,
            ExecutionControlFlow::ReturnFromFunctionOrScript
        ) {
            result.next_control_flow = ExecutionControlFlow::Normal;
        }

        Ok(result)
    }

    /// Executes the given string as a shell program, returning the resulting exit status.
    ///
    /// # Arguments
    ///
    /// * `command` - The command to execute.
    /// * `source_info` - Information about the source of the command text.
    /// * `params` - Execution parameters.
    pub async fn run_string<S: Into<String>>(
        &mut self,
        command: S,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let command = command.into();
        let options = self.parser_options();

        // Mostly, all of it can be parsed at once, and is the next time too.
        let mut count = 0;
        if self.substituted_aliases().is_none()
            && !self.options.print_shell_input_lines
            && let Ok(program) = self.parse_string(command.as_str())
        {
            let mut result = ExecutionResult::success();
            loop {
                if count + 1 == program.complete_commands.len() {
                    self.report_unended_here_docs(&program, params);
                }
                let Some(command) = program.complete_commands.get(count) else {
                    return Ok(result);
                };
                result = self.run_complete_command(command, params).await;
                if !result.is_normal_flow() {
                    return Ok(result);
                }
                count += 1;
                if self.substituted_aliases().is_some()
                    || self.options.print_shell_input_lines
                    || self.parser_options() != options
                {
                    break;
                }
            }
            if count == program.complete_commands.len() {
                return Ok(result);
            }
        }

        let mut commands = brush_parser::ProgramReader::new(command.as_bytes());
        for _ in 0..count {
            let _ = commands.next_command(&options, None);
        }
        self.run_commands(&mut commands, source_info, params).await
    }

    /// Runs commands given as a text by one that is running, as `eval` does. Their lines are counted
    /// from that one's.
    ///
    /// # Arguments
    ///
    /// * `commands` - The commands.
    /// * `params` - Execution parameters.
    pub async fn run_text<S: Into<String>>(
        &mut self,
        commands: S,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let source_info = self.call_stack.current_pos_as_source_info();
        let mut shell = self.enter_text();
        shell.run_string(commands, &source_info, params).await
    }

    /// Runs the commands of a program as they're read, up to one that ends it, and returns the
    /// last one's result. A syntax error ends it too.
    ///
    /// # Arguments
    ///
    /// * `commands` - Reads the commands.
    /// * `source_info` - Where the program comes from.
    /// * `params` - Execution parameters.
    async fn run_commands<R: std::io::BufRead + Send>(
        &mut self,
        commands: &mut brush_parser::ProgramReader<R>,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let mut result = ExecutionResult::success();
        while let Some(command) =
            commands.next_command(&self.parser_options(), self.substituted_aliases())
        {
            if self.options.print_shell_input_lines {
                let lines = commands.lines();
                let mut stderr = params.stderr(self);
                let _ = stderr.write_all(&crate::rawbytes::restore(lines));
                if !lines.is_empty() && !lines.ends_with(b"\n") {
                    let _ = stderr.write_all(b"\n");
                }
            }
            result = self.run_parsed_result(command, source_info, params).await?;
            if !result.is_normal_flow() {
                break;
            }
        }
        Ok(result)
    }

    /// The aliases to substitute in what the shell reads, if there are any.
    fn substituted_aliases(&self) -> Option<&std::collections::HashMap<String, String>> {
        (self.options.expand_aliases && !self.aliases.is_empty()).then_some(&self.aliases)
    }

    /// Warns of the here-documents of a program that the end of its text cut short.
    fn report_unended_here_docs(
        &self,
        program: &brush_parser::ast::Program,
        params: &ExecutionParameters,
    ) {
        for doc in &program.unended_here_docs {
            let _ = writeln!(params.stderr(self), "warning: {doc}");
        }
    }

    /// Executes the given command, provided to a shell executable on the command
    /// line (i.e., via `-c`).
    ///
    /// It is expected that the shell will not be used for any further execution
    /// after this command; this function will perform any necessary shell exit
    /// handling.
    ///
    /// # Arguments
    ///
    /// * `command` - The command to execute.
    pub async fn run_dash_c_command<S: Into<String>>(
        &mut self,
        command: S,
    ) -> Result<ExecutionResult, error::Error> {
        // Execute the command string.
        let params = self.default_exec_params();
        let signals = std::sync::Arc::clone(self.signals());
        let mut result = signals
            .run(self.run_command_string(command.into(), &params))
            .await?;

        // Give the shell a chance to run on-exit tasks. An `exit` there sets the shell's
        // status; a failure there doesn't change the command's outcome.
        result.exit_code = self.run_last_traps(result.exit_code, &params).await;
        self.set_last_exit_status(result.exit_code.into());

        Ok(result)
    }

    /// Runs what the shell was given with `-c`, after the file that `BASH_ENV` names.
    ///
    /// # Arguments
    ///
    /// * `command` - The command to execute.
    /// * `params` - Execution parameters.
    async fn run_command_string(
        &mut self,
        command: String,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        if let Some(result) = Box::pin(self.run_env_file(params)).await? {
            return Ok(result);
        }
        self.start_command_string_mode();
        let source_info = SourceInfo::from("-c");
        let result = self.run_string(command, &source_info, params).await?;
        self.end_command_string_mode()?;
        Ok(result)
    }

    /// Executes the program that the shell's standard input gives, returning the resulting exit
    /// status. Its commands are read one at a time and no further, since what follows a command
    /// there may be for it to read.
    ///
    /// It is expected that the shell will not be used for any further execution
    /// after this command; this function will perform any necessary shell exit
    /// handling.
    pub async fn run_standard_input(&mut self) -> Result<ExecutionResult, error::Error> {
        let params = self.default_exec_params();
        let signals = std::sync::Arc::clone(self.signals());
        let mut result = ExecutionResult::success();
        self.options.read_commands_from_stdin = true;
        self.call_stack.push_interactive_session();
        if let Some(input) = params.try_fd(self, crate::openfiles::OpenFiles::STDIN_FD) {
            let text = std::io::BufReader::with_capacity(1, crate::rawbytes::Decoder::new(input));
            let mut commands = brush_parser::ProgramReader::new(text);
            let source_info = SourceInfo::from("stdin");
            let program = async {
                if let Some(result) = Box::pin(self.run_env_file(&params)).await? {
                    return Ok(result);
                }
                self.run_commands(&mut commands, &source_info, &params)
                    .await
            };
            result = signals.run(program).await?;
        }

        result.exit_code = self.run_last_traps(result.exit_code, &params).await;
        self.set_last_exit_status(result.exit_code.into());

        Ok(result)
    }

    /// Executes the given script file, returning the resulting exit status.
    ///
    /// It is expected that the shell will not be used for any further execution
    /// after this command; this function will perform any necessary shell exit
    /// handling.
    ///
    /// # Arguments
    ///
    /// * `script_path` - The path to the script file to execute. A name alone that isn't in the
    ///   current folder is looked for in those of `PATH`.
    /// * `args` - The arguments to pass to the script as positional parameters.
    pub async fn run_script<S: Into<String>, P: AsRef<Path>, I: Iterator<Item = S>>(
        &mut self,
        script_path: P,
        args: I,
    ) -> Result<ExecutionResult, error::Error> {
        let script_path = { script_path }.as_ref().to_path_buf();
        let params = self.default_exec_params();
        let signals = std::sync::Arc::clone(self.signals());
        self.name = Some(script_path.to_string_lossy().into_owned());
        self.args = args.map(Into::into).collect();
        let program = async {
            if let Some(result) = Box::pin(self.run_env_file(&params)).await? {
                return Ok(result);
            }
            let args = self.args.clone().into_iter();
            let path = match crate::scripts::to_run(self, &script_path) {
                Ok(path) => path,
                Err(err) => {
                    let _ = self.display_error(&mut params.stderr(self), &err);
                    return Ok(err.into_result(self));
                }
            };
            self.parse_and_execute_script_file(path, args, &params, callstack::ScriptCallType::Run)
                .await
        };
        let mut result = signals.run(program).await?;

        // Give the shell a chance to run on-exit tasks. An `exit` there sets the shell's
        // status; a failure there doesn't change the script's outcome.
        result.exit_code = self.run_last_traps(result.exit_code, &params).await;
        self.set_last_exit_status(result.exit_code.into());

        Ok(result)
    }

    /// Runs a complete command of a program; an error is reported, and doesn't end the program
    /// unless it ends the shell.
    ///
    /// # Arguments
    ///
    /// * `command` - The command.
    /// * `params` - Execution parameters.
    pub(crate) async fn run_complete_command(
        &mut self,
        command: &brush_parser::ast::CompleteCommand,
        params: &ExecutionParameters,
    ) -> ExecutionResult {
        let result = match command.execute(self, params).await {
            Ok(result) => result,
            Err(err) => {
                let _ = self.display_error(&mut params.stderr(self), &err);
                // What only drops a line otherwise, as an error in an assignment does, ends a
                // shell in POSIX mode.
                let ends_shell = self.options.posix_mode;
                let err = if ends_shell { err.into_fatal() } else { err };
                err.into_result(self)
            }
        };
        self.set_last_exit_status(result.exit_code.into());
        result
    }

    pub(crate) async fn run_parsed_result<P: std::borrow::Borrow<brush_parser::ast::Program>>(
        &mut self,
        parse_result: Result<P, brush_parser::ParseError>,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        // If parsing succeeded, run the program. A parse error ends it, and the shell too in POSIX
        // mode.
        let result = match parse_result {
            Ok(prog) => {
                let prog = prog.borrow();
                self.report_unended_here_docs(prog, params);
                prog.execute(self, params).await
            }
            Err(parse_err) => {
                let kind = error::ErrorKind::ParseError(parse_err, source_info.clone());
                let err = error::Error::from(kind);
                Err(if self.options.posix_mode {
                    err.into_fatal()
                } else {
                    err
                })
            }
        };

        // Report any errors.
        match result {
            Ok(result) => Ok(result),
            Err(err) => {
                let _ = self.display_error(&mut params.stderr(self), &err);

                let result = err.into_result(self);
                self.set_last_exit_status(result.exit_code.into());

                Ok(result)
            }
        }
    }

    /// Executes the given parsed shell program, returning the resulting exit status.
    ///
    /// # Arguments
    ///
    /// * `program` - The program to execute.
    /// * `params` - Execution parameters.
    pub async fn run_program(
        &mut self,
        program: brush_parser::ast::Program,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        program.execute(self, params).await
    }

    /// Evaluate the given arithmetic expression, returning the result.
    pub fn eval_arithmetic(
        &mut self,
        expr: &brush_parser::ast::ArithmeticExpr,
    ) -> Result<i64, error::Error> {
        Ok(expr.eval(self)?)
    }
}
