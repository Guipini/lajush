use std::borrow::Cow;
use std::io::Write;

use brush_core::{
    ExecutionControlFlow, ExecutionExitCode, ExecutionResult, builtins, commands,
    extensions::ProcessLauncher as _,
    processes::LaunchRequest,
    scripts::{self, Refusal},
    traps::TrapSignal,
};

/// The builtins that are no programs, and so can't take the shell's place.
const SHELL_ONLY: &[&str] = &[
    ".",
    ":",
    "alias",
    "bg",
    "bind",
    "break",
    "builtin",
    "caller",
    "cd",
    "command",
    "compgen",
    "complete",
    "compopt",
    "continue",
    "declare",
    "dirs",
    "disown",
    "enable",
    "eval",
    "exec",
    "exit",
    "export",
    "fc",
    "fg",
    "getopts",
    "hash",
    "help",
    "history",
    "jobs",
    "let",
    "local",
    "logout",
    "mapfile",
    "popd",
    "pushd",
    "read",
    "readarray",
    "readonly",
    "return",
    "set",
    "shift",
    "shopt",
    "source",
    "suspend",
    "times",
    "trap",
    "type",
    "typeset",
    "ulimit",
    "umask",
    "unalias",
    "unset",
    "wait",
];

/// Exec the provided command.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct ExecCommand {
    /// Exec command with an empty environment.
    #[arg(short = 'c')]
    empty_environment: bool,

    /// Exec command as a login shell.
    #[arg(short = 'l')]
    exec_as_login: bool,

    /// Pass given name as zeroth argument to command.
    #[arg(short = 'a', value_name = "NAME", allow_hyphen_values)]
    name_for_argv0: Option<String>,

    /// Command and args.
    #[arg(positional, double_dash = "automatic")]
    args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(ExecCommand);

/// How an attempt to run the program went.
enum Ran {
    /// It ran in the shell's place, and is done.
    Done(ExecutionResult),
    /// There's no program with the name.
    NotFound,
    /// It couldn't be started, for the reason given.
    Failed(ExecutionExitCode, String),
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for ExecCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        mut context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        if self.args.is_empty() {
            // When no arguments are present, then there's nothing for us to execute -- but we need
            // to ensure that any redirections setup for this builtin get applied to the calling
            // shell instance.
            #[allow(clippy::needless_collect)]
            let fds: Vec<_> = context.iter_fds().collect();

            context.shell.replace_open_files(fds.into_iter());
            return Ok(ExecutionResult::success());
        }

        let mut result = match self.run(&mut context).await? {
            Ran::Done(result) => {
                // The program took the shell's place, so nothing is left to run its trap.
                context.shell.traps_mut().remove_handlers(TrapSignal::Exit);
                result
            }
            failed => {
                let (was_tried, exit_code, reason) = match failed {
                    Ran::Failed(exit_code, reason) => (true, exit_code, reason),
                    _ => (false, ExecutionExitCode::NotFound, "not found".to_owned()),
                };
                writeln!(context.stderr(), "exec: {}: {reason}", self.args[0])?;
                let options = context.shell.options();
                if !context.shell.is_subshell()
                    && (options.interactive || options.continue_on_exec_fail)
                {
                    return Ok(exit_code.into());
                }
                // Bash gives its traps up only for a program that it tries to start.
                if was_tried {
                    context.shell.traps_mut().remove_handlers(TrapSignal::Exit);
                }
                exit_code.into()
            }
        };
        result.next_control_flow = ExecutionControlFlow::ExitShell;
        Ok(result)
    }
}

impl ExecCommand {
    /// Runs the program in the shell's place. It replaces the shell's process where that has
    /// nothing else to do; a subshell shares it with its parent, so its program runs as a
    /// child, and the subshell ends after it.
    async fn run(
        &self,
        context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    ) -> Result<Ran, brush_core::Error> {
        let name = self.args[0].as_str();
        let no_such_file = || {
            Ran::Failed(
                ExecutionExitCode::NotFound,
                "No such file or directory".to_owned(),
            )
        };
        let has_options =
            self.empty_environment || self.exec_as_login || self.name_for_argv0.is_some();
        let replaces =
            !context.shell.is_subshell() && context.shell.process_launcher().replaces_process();
        let is_builtin = !SHELL_ONLY.contains(&name)
            && context
                .shell
                .builtins()
                .get(name)
                .is_some_and(builtins::Registration::is_enabled);

        // Resolve the program as running it as a command would.
        let program = context.shell.resolve_external_command(name);
        let Some(program) = program.filter(|_| !is_builtin || replaces || has_options) else {
            if is_builtin {
                return self.run_builtin(context).await.map(Ran::Done);
            }
            return Ok(if name.contains('/') {
                no_such_file()
            } else {
                Ran::NotFound
            });
        };

        let mut argv0 = Cow::Borrowed(self.name_for_argv0.as_deref().unwrap_or(name));
        if self.exec_as_login {
            argv0 = Cow::Owned(std::format!("-{argv0}"));
        }

        let mut request = self.request(context, &program, &argv0);
        let mut is_script = false;
        let refusal = loop {
            let launcher = context.shell.process_launcher();
            let error = if replaces {
                launcher.exec(request)
            } else {
                match launcher.spawn(request) {
                    Ok(child) => {
                        let started = brush_core::ExecutionSpawnResult::StartedProcess(child);
                        return Ok(Ran::Done(started.wait().await?.into()));
                    }
                    Err(error) => error,
                }
            };
            if is_script {
                break Refusal {
                    error,
                    is_missing: false,
                };
            }
            // The file may be a script for the shell to run.
            let again = self.request(context, &program, &argv0);
            request = match scripts::run_as_script(context.shell, &program, error, again) {
                Ok(request) => request,
                Err(refusal) => break refusal,
            };
            is_script = true;
        };

        let reason = scripts::system_text(&refusal.error);
        Ok(if refusal.is_missing {
            Ran::Failed(ExecutionExitCode::NotFound, reason)
        } else if reason.starts_with("cannot execute") {
            Ran::Failed(ExecutionExitCode::CannotExecute, reason)
        } else {
            let reason = std::format!("cannot execute: {reason}");
            Ran::Failed(ExecutionExitCode::CannotExecute, reason)
        })
    }

    /// Composes the request that starts `program` in the shell's place.
    fn request(
        &self,
        context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        program: &std::path::Path,
        argv0: &str,
    ) -> LaunchRequest {
        let env = if self.empty_environment {
            commands::ProgramEnvironment::Empty
        } else {
            commands::ProgramEnvironment::Exported
        };
        commands::compose_launch_request(context, program, argv0, &self.args[1..], env)
    }

    async fn run_builtin(
        &self,
        context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    ) -> Result<ExecutionResult, brush_core::Error> {
        let mut command = commands::SimpleCommand::new(
            commands::ShellForCommand::ParentShell(context.shell),
            context.params.clone(),
            self.args[0].clone(),
            self.args.iter().map(brush_core::CommandArg::from),
        );
        command.use_functions = false;
        Ok(command.execute().await?.wait().await?.into())
    }
}
