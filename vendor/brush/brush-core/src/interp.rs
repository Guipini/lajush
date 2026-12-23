use brush_parser::ast::{self, CommandPrefixOrSuffixItem};
use itertools::Itertools;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::arithmetic::ExpandAndEvaluate;
use crate::commands::{self, CommandArg};
use crate::env::{EnvironmentLookup, EnvironmentScope, valid_variable_name};
use crate::extensions::TaskSpawner as _;
use crate::openfiles::{OpenFile, OpenFiles};
use crate::results::{
    ExecutionExitCode, ExecutionResult, ExecutionSpawnResult, ExecutionWaitResult,
};
use crate::shell::Shell;
use crate::traps::TrapSignal;
use crate::variables::{ShellValue, ShellValueLiteral, ShellVariable};
use crate::{
    ShellFd, builtins, error, expansion, extendedtests, extensions, ioutils, jobs, openfiles,
    places::{self, Place, Target},
    sys, tasks, timing,
};

/// Encapsulates the context of execution in a command pipeline.
struct PipelineExecutionContext<'a, SE: extensions::ShellExtensions> {
    /// The shell in which the command should be executed.
    shell: commands::ShellForCommand<'a, SE>,
    /// Process group ID for spawned processes.
    process_group_id: Option<i32>,
}

/// Parameters for execution.
#[derive(Clone, Default)]
pub struct ExecutionParameters {
    /// The open files tracked by the current context.
    open_files: openfiles::OpenFiles,
    /// Policy for how to manage spawned external processes.
    pub process_group_policy: ProcessGroupPolicy,
    /// Whether `set -m` and `set +m` change that policy.
    pub(crate) follows_job_control: bool,
    /// Whether `errexit` (exit on error) behavior should be
    /// suppressed in this execution context. Defaults to `false`.
    pub suppress_errexit: bool,
    /// Whether the next pipeline is all that its shell runs: the shell's parent says
    /// which signal ended it, if anything does.
    pub(crate) is_whole_shell: bool,
    /// Whether the next pipeline's shell is a background job that ignores `INT` and `QUIT`.
    is_in_job: bool,
    /// Whether the command is one that a background job consists of, and ignores them too.
    pub(crate) is_job_command: bool,
}

impl ExecutionParameters {
    /// Has programs stay in the process group they're started from, whatever `set -m` says.
    pub(crate) const fn stay_in_process_group(&mut self) {
        self.process_group_policy = ProcessGroupPolicy::SameProcessGroup;
        self.follows_job_control = false;
    }

    /// Returns the standard input file; usable with `write!` et al.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn stdin(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> impl std::io::Read + 'static {
        self.try_stdin(shell).unwrap_or_else(|| {
            ioutils::FailingReaderWriter::new("standard input not available").into()
        })
    }

    /// Tries to retrieve the standard input file. Returns `None` if not set.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn try_stdin(&self, shell: &Shell<impl extensions::ShellExtensions>) -> Option<OpenFile> {
        self.try_fd(shell, openfiles::OpenFiles::STDIN_FD)
    }

    /// Returns the standard output file; usable with `write!` et al. In the event that
    /// no such file is available, returns a valid implementation of `std::io::Write`
    /// that fails all I/O requests.
    ///
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn stdout(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> impl std::io::Write + 'static {
        self.try_stdout(shell).unwrap_or_else(|| {
            ioutils::FailingReaderWriter::new("standard output not available").into()
        })
    }

    /// Tries to retrieve the standard output file. Returns `None` if not set.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn try_stdout(&self, shell: &Shell<impl extensions::ShellExtensions>) -> Option<OpenFile> {
        self.try_fd(shell, openfiles::OpenFiles::STDOUT_FD)
    }

    /// Returns the standard error file; usable with `write!` et al. In the event that
    /// no such file is available, returns a valid implementation of `std::io::Write`
    /// that fails all I/O requests.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn stderr(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> impl std::io::Write + 'static {
        self.try_stderr(shell).unwrap_or_else(|| {
            ioutils::FailingReaderWriter::new("standard error not available").into()
        })
    }

    /// Tries to retrieve the standard error file. Returns `None` if not set.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn try_stderr(&self, shell: &Shell<impl extensions::ShellExtensions>) -> Option<OpenFile> {
        self.try_fd(shell, openfiles::OpenFiles::STDERR_FD)
    }

    /// Returns the file descriptor with the given number. Returns `None`
    /// if the file descriptor is not open.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    /// * `fd` - The file descriptor number to retrieve.
    pub fn try_fd(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
        fd: ShellFd,
    ) -> Option<openfiles::OpenFile> {
        match self.open_files.fd_entry(fd) {
            openfiles::OpenFileEntry::Open(f) => Some(f.clone()),
            openfiles::OpenFileEntry::NotPresent => None,
            openfiles::OpenFileEntry::NotSpecified => {
                // We didn't have this fd specified one way or the other; we fallback
                // to what's represented in the shell's open files.
                shell.persistent_open_files().try_fd(fd).cloned()
            }
        }
    }

    /// Sets the given file descriptor to the provided open file.
    ///
    /// # Arguments
    ///
    /// * `fd` - The file descriptor number to set.
    /// * `file` - The open file to set.
    pub fn set_fd(&mut self, fd: ShellFd, file: openfiles::OpenFile) {
        self.open_files.set_fd(fd, file);
    }

    /// Iterates over all open file descriptors in this context.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn iter_fds(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> impl Iterator<Item = (ShellFd, openfiles::OpenFile)> {
        let our_fds = self.open_files.iter_fds();
        let shell_fds = shell
            .persistent_open_files()
            .iter_fds()
            .filter(|(fd, _)| !self.open_files.contains_fd(*fd));

        #[allow(clippy::needless_collect)]
        let all_fds: Vec<_> = our_fds
            .chain(shell_fds)
            .map(|(fd, file)| (fd, file.clone()))
            .collect();

        all_fds.into_iter()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
/// Policy for how to manage spawned external processes.
pub enum ProcessGroupPolicy {
    /// Place the process in a new process group.
    #[default]
    NewProcessGroup,
    /// Place the process in the same process group as its parent.
    SameProcessGroup,
}

#[async_trait::async_trait]
pub trait Execute {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error>;
}

#[async_trait::async_trait]
trait ExecuteInPipeline<SE: extensions::ShellExtensions> {
    async fn execute_in_pipeline(
        &self,
        context: PipelineExecutionContext<'_, SE>,
        params: ExecutionParameters,
    ) -> Result<ExecutionSpawnResult, error::Error>;
}

#[async_trait::async_trait]
impl Execute for ast::Program {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let mut result = ExecutionResult::success();

        for command in &self.complete_commands {
            result = shell.run_complete_command(command, params).await;

            // Check if we should stop executing subsequent commands
            if !result.is_normal_flow() {
                break;
            }
        }

        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::CompoundList {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let mut result = ExecutionResult::success();

        for ast::CompoundListItem(ao_list, sep) in &self.0 {
            // Every turn of a loop comes through here. One that never waits for anything
            // would otherwise keep its runtime from doing anything else, dropping the loop
            // included.
            tokio::task::consume_budget().await;

            let run_async = matches!(sep, ast::SeparatorOperator::Async);

            if run_async {
                let job = spawn_async_ao_list_in_task(ao_list, shell, params);
                let job_formatted = job.to_pid_style_string();

                if shell.options().interactive && !shell.is_subshell() {
                    writeln!(params.stderr(shell), "{job_formatted}")?;
                }

                result = ExecutionResult::success();
            } else {
                result = ao_list.execute(shell, params).await?;

                // Update status
                shell.set_last_exit_status(result.exit_code.into());
            }

            if !result.is_normal_flow() {
                break;
            }
        }

        Ok(result)
    }
}

/// Starts running a compound command in a subshell of its own.
///
/// Borrowing `shell` for its task spawner inside an `async fn` makes the
/// compiler keep the whole `Shell` in that function's future across the next
/// `.await`, even after the task has taken it. Doing it here, in a function
/// that isn't `async`, keeps `Command::execute_in_pipeline`'s future small.
fn spawn_compound_in_subshell<SE: extensions::ShellExtensions>(
    mut shell: Shell<SE>,
    compound: ast::CompoundCommand,
    params: ExecutionParameters,
) -> impl Future<Output = tasks::TaskHandle<Result<ExecutionResult, error::Error>>> + use<SE> {
    let spawner = shell.task_spawner().clone();
    shell.leave_loops();
    let signals = Arc::clone(shell.signals());
    spawner.spawn_blocking(async move {
        // `( … )` runs in the stage's own shell, as in bash, not in another one.
        let result = match &compound {
            ast::CompoundCommand::Subshell(subshell) => {
                signals
                    .run(subshell.list.execute(&mut shell, &params))
                    .await
            }
            compound => signals.run(compound.execute(&mut shell, &params)).await,
        };
        Ok(shell.end_subshell(result, &params).await)
    })
}

fn spawn_async_ao_list_in_task<'a, SE: extensions::ShellExtensions>(
    ao_list: &ast::AndOrList,
    shell: &'a mut Shell<SE>,
    params: &ExecutionParameters,
) -> &'a jobs::Job {
    // Clone the inputs.
    let mut cloned_shell = shell.clone();
    cloned_shell.jobs_mut().forget_inherited();
    let mut cloned_params = shell.next_params(params);
    let mut cloned_ao_list = ao_list.clone();
    let command_line = ao_list.job_text();

    // A job that's one `( … )` runs it in the job's own shell, as in bash, not in another one.
    if cloned_ao_list.additional.is_empty()
        && !cloned_ao_list.first.bang
        && let [ast::Command::Compound(command, _)] = cloned_ao_list.first.seq.as_mut_slice()
        && let ast::CompoundCommand::Subshell(ast::SubshellCommand { list, loc }) = command
    {
        *command = ast::CompoundCommand::BraceGroup(ast::BraceGroupCommand {
            list: list.clone(),
            loc: loc.clone(),
        });
    }

    // Mark the child shell as not interactive; we don't want it messing with the terminal too much.
    cloned_shell.options_mut().interactive = false;
    cloned_shell.leave_loops();
    cloned_params.is_whole_shell = cloned_ao_list.additional.is_empty();
    if !shell.options().enable_job_control {
        cloned_shell.traps_mut().ignore_interrupts();
        // Known before the job begins, for one that's interrupted before it does.
        if calls_own_command(&cloned_ao_list, &cloned_shell) {
            cloned_shell.traps_mut().heed_interrupts();
        }
        cloned_params.is_in_job = cloned_params.is_whole_shell;
    }

    // Redirect stdin to null, per spec.
    if let Ok(null) = openfiles::null() {
        cloned_params.set_fd(openfiles::OpenFiles::STDIN_FD, null);
    }

    // Let go of the standard output the job's own redirections replace, as a forked bash
    // child does: otherwise the job's copy keeps a pipe open (e.g., a command substitution's,
    // whose reader then waits for the job to end).
    if job_replaces_stdout(ao_list) {
        cloned_params
            .open_files
            .remove_fd(openfiles::OpenFiles::STDOUT_FD);
    }

    // The job runs in a shell of its own, so only its status leaves it.
    let signals = Arc::clone(cloned_shell.signals());
    let job_signals = Arc::clone(&signals);
    let parent_signals = Arc::clone(shell.signals());
    signals.is_job_of(Arc::clone(&parent_signals), command_line.clone());
    let job = async move {
        let result = signals
            .run(cloned_ao_list.execute(&mut cloned_shell, &cloned_params))
            .await;
        let result = cloned_shell.end_subshell(result, &cloned_params).await;
        if let Some(signal) = result.ended_by {
            signals.report_ended_by(signal);
        }
        parent_signals.send(TrapSignal::Signal(sys::signal::Signal::SIGCHLD));
        Ok(result)
    };
    let join_handle = shell
        .task_spawner()
        .spawn_job(job, shell, &command_line, &job_signals);

    shell.jobs_mut().add_as_current(jobs::Job::new(
        [jobs::JobTask::Internal(join_handle)],
        command_line,
        jobs::JobState::Running,
    ))
}

/// Whether a background job is one call of a function or builtin that it names outright.
fn calls_own_command(
    ao_list: &ast::AndOrList,
    shell: &Shell<impl extensions::ShellExtensions>,
) -> bool {
    let [ast::Command::Simple(command)] = ao_list.first.seq.as_slice() else {
        return false;
    };
    ao_list.additional.is_empty()
        && command.word_or_name.as_ref().is_some_and(|word| {
            shell.funcs().get(&word.value).is_some()
                || shell
                    .builtins()
                    .get(&word.value)
                    .is_some_and(|builtin| builtin.is_enabled() && !builtin.is_program())
        })
}

/// Whether a background job is one command whose own redirections replace its standard
/// output before anything could use it, as in `sleep 9 >/dev/null 2>&1 &`: no redirection
/// of it, then or later, refers to the job's standard output as it started. Its words, which
/// a simple command expands before its redirections apply, never write to standard output.
/// Anything not plain enough to follow here (a process substitution, or a duplicate that's
/// expanded or moves a descriptor) keeps standard output.
fn job_replaces_stdout(ao_list: &ast::AndOrList) -> bool {
    use std::collections::HashMap;

    const STDOUT: ShellFd = openfiles::OpenFiles::STDOUT_FD;

    if !ao_list.additional.is_empty() || ao_list.first.seq.len() != 1 {
        return false;
    }
    let redirects: Vec<&ast::IoRedirect> = match &ao_list.first.seq[0] {
        ast::Command::Simple(simple) => {
            let mut redirects = vec![];
            let prefix = simple.prefix.iter().flat_map(|p| p.0.iter());
            let suffix = simple.suffix.iter().flat_map(|s| s.0.iter());
            for item in prefix.chain(suffix) {
                match item {
                    CommandPrefixOrSuffixItem::IoRedirect(redirect) => redirects.push(redirect),
                    CommandPrefixOrSuffixItem::ProcessSubstitution(..) => return false,
                    _ => (),
                }
            }
            redirects
        }
        ast::Command::Compound(_, Some(list)) => list.0.iter().collect(),
        _ => return false,
    };

    // What each descriptor the redirections set refers to: `Some(n)` for the job's descriptor
    // `n` as it started, `None` for something opened (or closed) here. Any other descriptor
    // still refers to its own starting one.
    let mut refers_to: HashMap<ShellFd, Option<ShellFd>> = HashMap::new();
    let lookup = |map: &HashMap<ShellFd, Option<ShellFd>>, fd: ShellFd| -> Option<ShellFd> {
        map.get(&fd).copied().unwrap_or(Some(fd))
    };
    for redirect in redirects {
        match redirect {
            ast::IoRedirect::File(fd, kind, target) => {
                let default_fd = match kind {
                    ast::IoFileRedirectKind::Read
                    | ast::IoFileRedirectKind::ReadAndWrite
                    | ast::IoFileRedirectKind::DuplicateInput => 0,
                    _ => 1,
                };
                let dest = fd.unwrap_or(default_fd);
                let source = match target {
                    ast::IoFileRedirectTarget::Filename(_) => None,
                    ast::IoFileRedirectTarget::Fd(source) => lookup(&refers_to, *source),
                    ast::IoFileRedirectTarget::Duplicate(word) => {
                        let text = word.value.as_str();
                        if text == "-" {
                            None
                        } else if !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) {
                            let Ok(source) = text.parse::<ShellFd>() else {
                                return false;
                            };
                            lookup(&refers_to, source)
                        } else {
                            return false;
                        }
                    }
                    ast::IoFileRedirectTarget::ProcessSubstitution(..) => return false,
                };
                refers_to.insert(dest, source);
            }
            ast::IoRedirect::HereDocument(fd, _) | ast::IoRedirect::HereString(fd, _) => {
                refers_to.insert(fd.unwrap_or(0), None);
            }
            ast::IoRedirect::OutputAndError(..) => {
                refers_to.insert(1, None);
                refers_to.insert(2, None);
            }
            ast::IoRedirect::Assigned(..) => return false,
        }
    }

    lookup(&refers_to, STDOUT).is_none() && !refers_to.values().any(|v| *v == Some(STDOUT))
}

#[async_trait::async_trait]
impl Execute for ast::AndOrList {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let has_operators = !self.additional.is_empty();

        // For the first command, suppress errexit if there are more commands after it
        let mut first_params = params.clone();
        if has_operators {
            first_params.suppress_errexit = true;
        }

        let mut result = self.first.execute(shell, &first_params).await?;

        for (index, next_ao) in self.additional.iter().enumerate() {
            // Check for non-normal control flow.
            if !result.is_normal_flow() {
                break;
            }

            let (is_and, pipeline) = match next_ao {
                ast::AndOr::And(p) => (true, p),
                ast::AndOr::Or(p) => (false, p),
            };

            // If we short-circuit, then we don't break out of the whole loop
            // but we skip evaluating the current pipeline. We'll then continue
            // on and possibly evaluate a subsequent one (depending on the
            // operator before it).
            if is_and {
                if !result.is_success() {
                    continue;
                }
            } else if result.is_success() {
                continue;
            }

            // For the last command in the chain, use original params (errexit not suppressed)
            // For earlier commands, suppress errexit
            let mut params = params.clone();

            let is_last = index == self.additional.len() - 1;
            if !is_last {
                params.suppress_errexit = true;
            }

            result = pipeline.execute(shell, &params).await?;
        }

        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::Pipeline {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        // Capture current timing if so requested.
        let stopwatch = self
            .timed
            .is_some()
            .then(timing::start_timing)
            .transpose()?;

        let mut params = shell.next_params(params);
        let is_whole_shell = std::mem::take(&mut params.is_whole_shell);
        params.is_job_command = false;

        // Bash asks before a command whether its failure runs the ERR trap: one that the
        // command sets isn't for itself.
        let had_err_trap = shell.traps().handles(crate::traps::TrapSignal::Err);

        // If this pipeline is negated, suppress errexit for commands within it
        if self.bang {
            params.suppress_errexit = true;
        }

        // Spawn all the processes required for the pipeline, connecting outputs/inputs with pipes
        // as needed.
        let spawn_results = spawn_pipeline_processes(self, shell, &params).await?;
        let never_ran = matches!(spawn_results.front(), Some(ExecutionSpawnResult::NotRun(_)));

        // Wait for the processes. This also has a side effect of updating pipeline status.
        let ending =
            wait_for_pipeline_processes_and_update_status(self, spawn_results, shell, &params);
        let mut result = Box::pin(ending).await?;

        // Say which signal ended the last of them.
        if !is_whole_shell
            && let Some(signal) = result.ended_by.take()
            && let Some(command) = self.seq.last()
        {
            report_ended_by(signal, command, shell, &params);
        }

        // Invert the exit code if requested.
        if self.bang && !result.is_return_or_exit() {
            result.exit_code = ExecutionExitCode::from(if result.is_success() { 1 } else { 0 });
        }

        // Update exit status.
        shell.set_last_exit_status(result.exit_code.into());

        // Bash checks a status for `errexit` and the ERR trap where the failure happens, not
        // again for the compound command around it: `if true; then false && x; fi` fails with
        // `false`'s status, which the `&&` list exempted, and the shell goes on. A compound
        // command that never ran, for a redirection that failed, has had no such check.
        let checks_failure = !params.suppress_errexit
            && !self.bang
            && (never_ran || !is_checked_by_its_own_commands(self));

        // Fire the ERR trap if the pipeline failed in a non-conditional context.
        // We reuse `suppress_errexit` here because bash suppresses the ERR trap in
        // exactly the same contexts it suppresses errexit (conditionals, `!`-prefixed
        // pipelines, etc.). A pipeline that leaves this shell through `exit` or `return`
        // hasn't failed; its status is the one it leaves with. Only a stage run in this
        // shell can leave it: a stage in a shell of its own ended as a subshell, so
        // `: | exit 3` comes back here as a plain failed status.
        if !result.is_success() && result.is_normal_flow() && checks_failure {
            if had_err_trap && shell.traps().handles(crate::traps::TrapSignal::Err) {
                let handler = shell.invoke_trap_handler(crate::traps::TrapSignal::Err, &params);
                let trap_result = Box::pin(handler).await?;

                // An `exit` or `return` in the handler takes effect here, with its own status;
                // a `break` or `continue`, with that of the failed pipeline.
                if trap_result.is_return_or_exit() {
                    result = trap_result;
                    shell.set_last_exit_status(result.exit_code.into());
                } else {
                    result.next_control_flow = trap_result.next_control_flow;
                }
            }
        }

        // Apply errexit if not suppressed (and not negated)
        if checks_failure {
            shell.apply_errexit_if_enabled(&mut result);
        }

        // Run the traps of the signals that arrived meanwhile.
        if result.is_normal_flow()
            && shell.signals().has_pending()
            && let Some(leaves) = shell.run_pending_traps(&params).await?
        {
            result = leaves;
            shell.set_last_exit_status(result.exit_code.into());
        }

        // If requested, report timing.
        if let (Some(timed), Some(stopwatch)) = (&self.timed, &stopwatch)
            && let Some(mut stderr) = params.try_fd(shell, openfiles::OpenFiles::STDERR_FD)
        {
            let timing = stopwatch.stop()?;
            if timed.is_posix_output() {
                std::write!(
                    stderr,
                    "real {}\nuser {}\nsys {}\n",
                    timing::format_duration_posixly(&timing.wall),
                    timing::format_duration_posixly(&timing.user),
                    timing::format_duration_posixly(&timing.system),
                )?;
            } else {
                std::write!(
                    stderr,
                    "\nreal\t{}\nuser\t{}\nsys\t{}\n",
                    timing::format_duration_non_posixly(&timing.wall),
                    timing::format_duration_non_posixly(&timing.user),
                    timing::format_duration_non_posixly(&timing.system),
                )?;
            }
        }

        Ok(result)
    }
}

/// Whether the pipeline is a lone compound command that only runs other commands in this shell, so
/// `errexit` and the ERR trap have already been applied to whichever of them failed. A subshell, an
/// arithmetic command and an extended test have a status of their own, as a pipeline of several
/// commands does.
const fn is_checked_by_its_own_commands(pipeline: &ast::Pipeline) -> bool {
    let [ast::Command::Compound(command, _)] = pipeline.seq.as_slice() else {
        return false;
    };

    match command {
        ast::CompoundCommand::ArithmeticForClause(_)
        | ast::CompoundCommand::BraceGroup(_)
        | ast::CompoundCommand::ForClause(_)
        | ast::CompoundCommand::SelectClause(_)
        | ast::CompoundCommand::CaseClause(_)
        | ast::CompoundCommand::IfClause(_)
        | ast::CompoundCommand::WhileClause(_)
        | ast::CompoundCommand::UntilClause(_) => true,
        ast::CompoundCommand::Arithmetic(_)
        | ast::CompoundCommand::Subshell(_)
        | ast::CompoundCommand::Coprocess(_)
        | ast::CompoundCommand::ExtendedTest(_) => false,
    }
}

async fn spawn_pipeline_processes(
    pipeline: &ast::Pipeline,
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
) -> Result<VecDeque<ExecutionSpawnResult>, error::Error> {
    let pipeline_len = pipeline.seq.len();
    let mut pipe_readers = vec![];
    let mut pipe_writers = vec![];
    let mut spawn_results = VecDeque::new();
    let mut process_group_id: Option<i32> = None;

    // Create pipes to use between commands, but only bother doing so if there's more than one
    // command.
    if pipeline_len > 1 {
        pipe_readers.reserve_exact(pipeline_len - 1);
        pipe_writers.reserve_exact(pipeline_len - 1);

        for _ in 0..(pipeline_len - 1) {
            let (reader, writer) = sys::pipes::pipe()?;
            pipe_readers.push(Some(reader.into()));
            pipe_writers.push(Some(writer.into()));
        }
        // Push `None` to the readers; it will be popped off by the *first* command, which will
        // mean that command gets its stdin from the execution parameters' current stdin.
        pipe_readers.push(None);
    }

    for (current_pipeline_index, command) in pipeline.seq.iter().enumerate() {
        //
        // We run a command directly in the current shell if either of the following is true:
        //     * There's only one command in the pipeline.
        //     * This is the *last* command in the pipeline, the lastpipe option is enabled, and job
        //       monitoring is disabled.
        // Otherwise, we spawn a separate subshell for each command in the pipeline.
        //

        let run_in_current_shell = pipeline_len == 1
            || (current_pipeline_index == pipeline_len - 1
                && shell.options().run_last_pipeline_cmd_in_current_shell
                && !shell.options().enable_job_control);

        // Set up parameters appropriate for this command.
        let mut cmd_params = params.clone();
        let is_in_job = std::mem::take(&mut cmd_params.is_in_job);
        cmd_params.is_job_command = is_in_job && matches!(command, ast::Command::Simple(_));

        // Install pipes.
        if let Some(Some(reader)) = pipe_readers.pop() {
            cmd_params.open_files.set_fd(OpenFiles::STDIN_FD, reader);
        }
        if let Some(Some(writer)) = pipe_writers.pop() {
            cmd_params.open_files.set_fd(OpenFiles::STDOUT_FD, writer);
        }

        if let ast::Command::Simple(simple) = command
            && !shell.options().do_not_execute_commands
        {
            shell.note_command(simple);
            if let Some(result) = shell.run_debug_trap(params).await? {
                let is_over = !result.is_normal_flow();
                spawn_results.push_back(result.into());
                if is_over {
                    break;
                }
                continue;
            }
        }

        // A stage in a shell of its own is a subshell: an error ends the stage
        // alone, reported on the stage's standard error.
        let stage_params = (!run_in_current_shell).then(|| cmd_params.clone());

        let pipeline_context = if !run_in_current_shell {
            // Make sure that all commands in the pipeline are in the same process group.
            if current_pipeline_index > 0 {
                cmd_params.stay_in_process_group();
            }

            let mut target = Box::new(shell.clone());
            if !lists_jobs(command) {
                target.jobs_mut().forget_inherited();
            }
            if is_in_job {
                target.traps_mut().ignore_interrupts();
            }

            PipelineExecutionContext {
                shell: commands::ShellForCommand::OwnedShell {
                    target,
                    parent: shell,
                },
                process_group_id,
            }
        } else {
            PipelineExecutionContext {
                shell: commands::ShellForCommand::ParentShell(shell),
                process_group_id,
            }
        };

        let spawn_result = match command
            .execute_in_pipeline(pipeline_context, cmd_params)
            .await
        {
            // A stage in a shell of its own that's done already ends here. It set no trap, for
            // a stage that runs shell code is a task of its own.
            Ok(ExecutionSpawnResult::Completed(result)) if !run_in_current_shell => {
                ExecutionResult::from(result.exit_code).into()
            }
            Ok(spawn_result) => spawn_result,
            Err(error) => {
                let Some(stage_params) = &stage_params else {
                    return Err(error);
                };
                shell.report_error(stage_params.try_stderr(shell), &error);
                ExecutionResult::from(ExecutionExitCode::from(&error)).into()
            }
        };

        // Update the process group ID if something was spawned.
        if let ExecutionSpawnResult::StartedProcess(child) = &spawn_result {
            if process_group_id.is_none() {
                process_group_id = child.pgid();
            }
        }

        spawn_results.push_back(spawn_result);
    }

    Ok(spawn_results)
}

async fn wait_for_pipeline_processes_and_update_status(
    pipeline: &ast::Pipeline,
    mut process_spawn_results: VecDeque<ExecutionSpawnResult>,
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
) -> Result<ExecutionResult, error::Error> {
    let mut result = ExecutionResult::success();
    let mut stopped_children = vec![];
    let mut last_failure_exit_code: Option<ExecutionExitCode> = None;

    // Clear our the pipeline status so we can start filling it out.
    shell.last_pipeline_statuses_mut().clear();

    let is_single = pipeline.seq.len() == 1;
    let has_job_control = shell.options().enable_job_control && !shell.is_subshell();
    let mut stopped_by = None;
    let mut waiting = (!is_single).then(|| shell.signals().wait_for_children());
    while let Some(mut child) = process_spawn_results.pop_front() {
        let is_child = !is_single || matches!(child, ExecutionSpawnResult::StartedProcess(_));
        if has_job_control {
            child.control();
        }
        let wait_result = if let Some(signal) = stopped_by {
            child.poll(signal).await?
        } else {
            child.wait().await?
        };

        match wait_result {
            ExecutionWaitResult::Completed(current_result) => {
                result = current_result;
                if let Some(waiting) = &mut waiting {
                    waiting.child_ended(result.ended_by);
                }
                if is_child {
                    shell.note_child_ended();
                }
                shell.set_last_exit_status(result.exit_code.into());
                shell
                    .last_pipeline_statuses_mut()
                    .push(result.exit_code.into());

                // Track the last failure for pipefail option
                if !result.is_success() {
                    last_failure_exit_code = Some(result.exit_code);
                }
            }
            ExecutionWaitResult::Stopped(child, signal) => {
                stopped_by = Some(signal);
                result = ExecutionResult::stopped(signal);
                shell.set_last_exit_status(result.exit_code.into());
                shell
                    .last_pipeline_statuses_mut()
                    .push(result.exit_code.into());

                stopped_children.push(jobs::JobTask::External(child));
            }
        }
    }

    // Apply pipefail semantics if enabled
    if shell.options().return_last_failure_from_pipeline {
        if let Some(failure_exit_code) = last_failure_exit_code {
            result.exit_code = failure_exit_code;
        }
    }

    if shell.options().interactive {
        sys::terminal::move_self_to_foreground()?;
    }

    // If there were stopped jobs, then encapsulate the pipeline as a managed job and hand it
    // off to the job manager.
    if let Some(signal) = stopped_by {
        let job = shell.jobs_mut().add_as_current(jobs::Job::new(
            stopped_children,
            pipeline.to_string(),
            jobs::JobState::Stopped(signal),
        ));

        let formatted = job.to_string();

        // The '\r' overwrites the ^Z that a terminal shows.
        let start = if shell.options().interactive {
            "\r"
        } else {
            ""
        };
        writeln!(params.stderr(shell), "{start}{formatted}")?;
    }

    Ok(result)
}

/// Says that a signal ended a program or subshell, as bash does for any but `INT` and `PIPE`: a
/// crash would otherwise leave nothing but its status.
fn report_ended_by(
    signal: i32,
    command: &ast::Command,
    shell: &Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
) {
    if let Some(description) = crate::signals::describe(signal)
        && let Some(mut stderr) = params.try_stderr(shell)
    {
        let _ = writeln!(stderr, "{description}: {command}");
    }
}

#[async_trait::async_trait]
impl<SE: extensions::ShellExtensions> ExecuteInPipeline<SE> for ast::Command {
    async fn execute_in_pipeline(
        &self,
        mut pipeline_context: PipelineExecutionContext<'_, SE>,
        mut params: ExecutionParameters,
    ) -> Result<ExecutionSpawnResult, error::Error> {
        if pipeline_context.shell.options().do_not_execute_commands {
            return Ok(ExecutionSpawnResult::Completed(ExecutionResult::success()));
        }

        // Updates the shell with information about the currently executing command.
        pipeline_context.shell.set_current_cmd(self);

        match self {
            Self::Simple(simple) => simple.execute_in_pipeline(pipeline_context, params).await,
            Self::Compound(compound, redirects) => {
                // Set up any additional redirects.
                if let Some(redirects) = redirects {
                    for redirect in &redirects.0 {
                        if let Err(e) =
                            setup_redirect(&mut pipeline_context.shell, &mut params, redirect).await
                        {
                            if e.is_fatal() {
                                return Err(e);
                            }

                            writeln!(params.stderr(&pipeline_context.shell), "error: {e}")?;
                            return Ok(ExecutionSpawnResult::NotRun(
                                ExecutionResult::general_error(),
                            ));
                        }
                    }
                }

                match pipeline_context.shell {
                    // An owned shell is a discarded clone, so this stage can run asynchronously.
                    // That lets the pipeline start readers before writers fill the pipe.
                    commands::ShellForCommand::OwnedShell { target, .. } => {
                        let task = spawn_compound_in_subshell(*target, compound.clone(), params);
                        Ok(ExecutionSpawnResult::StartedTask(task.await))
                    }
                    commands::ShellForCommand::ParentShell(shell) => {
                        match compound.execute(shell, &params).await {
                            Ok(result) => Ok(result.into()),
                            Err(error) => Err(shell.reported_to(&params, error)),
                        }
                    }
                }
            }
            Self::Function(func) => Ok(func
                .execute(&mut pipeline_context.shell, &params)
                .await?
                .into()),
        }
    }
}

enum WhileOrUntil {
    While,
    Until,
}

#[async_trait::async_trait]
impl Execute for ast::CompoundCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        match self {
            Self::BraceGroup(ast::BraceGroupCommand { list, .. }) => {
                list.execute(shell, params).await
            }
            Self::Subshell(ast::SubshellCommand { list, .. }) => {
                // Clone off a new subshell, and run the body of the subshell there.
                // TODO(source-info): Do we need to reset the line number?
                let mut subshell = shell.clone();
                subshell.leave_loops();
                subshell.jobs_mut().forget_inherited();

                // Handle errors within the subshell context to prevent fatal errors
                // from propagating to the parent shell.
                let signals = Arc::clone(subshell.signals());
                let mut waiting = shell.signals().wait_for_children();
                let result = signals.run(list.execute(&mut subshell, params)).await;
                let result = subshell.end_subshell(result, params).await;
                waiting.child_ended(result.ended_by);
                shell.note_child_ended();
                Ok(result)
            }
            Self::ForClause(f) => f.execute(shell, params).await,
            Self::SelectClause(s) => s.execute(shell, params).await,
            Self::CaseClause(c) => c.execute(shell, params).await,
            Self::IfClause(i) => i.execute(shell, params).await,
            Self::WhileClause(w) => (WhileOrUntil::While, w).execute(shell, params).await,
            Self::UntilClause(u) => (WhileOrUntil::Until, u).execute(shell, params).await,
            Self::Arithmetic(a) => a.execute(shell, params).await,
            Self::ArithmeticForClause(a) => a.execute(shell, params).await,
            Self::Coprocess(c) => c.execute(shell, params).await,
            Self::ExtendedTest(e) => {
                shell.note_command(self);
                if let Some(result) = shell.run_debug_trap(params).await? {
                    return Ok(result);
                }
                let value = extendedtests::eval_extended_test_expr(&e.expr, shell, params).await;
                if let Err(err) = &value
                    && matches!(err.kind(), error::ErrorKind::InvalidRegexError(..))
                {
                    let _ = shell.display_error(&mut params.stderr(shell), err);
                    return Ok(ExecutionExitCode::InvalidUsage.into());
                }
                Ok(match report_evaluation(shell, params, value)? {
                    Some(true) => ExecutionResult::success(),
                    Some(false) | None => ExecutionResult::general_error(),
                })
            }
        }
    }
}

#[async_trait::async_trait]
impl Execute for ast::CoprocessCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        if shell.options().do_not_execute_commands {
            return Ok(ExecutionResult::success());
        }

        // Resolve the name of the variable that will receive the coprocess's file descriptors.
        let name = self
            .name
            .as_ref()
            .map_or(Cow::Borrowed("COPROC"), |w| Cow::Owned(w.to_string()));

        if !valid_variable_name(&name) {
            writeln!(
                params.stderr(shell),
                "coproc {name}: not a valid identifier"
            )?;
            return Ok(ExecutionExitCode::GeneralError.into());
        }

        // Set up the pipes that we'll use to communicate with the coprocess.
        let (stdin_reader, stdin_writer) = sys::pipes::pipe()?;
        let (stdout_reader, stdout_writer) = sys::pipes::pipe()?;

        // Allocate new fds in the (parent) shell for the read end of the coprocess's stdout
        // and the write end of the coprocess's stdin.
        let stdout_fd = shell.open_files_mut().add(stdout_reader.into())?;
        let stdin_fd = shell.open_files_mut().add(stdin_writer.into())?;

        // Crete a subshell that the coprocess will own and run in.
        let mut child_shell = shell.clone();
        child_shell.options_mut().interactive = false;
        child_shell.leave_loops();
        child_shell.jobs_mut().forget_inherited();
        child_shell.open_files_mut().remove_fd(stdout_fd);
        child_shell.open_files_mut().remove_fd(stdin_fd);
        if !shell.options().enable_job_control {
            child_shell.traps_mut().ignore_interrupts();
        }

        // Setup redirection for the coprocess's shell's stdin/stdout.
        let mut child_params = params.clone();
        child_params
            .open_files
            .set_fd(OpenFiles::STDIN_FD, stdin_reader.into());
        child_params
            .open_files
            .set_fd(OpenFiles::STDOUT_FD, stdout_writer.into());

        let body = self.body.clone();
        let command_line = self.to_string();
        let signals = Arc::clone(child_shell.signals());
        signals.stands_apart();
        let job_signals = Arc::clone(&signals);
        let parent_signals = Arc::clone(shell.signals());
        let job = async move {
            let end_params = child_params.clone();
            let pipeline_context = PipelineExecutionContext {
                shell: commands::ShellForCommand::ParentShell(&mut child_shell),
                process_group_id: None,
            };
            let result = signals
                .run(async {
                    let spawn_result = body
                        .execute_in_pipeline(pipeline_context, child_params)
                        .await?;
                    Ok(spawn_result.wait().await?.into())
                })
                .await;
            let result = child_shell.end_subshell(result, &end_params).await;
            parent_signals.send(TrapSignal::Signal(sys::signal::Signal::SIGCHLD));
            Ok(result)
        };
        let join_handle = shell
            .task_spawner()
            .spawn_job(job, shell, &command_line, &job_signals);

        shell.jobs_mut().add_as_current(jobs::Job::new(
            [jobs::JobTask::Internal(join_handle)],
            command_line,
            jobs::JobState::Running,
        ));

        // Fill out the fd variable.
        let arr_value = ShellValue::from(vec![stdout_fd.to_string(), stdin_fd.to_string()]);
        shell
            .env_mut()
            .set_global(name.clone(), ShellVariable::new(arr_value))?;

        // Set the process ID for the coprocess in a separate variable with the _PID suffix.
        let pid = shell.jobs().last_background_id().await;
        let pid_name = format!("{name}_PID");
        shell.env_mut().set_global(
            pid_name,
            ShellVariable::new(pid.map_or_else(String::new, |pid| pid.to_string())),
        )?;

        Ok(ExecutionResult::success())
    }
}

#[async_trait::async_trait]
impl Execute for ast::ForClauseCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let mut result = ExecutionResult::success();
        let expanded_values = loop_values(self, shell, params).await?;

        let mut shell = shell.enter_loop();
        let shell = &mut *shell;
        for value in expanded_values {
            shell.note_command(self.header());
            let skipped = shell.run_debug_trap(params).await?;
            result = if let Some(skipped) = skipped {
                if skipped.is_normal_flow() {
                    result = ExecutionResult::general_error();
                    continue;
                }
                skipped
            } else {
                if shell.options().print_commands_and_arguments {
                    shell.trace_command(params, self.header().to_string()).await;
                }

                if !set_loop_variable(self, shell, params, value).await? {
                    result = ExecutionResult::general_error();
                    break;
                }

                self.body.list.execute(shell, params).await?
            };
            if result.is_return_or_exit() {
                break;
            }

            let is_break = result.is_break();

            result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();

            if is_break || result.is_continue() {
                break;
            }
        }

        shell.set_last_exit_status(result.exit_code.into());
        Ok(result)
    }
}

/// Expands what a `for` or `select` clause goes through: its words, or without any the
/// positional parameters.
async fn loop_values(
    clause: &ast::ForClauseCommand,
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
) -> Result<Vec<String>, error::Error> {
    match &clause.values {
        Some(words) => expand_words(shell, params, words).await,
        None => Ok(shell.current_shell_args().to_vec()),
    }
}

/// Sets the variable of a `for` or `select` clause. Returns whether that worked; if not, it has
/// said why, and the clause ends.
///
/// # Arguments
///
/// * `clause` - The clause.
/// * `shell` - The shell.
/// * `params` - The clause's parameters.
/// * `value` - The variable's value.
async fn set_loop_variable(
    clause: &ast::ForClauseCommand,
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    value: String,
) -> Result<bool, error::Error> {
    // The loop has a name reference refer to each value in turn.
    let name = clause.variable_name.as_str();
    let reference = shell.env().last_reference(name).map(str::to_owned);
    let set = if let Some(reference) = reference {
        places::refer(shell, &reference, &value)
    } else {
        places::assign(shell, params, name, None, ShellValueLiteral::Scalar(value)).await
    };
    if let Err(err) = &set {
        writeln!(params.stderr(shell), "error: {err}")?;
    }
    Ok(set.is_ok())
}

#[async_trait::async_trait]
impl Execute for ast::SelectClauseCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let clause = &self.0;
        if shell.options().print_commands_and_arguments {
            shell.trace_command(params, self.header().to_string()).await;
        }
        shell.note_command(self.header());
        if let Some(result) = shell.run_debug_trap(params).await? {
            return Ok(result);
        }

        let choices = loop_values(clause, shell, params).await?;
        if choices.is_empty() {
            return Ok(ExecutionResult::success());
        }

        let mut shell = shell.enter_loop();
        let shell = &mut *shell;
        let mut result;
        let mut shows_menu = true;
        loop {
            let Some(choice) = crate::menu::ask(shell, params, &choices, shows_menu).await? else {
                // The input ended.
                writeln!(params.stdout(shell))?;
                result = ExecutionResult::general_error();
                break;
            };
            let choice = ShellValueLiteral::Scalar(choice);
            let assigned = places::assign(shell, params, &clause.variable_name, None, choice).await;
            if let Err(err) = assigned {
                let _ = shell.display_error(&mut params.stderr(shell), &err);
                result = ExecutionResult::general_error();
                break;
            }

            result = clause.body.list.execute(shell, params).await?;
            if result.is_return_or_exit() {
                break;
            }

            let is_break = result.is_break();
            result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();
            if is_break || result.is_continue() {
                break;
            }

            // The body has the menu shown again by emptying the answer.
            shows_menu = shell.env_str("REPLY").is_some_and(|reply| reply.is_empty());
        }

        shell.set_last_exit_status(result.exit_code.into());
        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::CaseClauseCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        shell.note_command(format_args!("case {} in ", self.value));
        if let Some(result) = shell.run_debug_trap(params).await? {
            return Ok(result);
        }

        // N.B. One would think it makes sense to trace the expanded value being switched
        // on, but that's not it.
        if shell.options().print_commands_and_arguments {
            shell
                .trace_command(params, std::format!("case {} in", self.value))
                .await;
        }

        let expanded_value = expansion::basic_expand_word(shell, params, &self.value).await?;
        let mut result: ExecutionResult = ExecutionResult::success();
        let mut force_execute_next_case = false;

        for case in &self.cases {
            if force_execute_next_case {
                force_execute_next_case = false;
            } else {
                let mut matches = false;
                for pattern in &case.patterns {
                    let expanded_pattern = expansion::basic_expand_pattern(shell, params, pattern)
                        .await?
                        .set_extended_globbing(shell.options().extended_globbing)
                        .set_case_insensitive(shell.options().case_insensitive_conditionals);

                    if expanded_pattern.exactly_matches(expanded_value.as_str())? {
                        matches = true;
                        break;
                    }
                }

                if !matches {
                    continue;
                }
            }

            result = if let Some(case_cmd) = &case.cmd {
                case_cmd.execute(shell, params).await?
            } else {
                ExecutionResult::success()
            };

            // Check for early return (return/exit) or loop control flow (break/continue)
            if !result.is_normal_flow() {
                break;
            }

            match case.post_action {
                ast::CaseItemPostAction::ExitCase => break,
                ast::CaseItemPostAction::UnconditionallyExecuteNextCaseItem => {
                    force_execute_next_case = true;
                }
                ast::CaseItemPostAction::ContinueEvaluatingCases => (),
            }
        }

        shell.set_last_exit_status(result.exit_code.into());

        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::IfClauseCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        // Execute condition with errexit suppressed
        let mut condition_params = params.clone();
        condition_params.suppress_errexit = true;
        let condition = self.condition.execute(shell, &condition_params).await?;

        // Check if the condition itself resulted in non-normal control flow.
        if !condition.is_normal_flow() {
            return Ok(condition);
        }

        if condition.is_success() {
            return self.then.execute(shell, params).await;
        }

        if let Some(elses) = &self.elses {
            for else_clause in elses {
                match &else_clause.condition {
                    Some(else_condition) => {
                        let else_condition_result =
                            else_condition.execute(shell, &condition_params).await?;

                        // Check if the elif condition caused non-normal control flow.
                        if !else_condition_result.is_normal_flow() {
                            return Ok(else_condition_result);
                        }

                        if else_condition_result.is_success() {
                            return else_clause.body.execute(shell, params).await;
                        }
                    }
                    None => {
                        return else_clause.body.execute(shell, params).await;
                    }
                }
            }
        }

        // If we got down here, then no branch was taken; we make sure to
        // reset the last exit status to success and then return success.
        let result = ExecutionResult::success();
        shell.set_last_exit_status(result.exit_code.into());

        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for (WhileOrUntil, &ast::WhileOrUntilClauseCommand) {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let is_while = match self.0 {
            WhileOrUntil::While => true,
            WhileOrUntil::Until => false,
        };
        let test_condition = &self.1.0;
        let body = &self.1.1;

        let mut result = ExecutionResult::success();

        // Execute loop condition with errexit suppressed
        let mut condition_params = params.clone();
        condition_params.suppress_errexit = true;

        let mut shell = shell.enter_loop();
        let shell = &mut *shell;
        loop {
            let condition_result = test_condition.execute(shell, &condition_params).await?;

            // Update status for condition
            shell.set_last_exit_status(condition_result.exit_code.into());

            if !condition_result.is_normal_flow() {
                result = condition_result;

                // If the condition has break/continue, the while/until loop itself
                // consumes one level. We need to decrement the level before returning.
                result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();
                break;
            }

            if condition_result.is_success() != is_while {
                break;
            }

            result = body.list.execute(shell, params).await?;
            if result.is_return_or_exit() {
                break;
            }

            let is_break = result.is_break();

            result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();

            if is_break || result.is_continue() {
                break;
            }
        }

        shell.set_last_exit_status(result.exit_code.into());
        Ok(result)
    }
}

/// Reports an error in the arithmetic of a command (`((…))`, `[[ … -eq … ]]`), which as in bash
/// just fails then; any other error is returned.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The command's parameters.
/// * `value` - What was evaluated.
fn report_evaluation<T>(
    shell: &Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    value: Result<T, error::Error>,
) -> Result<Option<T>, error::Error> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(err) if matches!(err.kind(), error::ErrorKind::EvalError(_)) && !err.is_fatal() => {
            let _ = shell.display_error(&mut params.stderr(shell), &err);
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

#[async_trait::async_trait]
impl Execute for ast::ArithmeticCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        shell.note_command(format_args!("(({}))", self.expr));
        if let Some(result) = shell.run_debug_trap(params).await? {
            return Ok(result);
        }
        let value = self.expr.eval(shell, params, true).await;
        let result = match report_evaluation(shell, params, value)? {
            None | Some(0) => ExecutionResult::general_error(),
            Some(_) => ExecutionResult::success(),
        };

        shell.set_last_exit_status(result.exit_code.into());

        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::ArithmeticForClauseCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let mut result = ExecutionResult::success();
        if let Some(initializer) = &self.initializer {
            shell.note_command(format_args!("(({initializer}))"));
            match shell.run_debug_trap(params).await? {
                Some(result) if !result.is_normal_flow() => return Ok(result),
                Some(_) => (),
                None => {
                    let value = initializer.eval(shell, params, true).await;
                    if report_evaluation(shell, params, value)?.is_none() {
                        return Ok(ExecutionResult::general_error());
                    }
                }
            }
        }

        let mut shell = shell.enter_loop();
        let shell = &mut *shell;
        loop {
            if let Some(condition) = &self.condition {
                shell.note_command(format_args!("(({condition}))"));
                if let Some(skipped) = shell.run_debug_trap(params).await? {
                    result = skipped;
                    result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();
                    break;
                }
                // An empty condition (e.g., `for (( ; ; ))`) means "always true".
                if !condition.value.is_empty() {
                    let value = condition.eval(shell, params, true).await;
                    match report_evaluation(shell, params, value)? {
                        Some(0) => break,
                        Some(_) => (),
                        None => {
                            result = ExecutionResult::general_error();
                            break;
                        }
                    }
                }
            }

            result = self.body.list.execute(shell, params).await?;
            if result.is_return_or_exit() {
                break;
            }

            let is_break = result.is_break();

            result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();

            if is_break || result.is_continue() {
                break;
            }

            if let Some(updater) = &self.updater {
                shell.note_command(format_args!("(({updater}))"));
                if let Some(skipped) = shell.run_debug_trap(params).await? {
                    if skipped.is_normal_flow() {
                        continue;
                    }
                    result = skipped;
                    result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();
                    break;
                }
                let value = updater.eval(shell, params, true).await;
                if report_evaluation(shell, params, value)?.is_none() {
                    result = ExecutionResult::general_error();
                    break;
                }
            }
        }

        shell.set_last_exit_status(result.exit_code.into());
        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::FunctionDefinition {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let func_name = self.fname.value.clone();

        // In POSIX mode, function names can't shadow special builtins.
        if shell.options().posix_mode
            && shell
                .builtins()
                .get(&func_name)
                .is_some_and(|r| r.is_special())
        {
            return Err(
                error::Error::from(error::ErrorKind::FunctionNameShadowsSpecialBuiltin {
                    name: func_name,
                })
                .into_fatal(),
            );
        }

        // The function definition's source context should be the same as the current frame
        // so we directly pass that through.
        let source_info = shell
            .call_stack()
            .current_frame()
            .map_or_else(crate::SourceInfo::default, |frame| {
                frame.adjusted_source_info()
            });
        let result = match shell.define_func(func_name, self.clone(), &source_info) {
            Ok(()) => ExecutionResult::success(),
            Err(error) => {
                let _ = shell.display_error(&mut params.stderr(shell), &error);
                ExecutionResult::general_error()
            }
        };
        shell.set_last_exit_status(result.exit_code.into());

        Ok(result)
    }
}

#[async_trait::async_trait]
#[allow(clippy::too_many_lines)]
impl<SE: extensions::ShellExtensions> ExecuteInPipeline<SE> for ast::SimpleCommand {
    async fn execute_in_pipeline(
        &self,
        mut context: PipelineExecutionContext<'_, SE>,
        mut params: ExecutionParameters,
    ) -> Result<ExecutionSpawnResult, error::Error> {
        let prefix_iter = self.prefix.as_ref().map(|s| s.0.iter()).unwrap_or_default();
        let suffix_iter = self.suffix.as_ref().map(|s| s.0.iter()).unwrap_or_default();
        let cmd_name_items = self
            .word_or_name
            .as_ref()
            .map(|won| CommandPrefixOrSuffixItem::Word(won.clone()));

        let mut assignments = vec![];
        let mut args: Vec<CommandArg> = vec![];
        let mut redirects = vec![];
        let mut command_takes_assignments = false;

        // Capture the status change count before expansion, so we can detect
        // if expansion (e.g., command substitution) set an exit status.
        let status_change_count_before_expansion = context.shell.last_exit_status_change_count();

        for item in prefix_iter.chain(cmd_name_items.iter()).chain(suffix_iter) {
            match item {
                // They come after every expansion, wherever they're written.
                CommandPrefixOrSuffixItem::IoRedirect(redirect) => redirects.push(redirect),
                CommandPrefixOrSuffixItem::ProcessSubstitution(kind, subshell_command) => {
                    let (installed_fd_num, substitution_file) = setup_process_substitution(
                        &context.shell,
                        &params,
                        kind,
                        subshell_command,
                    )?;

                    params
                        .open_files
                        .set_fd(installed_fd_num, substitution_file);

                    args.push(CommandArg::String(std::format!(
                        "/dev/fd/{installed_fd_num}"
                    )));
                }
                CommandPrefixOrSuffixItem::AssignmentWord(assignment, word) => {
                    if args.is_empty() {
                        // If we haven't yet seen any arguments, then this must be a proper
                        // scoped assignment. Add it to the list we're accumulating.
                        assignments.push(assignment);
                    } else {
                        if command_takes_assignments {
                            // This looks like an assignment, and the command being invoked is a
                            // well-known builtin that takes arguments that need to function like
                            // assignments (but which are processed by the builtin).
                            let expanded =
                                expand_assignment(&mut context.shell, &params, assignment).await?;
                            args.push(CommandArg::Assignment(expanded));
                        } else {
                            // This *looks* like an assignment, but it's really a string we should
                            // fully treat as a regular looking
                            // argument.
                            let mut next_args = expansion::full_expand_and_split_word(
                                &mut context.shell,
                                &params,
                                word,
                            )
                            .await?
                            .into_iter()
                            .map(CommandArg::String)
                            .collect();
                            args.append(&mut next_args);
                        }
                    }
                }
                CommandPrefixOrSuffixItem::Word(arg) => {
                    let next_args =
                        expansion::full_expand_and_split_word(&mut context.shell, &params, arg)
                            .await?;

                    if args.is_empty() {
                        if let Some(cmd_name) = next_args.first() {
                            // Check if we're going to be invoking a special declaration builtin.
                            // That will change how we parse and process args.
                            let builtin = context.shell.builtins().get(cmd_name.as_str());
                            command_takes_assignments = builtin.is_some_and(|r| {
                                r.is_enabled()
                                    && r.declaration_role() == builtins::DeclarationRole::Utility
                            });
                        }
                    }

                    let mut next_args = next_args.into_iter().map(CommandArg::String).collect();
                    args.append(&mut next_args);
                }
            }
        }

        // If we have a command, then execute it.
        if let Some(CommandArg::String(cmd_name)) = args.first() {
            let cmd_name = cmd_name.clone();
            let mut stderr = params.try_stderr(&context.shell);

            let (owned_shell, parent_shell) = match context.shell {
                commands::ShellForCommand::ParentShell(shell) => (None, shell),
                commands::ShellForCommand::OwnedShell { target, parent } => (Some(target), parent),
            };
            let in_owned_shell = owned_shell.is_some();

            let shell = if let Some(owned_shell) = owned_shell {
                commands::ShellForCommand::OwnedShell {
                    target: owned_shell,
                    parent: parent_shell,
                }
            } else {
                commands::ShellForCommand::ParentShell(parent_shell)
            };

            let context = PipelineExecutionContext {
                shell,
                process_group_id: context.process_group_id,
            };

            let command = execute_command(
                context,
                params,
                cmd_name,
                &assignments,
                &redirects,
                args,
                &mut stderr,
            );
            match command.await {
                Ok(result) => Ok(result),
                // In a shell of its own, as an expansion error in a prefix
                // assignment is, an error ends the stage alone.
                Err(err) if in_owned_shell => {
                    parent_shell.report_error(stderr, &err);
                    Ok(ExecutionResult::from(ExecutionExitCode::from(&err)).into())
                }
                Err(err) if err.abandons_command() => {
                    parent_shell.report_error(stderr, &err);
                    Err(err.reported())
                }
                Err(err) => {
                    parent_shell.report_error(stderr, &err);

                    let result = err.into_result(parent_shell);
                    Ok(result.into())
                }
            }
        } else {
            // No command to run; assignments must be applied to this shell.
            for assignment in assignments {
                // Apply the assignment. Don't mark as fatal - let errors be handled
                // at the program level so multiple complete_commands can execute independently.
                apply_assignment(
                    assignment,
                    &mut context.shell,
                    &params,
                    false,
                    None,
                    EnvironmentScope::Global,
                )
                .await?;
            }

            // The redirections may still fail, with the variables set.
            let is_redirected = redirects.is_empty()
                || Box::pin(redirect_nothing(
                    &mut context.shell,
                    &mut params,
                    &redirects,
                ))
                .await?;
            if !is_redirected {
                return Ok(ExecutionResult::general_error().into());
            }

            // Assignment-only statements clear $_ (set to empty string).
            // This matches bash behavior where assignments don't have a "last
            // argument".
            context.shell.update_last_arg_variable(None);

            // We need to set the last exit status to indicate assignment success,
            // but only if there was no status set during expansion. We use the
            // status count captured before expansion to detect if command
            // substitution (or other expansion) set an exit status.
            if status_change_count_before_expansion == context.shell.last_exit_status_change_count()
            {
                context.shell.set_last_exit_status(0);
            }

            // Return the last exit status we have; in some cases, an expansion
            // might result in a non-zero exit status stored in the shell.
            Ok(ExecutionResult::new(context.shell.last_exit_status()).into())
        }
    }
}

/// Sets up redirections that stand without a command, as [`redirect_all`] does.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The parameters that get the files.
/// * `redirects` - The redirections.
async fn redirect_nothing(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &mut ExecutionParameters,
    redirects: &[&ast::IoRedirect],
) -> Result<bool, error::Error> {
    // As in bash, a variable that gets a descriptor's number is one of a subshell here.
    let assigns = |redirect: &&ast::IoRedirect| matches!(redirect, ast::IoRedirect::Assigned(..));
    if redirects.iter().any(assigns) {
        return redirect_all(&mut shell.clone(), params, redirects).await;
    }
    redirect_all(shell, params, redirects).await
}

/// Sets up a command's redirections, in order. Returns whether that worked; if not, it has said
/// why.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `params` - The command's parameters, which get the files.
/// * `redirects` - The redirections.
async fn redirect_all(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &mut ExecutionParameters,
    redirects: &[&ast::IoRedirect],
) -> Result<bool, error::Error> {
    for redirect in redirects {
        if let Err(e) = setup_redirect(shell, params, redirect).await {
            if e.is_fatal() || e.is_in_expansion() {
                return Err(e.abandoning_command());
            }
            writeln!(params.stderr(shell), "error: {e}")?;
            return Ok(false);
        }
    }
    Ok(true)
}

/// Returns whether a command runs in the shell itself: whether it's a function or a builtin.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `name` - The command's name.
fn runs_in_shell(shell: &Shell<impl extensions::ShellExtensions>, name: &str) -> bool {
    shell.funcs().get(name).is_some() || shell.builtins().get(name).is_some_and(|b| b.is_enabled())
}

/// Returns whether an error of a command's ends the shell: whether it's a special builtin of a
/// shell in POSIX mode.
///
/// # Arguments
///
/// * `shell` - The shell.
/// * `name` - The command's name.
fn ends_posix_shell(shell: &Shell<impl extensions::ShellExtensions>, name: &str) -> bool {
    let options = shell.options();
    options.posix_mode
        && !options.interactive
        && shell
            .builtins()
            .get(name)
            .is_some_and(|b| b.is_enabled() && b.is_special())
}

/// Runs a simple command whose words have been expanded.
///
/// # Arguments
///
/// * `context` - Where the command runs.
/// * `params` - Its parameters, without its redirections.
/// * `cmd_name` - Its name.
/// * `assignments` - The variables set for it.
/// * `redirects` - Its redirections.
/// * `args` - Its arguments, with its name.
/// * `stderr` - Gets the standard error to report a failure on.
async fn execute_command(
    context: PipelineExecutionContext<'_, impl extensions::ShellExtensions>,
    mut params: ExecutionParameters,
    cmd_name: String,
    assignments: &[&ast::Assignment],
    redirects: &[&ast::IoRedirect],
    args: Vec<CommandArg>,
    stderr: &mut Option<OpenFile>,
) -> Result<ExecutionSpawnResult, error::Error> {
    // Run the command in a new ephemeral environment scope, for its variable assignments.
    let mut scoped;
    let mut shell = match context.shell {
        commands::ShellForCommand::ParentShell(shell) => {
            // The scope is left however the command ends, even if it's cancelled.
            scoped = shell.enter_scope(EnvironmentScope::Command);
            commands::ShellForCommand::ParentShell(&mut scoped)
        }
        commands::ShellForCommand::OwnedShell { mut target, parent } => {
            // The command's shell is discarded after it runs, scope and all.
            target.env_mut().push_scope(EnvironmentScope::Command);
            commands::ShellForCommand::OwnedShell { target, parent }
        }
    };

    for assignment in assignments {
        // Ensure it's tagged as exported and created in the command scope.
        apply_assignment(
            assignment,
            &mut shell,
            &params,
            true,
            Some(EnvironmentScope::Command),
            EnvironmentScope::Command,
        )
        .await
        .map_err(error::Error::abandoning_command)?;
    }

    if shell.options().print_commands_and_arguments {
        shell
            .trace_command(
                &params,
                args.iter().map(|arg| arg.quote_for_tracing()).join(" "),
            )
            .await;
    }

    // The command's own variables aren't there yet for its redirections.
    if !redirects.is_empty() {
        let scope = shell.env_mut().take_command_scope();
        let mut is_redirected = redirect_all(&mut shell, &mut params, redirects).await;
        // A program's words are expanded in its own process.
        if let Err(err) = &is_redirected
            && !err.is_fatal()
            && !runs_in_shell(&shell, &cmd_name)
        {
            let _ = shell.display_error(&mut params.stderr(&shell), err);
            is_redirected = Ok(false);
        }
        if let Some(scope) = scope {
            shell.env_mut().put_back(scope);
        }
        if !is_redirected? {
            let mut result = ExecutionResult::general_error();
            if ends_posix_shell(&shell, &cmd_name) {
                result.next_control_flow = crate::ExecutionControlFlow::ExitShell;
            }
            return Ok(result.into());
        }
        *stderr = params.try_stderr(&shell);
    }

    // Construct the command struct.
    let mut cmd = commands::SimpleCommand::new(shell, params, cmd_name, args);
    cmd.process_group_id = context.process_group_id;

    // Execute
    // TODO(jobs): do we need to move self back to foreground on error here?
    cmd.execute().await
}

/// Expands the given words, with splitting enabled, yielding the fields they expand to.
async fn expand_words(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    words: impl IntoIterator<Item = impl AsRef<str>>,
) -> Result<Vec<String>, error::Error> {
    // N.B. Expansion needs `&mut shell`, so the words have to be expanded in sequence.
    let mut fields = vec![];
    for word in words {
        fields.extend(expansion::full_expand_and_split_word(shell, params, word).await?);
    }
    Ok(fields)
}

async fn expand_assignment(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    assignment: &ast::Assignment,
) -> Result<ast::Assignment, error::Error> {
    let value = expand_assignment_value(shell, params, &assignment.value).await?;
    Ok(ast::Assignment {
        name: basic_expand_assignment_name(shell, params, &assignment.name).await?,
        value,
        append: assignment.append,
        loc: assignment.loc.clone(),
    })
}

async fn basic_expand_assignment_name(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    name: &ast::AssignmentName,
) -> Result<ast::AssignmentName, error::Error> {
    match name {
        ast::AssignmentName::VariableName(name) => {
            let expanded = expansion::basic_expand_word(shell, params, name).await?;
            Ok(ast::AssignmentName::VariableName(expanded))
        }
        ast::AssignmentName::ArrayElementName(name, index) => {
            let expanded_name = expansion::basic_expand_word(shell, params, name).await?;
            let expanded_index = expansion::basic_expand_word(shell, params, index).await?;
            Ok(ast::AssignmentName::ArrayElementName(
                expanded_name,
                expanded_index,
            ))
        }
    }
}

async fn expand_assignment_value(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    value: &ast::AssignmentValue,
) -> Result<ast::AssignmentValue, error::Error> {
    let expanded = match value {
        ast::AssignmentValue::Scalar(s) => {
            let expanded_word = expansion::basic_expand_assignment_word(shell, params, s).await?;
            ast::AssignmentValue::Scalar(ast::Word::from(expanded_word))
        }
        ast::AssignmentValue::Array(arr) => {
            let expanded = places::expand_elements(shell, params, arr).await?;
            let elements = expanded.0.into_iter();
            ast::AssignmentValue::Array(
                elements
                    .map(|element| element.map(ast::Word::from))
                    .collect(),
            )
        }
    };

    Ok(expanded)
}

#[expect(clippy::too_many_lines)]
async fn apply_assignment(
    assignment: &ast::Assignment,
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    mut export: bool,
    required_scope: Option<EnvironmentScope>,
    creation_scope: EnvironmentScope,
) -> Result<(), error::Error> {
    // Figure out if we are trying to assign to a variable or assign to an element of an existing
    // array.
    let (written_name, subscript) = match &assignment.name {
        ast::AssignmentName::VariableName(name) => (name, None),
        ast::AssignmentName::ArrayElementName(name, index) => (name, Some(index.as_str())),
    };

    // Expand the values.
    let new_value = match &assignment.value {
        ast::AssignmentValue::Scalar(unexpanded_value) => {
            let value =
                expansion::basic_expand_assignment_word(shell, params, unexpanded_value).await?;
            ShellValueLiteral::Scalar(value)
        }
        ast::AssignmentValue::Array(unexpanded_values) => ShellValueLiteral::Array(
            places::expand_elements(shell, params, unexpanded_values).await?,
        ),
    };

    if shell.options().print_commands_and_arguments {
        let op = if assignment.append { "+=" } else { "=" };
        shell
            .trace_command(params, std::format!("{}{op}{new_value}", assignment.name))
            .await;
    }

    // A variable for one command is one of that name; any other assignment goes to what the name
    // stands for.
    let place = match shell.env().follow(written_name) {
        crate::env::Reached::Variable(target)
            if required_scope.is_some() && subscript.is_none() =>
        {
            Place::variable(target)
        }
        _ if required_scope.is_some() && subscript.is_none() => Place::variable(written_name),
        _ => places::find(shell, params, written_name, subscript).await?,
    };
    if place.is_unbound {
        return places::assign_at(shell, params, place, new_value);
    }
    let variable_name = &place.name;
    let array_index = place.key.clone();
    let target = Target::new(
        variable_name,
        shell.env().get_using_policy(variable_name, place.lookup),
    );
    let new_value = places::settle(shell, params, &target, new_value, assignment.append)?;
    if required_scope.is_none() && shell.assign_dynamic(&place, &new_value, assignment.append)? {
        return Ok(());
    }

    // Read option before taking mutable borrow on env.
    let export_variables_on_modification = shell.options().export_variables_on_modification;

    // Like bash, a variable for one command can't override a readonly one: report that and
    // skip this assignment. The command still runs.
    if required_scope.is_some()
        && shell
            .env()
            .get(variable_name.as_str())
            .is_some_and(|(_, var)| var.is_readonly())
    {
        let err = error::Error::from(error::ErrorKind::ReadonlyVariable(variable_name.clone()));
        if shell.options().posix_mode {
            return Err(err);
        }
        let _ = shell.display_error(&mut params.stderr(shell), &err);
        return Ok(());
    }

    // See if we can find an existing value associated with the variable. A variable for one
    // command (e.g. `FOO=1 cmd`) can only be one already set for that same command, in its
    // own scope -- not one set for a command it was called from.
    let lookup = required_scope.map_or(place.lookup, EnvironmentLookup::OnlyInCurrent);
    let existing_value = shell
        .env_mut()
        .get_mut_using_policy(variable_name.as_str(), lookup);
    if let Some(existing_value) = existing_value {
        if let Some(array_index) = array_index {
            match new_value {
                ShellValueLiteral::Scalar(s) => {
                    existing_value
                        .assign_at_index(array_index, s, assignment.append)
                        .map_err(|e| e.about(variable_name))?;
                }
                ShellValueLiteral::Array(_) => {
                    return Err(error::ErrorKind::AssigningListToArrayMember.into());
                }
            }
        } else {
            if !export
                && export_variables_on_modification
                && !matches!(new_value, ShellValueLiteral::Array(_))
            {
                export = true;
            }

            existing_value
                .assign(new_value, assignment.append)
                .map_err(|e| e.about(variable_name))?;
        }

        if export {
            existing_value.export();
        }

        // That's it!
        return Ok(());
    }

    // If we fell down here, then we need to add it.
    let new_value = if let Some(array_index) = array_index {
        match new_value {
            ShellValueLiteral::Scalar(s) => {
                let element = std::iter::once((Some(array_index), s));
                ShellValue::indexed_array_from_literals(element.collect())
            }
            ShellValueLiteral::Array(_) => {
                return Err(error::ErrorKind::AssigningListToArrayMember.into());
            }
        }
    } else {
        match new_value {
            ShellValueLiteral::Scalar(s) => {
                export = export || shell.options().export_variables_on_modification;

                // A new variable for a command (e.g. `FOO+=x cmd`) appends to the value the
                // variable has where it's visible, as that variable would (e.g. adding, for
                // an integer); the result is a plain string.
                let s = match shell.env().get(variable_name.as_str()) {
                    Some((_, visible)) if assignment.append => {
                        let mut appended = visible.clone();
                        appended.assign(ShellValueLiteral::Scalar(s), true)?;
                        appended.value().to_cow_str(shell).into_owned()
                    }
                    _ => s,
                };
                ShellValue::String(s)
            }
            ShellValueLiteral::Array(values) => ShellValue::indexed_array_from_literals(values),
        }
    };

    let mut new_var = ShellVariable::new(new_value);

    if export {
        new_var.export();
    }

    shell.env_mut().add(variable_name, new_var, creation_scope)
}

#[expect(clippy::too_many_lines)]
pub(crate) async fn setup_redirect(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &'_ mut ExecutionParameters,
    redirect: &ast::IoRedirect,
) -> Result<(), error::Error> {
    match redirect {
        ast::IoRedirect::Assigned(name, redirect) => {
            Box::pin(setup_assigned_redirect(shell, params, name, redirect)).await?;
        }

        ast::IoRedirect::OutputAndError(f, append) => {
            let mut expanded_fields =
                expansion::full_expand_and_split_word(shell, params, f).await?;
            if expanded_fields.len() != 1 {
                return Err(error::ErrorKind::InvalidRedirection.into());
            }

            let expanded_file_path = expanded_fields.remove(0);
            setup_redirect_output_and_error_to(shell, params, &expanded_file_path, *append)?;
        }

        ast::IoRedirect::File(specified_fd_num, kind, target) => {
            match target {
                ast::IoFileRedirectTarget::Filename(f) => {
                    let mut options = std::fs::File::options();

                    let mut expanded_fields =
                        expansion::full_expand_and_split_word(shell, params, f).await?;

                    if expanded_fields.len() != 1 {
                        return Err(error::ErrorKind::InvalidRedirection.into());
                    }

                    let expanded_file_path: PathBuf =
                        shell.absolute_path(Path::new(expanded_fields.remove(0).as_str()));

                    let default_fd_if_unspecified = get_default_fd_for_redirect_kind(kind);
                    match kind {
                        ast::IoFileRedirectKind::Read => {
                            options.read(true);
                        }
                        ast::IoFileRedirectKind::Write => {
                            if shell
                                .options()
                                .disallow_overwriting_regular_files_via_output_redirection
                            {
                                // First check to see if the path points to an existing regular
                                // file.
                                if !expanded_file_path.is_file() {
                                    options.create(true);
                                } else {
                                    options.create_new(true);
                                }
                                options.write(true);
                            } else {
                                options.create(true);
                                options.write(true);
                                options.truncate(true);
                            }
                        }
                        ast::IoFileRedirectKind::Append => {
                            options.create(true);
                            options.append(true);
                        }
                        ast::IoFileRedirectKind::ReadAndWrite => {
                            options.create(true);
                            options.read(true);
                            options.write(true);
                        }
                        ast::IoFileRedirectKind::Clobber => {
                            options.create(true);
                            options.write(true);
                            options.truncate(true);
                        }
                        ast::IoFileRedirectKind::DuplicateInput => {
                            options.read(true);
                        }
                        ast::IoFileRedirectKind::DuplicateOutput => {
                            options.create(true);
                            options.write(true);
                        }
                    }

                    let fd_num = specified_fd_num.unwrap_or(default_fd_if_unspecified);

                    let opened_file = shell
                        .open_file(&options, &expanded_file_path, params)
                        .map_err(|err| {
                            error::ErrorKind::RedirectionFailure(
                                expanded_file_path.to_string_lossy().to_string(),
                                crate::scripts::system_text(&err),
                            )
                        })?;

                    params.open_files.set_fd(fd_num, opened_file);
                }

                ast::IoFileRedirectTarget::Fd(fd) => {
                    let default_fd_if_unspecified = match kind {
                        ast::IoFileRedirectKind::DuplicateInput => 0,
                        ast::IoFileRedirectKind::DuplicateOutput => 1,
                        _ => {
                            return error::unimp("unexpected redirect kind");
                        }
                    };

                    let fd_num = specified_fd_num.unwrap_or(default_fd_if_unspecified);

                    if let Some(target_file) = params.try_fd(shell, *fd) {
                        params.open_files.set_fd(fd_num, target_file);
                    } else {
                        return Err(error::ErrorKind::BadFileDescriptor(*fd).into());
                    }
                }

                ast::IoFileRedirectTarget::Duplicate(word) => {
                    let default_fd_if_unspecified = match kind {
                        ast::IoFileRedirectKind::DuplicateInput => 0,
                        ast::IoFileRedirectKind::DuplicateOutput => 1,
                        _ => {
                            return error::unimp("unexpected redirect kind");
                        }
                    };

                    let fd_num = specified_fd_num.unwrap_or(default_fd_if_unspecified);

                    let mut expanded_fields =
                        expansion::full_expand_and_split_word(shell, params, word).await?;

                    if expanded_fields.len() != 1 {
                        return Err(error::ErrorKind::InvalidRedirection.into());
                    }

                    let mut expanded = expanded_fields.remove(0);

                    let dash = if expanded.ends_with('-') {
                        expanded.pop();
                        true
                    } else {
                        false
                    };

                    if expanded.is_empty() && dash {
                        // Close the specified fd. Ignore it if it's not valid.
                        params.open_files.remove_fd(fd_num);
                    } else if expanded.is_empty() {
                        // Nothing to do
                    } else if expanded.chars().all(|c: char| c.is_ascii_digit()) {
                        let source_fd_num = expanded
                            .parse::<ShellFd>()
                            .map_err(|_| error::ErrorKind::InvalidRedirection)?;

                        // Reference the same open file as the source fd (shared handle; no OS-level duplication).
                        let Some(target_file) = params.try_fd(shell, source_fd_num) else {
                            return Err(error::ErrorKind::BadFileDescriptor(source_fd_num).into());
                        };

                        // `n>&m-` moves the source fd.
                        if dash {
                            params.open_files.remove_fd(source_fd_num);
                        }
                        params.open_files.set_fd(fd_num, target_file);
                    } else if fd_num == 1 && !dash {
                        // Special case for compatibility: redirect stdout and stderr to the file
                        // given by `expanded`.
                        setup_redirect_output_and_error_to(
                            shell, params, &expanded, false, /* append? */
                        )?;
                    } else {
                        return Err(error::ErrorKind::InvalidRedirection.into());
                    }
                }

                ast::IoFileRedirectTarget::ProcessSubstitution(substitution_kind, subshell_cmd) => {
                    match kind {
                        ast::IoFileRedirectKind::Read
                        | ast::IoFileRedirectKind::Write
                        | ast::IoFileRedirectKind::Append
                        | ast::IoFileRedirectKind::ReadAndWrite
                        | ast::IoFileRedirectKind::Clobber => {
                            let (_, target_file) = setup_process_substitution(
                                shell,
                                params,
                                substitution_kind,
                                subshell_cmd,
                            )?;

                            let fd_num = specified_fd_num
                                .unwrap_or_else(|| get_default_fd_for_redirect_kind(kind));

                            params.open_files.set_fd(fd_num, target_file);
                        }
                        _ => return error::unimp("invalid process substitution"),
                    }
                }
            }
        }

        ast::IoRedirect::HereDocument(fd_num, io_here) => {
            // If not specified, default to stdin (fd 0).
            let fd_num = fd_num.unwrap_or(0);

            // Expand if required.
            let io_here_doc = if io_here.requires_expansion {
                expansion::basic_expand_heredoc_word(shell, params, &io_here.doc).await?
            } else {
                io_here.doc.flatten()
            };

            let f = setup_open_file_with_contents(io_here_doc.as_str())?;

            params.open_files.set_fd(fd_num, f);
        }

        ast::IoRedirect::HereString(fd_num, word) => {
            // If not specified, default to stdin (fd 0).
            let fd_num = fd_num.unwrap_or(0);

            let mut expanded_word = expansion::basic_expand_word(shell, params, word).await?;
            expanded_word.push('\n');

            let f = setup_open_file_with_contents(expanded_word.as_str())?;

            params.open_files.set_fd(fd_num, f);
        }
    }

    Ok(())
}

/// The lowest descriptor that the shell picks for a variable.
const FIRST_ASSIGNED_FD: ShellFd = 10;

/// Sets up a redirection whose descriptor a variable has: one like `{name}>&-` closes that
/// descriptor, any other gets a free one, whose number the variable gets. As in bash, that one
/// stays open after the command, unless `varredir_close` is set.
///
/// # Arguments
///
/// * `shell` - The shell instance.
/// * `params` - The execution parameters to modify.
/// * `name` - The variable.
/// * `redirect` - The redirection, without a descriptor.
async fn setup_assigned_redirect(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &mut ExecutionParameters,
    name: &ast::AssignmentName,
    redirect: &ast::IoRedirect,
) -> Result<(), error::Error> {
    if let ast::IoRedirect::File(_, _, ast::IoFileRedirectTarget::Duplicate(source)) = redirect
        && source.value == "-"
    {
        let value = ast::Word::from(std::format!("${{{name}}}"));
        let value = expansion::basic_expand_word(shell, params, &value).await?;
        let Ok(fd) = value.trim().parse::<ShellFd>() else {
            return Err(error::ErrorKind::AmbiguousRedirection(name.to_string()).into());
        };
        params.open_files.remove_fd(fd);
        return Ok(());
    }

    let Some(fd) = (FIRST_ASSIGNED_FD..openfiles::OpenFiles::MAX_FD)
        .find(|fd| params.try_fd(shell, *fd).is_none())
    else {
        return Err(error::ErrorKind::TooManyOpenFiles.into());
    };
    let mut numbered = redirect.clone();
    match &mut numbered {
        ast::IoRedirect::File(number, ..)
        | ast::IoRedirect::HereDocument(number, _)
        | ast::IoRedirect::HereString(number, _) => *number = Some(fd),
        ast::IoRedirect::OutputAndError(..) | ast::IoRedirect::Assigned(..) => {
            return Err(error::ErrorKind::InvalidRedirection.into());
        }
    }
    setup_redirect(shell, params, &numbered).await?;

    let assignment = ast::Assignment {
        name: name.clone(),
        value: ast::AssignmentValue::Scalar(ast::Word::from(fd.to_string())),
        append: false,
        loc: crate::SourceSpan::default(),
    };
    let assigned = apply_assignment(
        &assignment,
        shell,
        params,
        false,
        None,
        EnvironmentScope::Global,
    );
    if let Err(err) = assigned.await {
        params.open_files.remove_fd(fd);
        return Err(err);
    }

    if !shell.options().var_redir_close
        && let Some(file) = params.try_fd(shell, fd)
    {
        shell.keep_open_file(fd, file);
    }
    Ok(())
}

/// Sets up redirection of both stdout and stderr to the same file, given by `file_path`.
///
/// # Arguments
///
/// * `shell` - The shell instance.
/// * `params` - The execution parameters to modify.
/// * `file_path` - The path to the file to redirect output and error to.
/// * `append` - Whether to append. If `false`, the file will be truncated.
fn setup_redirect_output_and_error_to(
    shell: &Shell<impl extensions::ShellExtensions>,
    params: &mut ExecutionParameters,
    file_path: &str,
    append: bool,
) -> Result<(), error::Error> {
    let abs_file_path: PathBuf = shell.absolute_path(Path::new(file_path));

    let mut file_options = std::fs::File::options();
    file_options
        .create(true)
        .write(true)
        .truncate(!append)
        .append(append);

    let stdout_file = shell
        .open_file(&file_options, &abs_file_path, params)
        .map_err(|err| {
            error::ErrorKind::RedirectionFailure(
                file_path.to_owned(),
                crate::scripts::system_text(&err),
            )
        })?;

    let stderr_file = stdout_file.clone();

    params.open_files.set_fd(OpenFiles::STDOUT_FD, stdout_file);
    params.open_files.set_fd(OpenFiles::STDERR_FD, stderr_file);

    Ok(())
}

const fn get_default_fd_for_redirect_kind(kind: &ast::IoFileRedirectKind) -> ShellFd {
    match kind {
        ast::IoFileRedirectKind::Read => 0,
        ast::IoFileRedirectKind::Write => 1,
        ast::IoFileRedirectKind::Append => 1,
        ast::IoFileRedirectKind::ReadAndWrite => 0,
        ast::IoFileRedirectKind::Clobber => 1,
        ast::IoFileRedirectKind::DuplicateInput => 0,
        ast::IoFileRedirectKind::DuplicateOutput => 1,
    }
}

/// Returns whether a stage of a pipeline is the `jobs` command, by itself or after `command`.
///
/// # Arguments
///
/// * `stage` - The stage.
fn lists_jobs(stage: &ast::Command) -> bool {
    let ast::Command::Simple(command) = stage else {
        return false;
    };
    match command.word_or_name.as_ref().map(|word| word.value.as_str()) {
        Some("jobs") => true,
        Some("command") => command.suffix.as_ref().is_some_and(|suffix| {
            matches!(suffix.0.first(), Some(ast::CommandPrefixOrSuffixItem::Word(word)) if word.value == "jobs")
        }),
        _ => false,
    }
}

fn setup_process_substitution(
    shell: &Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    kind: &ast::ProcessSubstitutionKind,
    subshell_cmd: &ast::SubshellCommand,
) -> Result<(ShellFd, OpenFile), error::Error> {
    // TODO(execute): Don't execute synchronously!
    // Execute in a subshell.
    let mut subshell = shell.clone();

    // Set up execution parameters for the child execution.
    let mut child_params = params.clone();
    child_params.stay_in_process_group();

    // Set up pipe so we can connect to the command.
    let (reader, writer) = sys::pipes::pipe()?;
    let (reader, writer) = (reader.into(), writer.into());

    let target_file = match kind {
        ast::ProcessSubstitutionKind::Read => {
            child_params.open_files.set_fd(OpenFiles::STDOUT_FD, writer);
            reader
        }
        ast::ProcessSubstitutionKind::Write => {
            child_params.open_files.set_fd(OpenFiles::STDIN_FD, reader);
            writer
        }
    };

    // Asynchronously spawn off the subshell; we intentionally don't block on its
    // completion.
    let subshell_cmd = subshell_cmd.to_owned();
    let signals = Arc::clone(subshell.signals());
    signals.stands_apart();
    shell.task_spawner().spawn(async move {
        let result = signals
            .run(subshell_cmd.list.execute(&mut subshell, &child_params))
            .await;
        // Intentionally ignore the result of the subshell command.
        let _ = subshell.end_subshell(result, &child_params).await;
    });

    // Starting at 63 (a.k.a. 64-1)--and decrementing--look for an
    // available fd.
    let mut candidate_fd_num = 63;
    while params.open_files.contains_fd(candidate_fd_num) {
        candidate_fd_num -= 1;
        if candidate_fd_num == 0 {
            return error::unimp("no available file descriptors");
        }
    }

    Ok((candidate_fd_num, target_file))
}

/// Bytes a Windows anonymous pipe holds before a write waits for a reader.
// ast-grep-ignore: platform-cfg-outside-sys
#[cfg(windows)]
const WINDOWS_PIPE_BUFFER: usize = 4096;

fn setup_open_file_with_contents(contents: &str) -> Result<OpenFile, error::Error> {
    let (reader, mut writer) = sys::pipes::pipe()?;

    // Stand-ins in the text are written as the bytes they stand in for.
    let encoded = crate::rawbytes::encode(contents);
    let bytes: &[u8] = &encoded;

    // ast-grep-ignore: platform-cfg-outside-sys
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsFd as _;

        let len = i32::try_from(bytes.len())
            .map_err(|_err| error::Error::from(error::ErrorKind::TooMuchData))?;
        nix::fcntl::fcntl(reader.as_fd(), nix::fcntl::FcntlArg::F_SETPIPE_SZ(len))?;
    }

    // A Windows pipe holds 4 KiB, and nothing reads it until the command
    // starts, so a longer text is written by a thread of its own, which ends
    // once all is written or the read end is closed, read or not.
    // ast-grep-ignore: platform-cfg-outside-sys
    #[cfg(windows)]
    if bytes.len() > WINDOWS_PIPE_BUFFER {
        let owned = bytes.to_vec();
        std::thread::Builder::new()
            .name("here-document".into())
            .spawn(move || {
                let _ = writer.write_all(&owned);
            })?;
        return Ok(reader.into());
    }

    writer.write_all(bytes)?;
    drop(writer);

    Ok(reader.into())
}

// Sizes depend on the platform's types, so they're only checked where they were measured.
#[cfg(test)]
#[cfg(target_os = "linux")] // ast-grep-ignore: platform-cfg-outside-sys
#[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
mod tests {
    use super::*;
    use crate::{ProfileLoadBehavior, RcLoadBehavior};

    /// Every simple command allocates these futures, so keep them small. A rarely
    /// taken branch can grow one by a kilobyte if it holds a `Shell` across an
    /// `.await`, and clippy's `large_futures` can't see futures whose layout
    /// depends on `SE`. The limits leave room for compiler updates; if one is
    /// exceeded, find out why before raising it.
    #[tokio::test]
    async fn futures_for_a_simple_command_stay_small() -> anyhow::Result<()> {
        let mut shell = Shell::builder()
            .profile(ProfileLoadBehavior::Skip)
            .rc(RcLoadBehavior::Skip)
            .build()
            .await?;
        let params = shell.default_exec_params();

        let program = shell.parse_string("true")?;
        let list = &program.complete_commands[0];
        let and_or = &list.0[0].0;
        let pipeline = &and_or.first;
        let command = &pipeline.seq[0];
        let ast::Command::Simple(simple) = command else {
            anyhow::bail!("expected a simple command");
        };

        let mut sizes = vec![];
        let context = PipelineExecutionContext {
            shell: commands::ShellForCommand::ParentShell(&mut shell),
            process_group_id: None,
        };
        let future = simple.execute_in_pipeline(context, params.clone());
        sizes.push((
            "SimpleCommand::execute_in_pipeline",
            size_of_val(&*future),
            3072,
        ));
        drop(future);

        let context = PipelineExecutionContext {
            shell: commands::ShellForCommand::ParentShell(&mut shell),
            process_group_id: None,
        };
        let future = command.execute_in_pipeline(context, params.clone());
        sizes.push(("Command::execute_in_pipeline", size_of_val(&*future), 768));
        drop(future);

        let future = pipeline.execute(&mut shell, &params);
        sizes.push(("Pipeline::execute", size_of_val(&*future), 768));
        drop(future);

        let future = and_or.execute(&mut shell, &params);
        sizes.push(("AndOrList::execute", size_of_val(&*future), 256));
        drop(future);

        let future = list.execute(&mut shell, &params);
        sizes.push(("CompoundList::execute", size_of_val(&*future), 128));
        drop(future);

        for (name, size, limit) in sizes {
            assert!(
                size <= limit,
                "{name}'s future takes {size} bytes; the limit is {limit}"
            );
        }

        Ok(())
    }
}
