//! `jobs`, `wait`, `disown`, `logout` and `suspend`, as bash's. See `docs/file-tools.md`.

use std::io::Write;
use std::sync::Arc;

use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::jobs::{JobManager, JobState};
use brush_core::variables::ShellVariable;
use brush_core::{ExecutionControlFlow, ExecutionResult};
use brush_parser::ast;

use crate::background::{self, Look, Shape, Work};
use crate::engine::{Extensions, Shell};

/// The status of `wait` for a job that is not there.
const NO_JOB: u8 = 127;
/// How often `wait -n` looks at programs under job control.
const LOOK: std::time::Duration = std::time::Duration::from_millis(10);
const USAGE: u8 = 2;
/// The signal that has a stopped process go on.
const CONT: i32 = 18;

/// A job of the shell's list that is not yet waited for.
pub(crate) struct Row {
    /// Its place in [`JobManager::jobs`].
    place: usize,
    id: usize,
    /// Its command line.
    text: String,
    kind: Kind,
    /// The signal that stopped it, under job control: without it a shell does not hear of that.
    stopped_by: Option<i32>,
}

enum Kind {
    Work(Arc<Work>),
    /// Programs under job control.
    Programs,
    /// Such programs, now over.
    Over(Result<ExecutionResult, brush_core::Error>),
}

impl Row {
    fn is_over(&self) -> bool {
        match &self.kind {
            Kind::Work(work) => work.is_over(),
            Kind::Programs => false,
            Kind::Over(_) => true,
        }
    }

    fn is_stopped(&self) -> bool {
        self.stopped_by.is_some()
    }

    /// Whether `jobs` shows it: one that is over only with job control, or where the shell cannot have heard of its end before. @param control: whether there is job control.
    fn is_listed(&self, control: bool) -> bool {
        match &self.kind {
            Kind::Work(work) => control || !work.is_over() || work.is_new(),
            Kind::Programs => true,
            Kind::Over(_) => control,
        }
    }

    /// Whether it was over before another began. @param later: the other.
    fn is_before(&self, later: &Self) -> bool {
        matches!((&self.kind, &later.kind), (Kind::Work(work), Kind::Work(later)) if work.is_before(later))
    }
}

/// Takes jobs that are done with off the end of the shell's list, so that a later job can have their numbers. @param jobs: the list.
fn trim(jobs: &mut JobManager) {
    while let Some(job) = jobs.jobs.last_mut() {
        match background::look(job) {
            Look::Gone => {}
            Look::Work(work) if work.is_disowned() => {}
            _ => return,
        }
        jobs.jobs.pop();
    }
}

/// The jobs a shell knows, oldest first. One that is [`Kind::Over`] is off the list with this, for its result can be had once. @param shell: the shell.
fn rows(shell: &mut Shell) -> Vec<Row> {
    let control = shell.options().enable_job_control;
    let mut rows = Vec::new();
    for (place, job) in shell.jobs_mut().jobs.iter_mut().enumerate() {
        let mut stopped_by = None;
        let kind = match background::look(job) {
            Look::Work(work) if work.is_disowned() => continue,
            Look::Work(work) => {
                stopped_by = work.stopped_by().filter(|_| control && !work.is_over());
                Kind::Work(work)
            }
            Look::Programs => {
                stopped_by = if let JobState::Stopped(signal) = job.state { Some(signal) } else { None };
                Kind::Programs
            }
            Look::Over(result) => {
                job.state = JobState::Done;
                Kind::Over(result)
            }
            Look::Gone => continue,
        };
        rows.push(Row { place, id: job.id, text: job.command_line.clone(), kind, stopped_by });
    }
    rows
}

/// The jobs to list or signal: those a command substitution's parent had when it started, as in `$(jobs -p)`, and the shell's own. @param shell: the shell.
fn listed(shell: &mut Shell) -> Vec<Row> {
    let own = rows(shell);
    let control = shell.options().enable_job_control;
    let parent_s = shell.jobs().inherited().iter().filter_map(|job| {
        let work = background::work_of(&job.info).filter(|work| !work.is_over() && !work.is_disowned())?;
        let stopped_by = work.stopped_by().filter(|_| control);
        Some(Row { place: usize::MAX, id: job.id, text: job.command_line.clone(), kind: Kind::Work(work), stopped_by })
    });
    parent_s.chain(own).collect()
}

/// The places in `rows` of the current job, which `+` marks, and of the one before it: the newest, stopped ones first, as bash picks them. One that
/// was over when the current one began is not that. @param rows: the jobs.
fn current(rows: &[Row]) -> [Option<usize>; 2] {
    let mut newest: Vec<usize> = (0..rows.len()).collect();
    newest.sort_by_key(|&i| std::cmp::Reverse((rows[i].is_stopped(), rows[i].id)));
    let first = newest.first().copied();
    let before = newest.into_iter().skip(1).find(|&i| first.is_none_or(|first| !rows[i].is_before(&rows[first])));
    [first, before]
}

/// Finds the job that a job spec names, with or without its `%`; `Err` is what to say of an ambiguous one before "no such job".
/// @param rows: the jobs. @param spec: the job spec.
fn find(rows: &[Row], spec: &str) -> Result<Option<usize>, String> {
    let name = spec.strip_prefix('%').unwrap_or(spec);
    let [newest, before] = current(rows);
    let part = name.strip_prefix('?');
    // @param row: a job.
    let matches = |row: &Row| part.map_or_else(|| row.text.starts_with(name), |part| row.text.contains(part));
    match name {
        "" | "%" | "+" => return Ok(newest),
        "-" => return Ok(before.or(newest)),
        _ if name.bytes().all(|b| b.is_ascii_digit()) => {
            return Ok(name.parse().ok().and_then(|id: usize| rows.iter().position(|row| row.id == id)));
        }
        _ => {}
    }
    let mut found = (0..rows.len()).filter(|&i| matches(&rows[i]));
    match (found.next(), found.next()) {
        (Some(_), Some(_)) => Err(format!("{}: ambiguous job spec", part.unwrap_or(name))),
        (one, _) => Ok(one),
    }
}

/// The job `kill` is to signal. @param shell: the shell. @param spec: the job spec.
/// @returns its place in the list and its work, if it has any, or why there is none.
pub(crate) fn target(shell: &mut Shell, spec: &str) -> Result<(usize, Option<Arc<Work>>), String> {
    let rows = listed(shell);
    let missing = || format!("{spec}: no such job");
    let row = &rows[find(&rows, spec)?.ok_or_else(missing)?];
    match &row.kind {
        Kind::Work(work) => Ok((row.place, Some(Arc::clone(work)))),
        Kind::Programs => Ok((row.place, None)),
        Kind::Over(_) => Err(missing()),
    }
}

/// What `jobs` puts after a job's number. @param marks: from [`current`]. @param at: the job's place.
fn mark(marks: [Option<usize>; 2], at: usize) -> char {
    match marks {
        [Some(newest), _] if newest == at => '+',
        [_, Some(before)] if before == at => '-',
        _ => ' ',
    }
}

/// What a job is made of. @param shell: the shell, which knows its functions and built-ins. @param text: the job's command line.
pub(crate) fn shape<SE: brush_core::extensions::ShellExtensions>(shell: &brush_core::Shell<SE>, text: &str) -> Shape {
    let Ok(program) = shell.parse_string(text) else { return Shape::default() };
    let [ast::CompoundList(items)] = program.complete_commands.as_slice() else { return Shape::default() };
    let [ast::CompoundListItem(list, _)] = items.as_slice() else { return Shape::default() };
    // @param command: a step of the pipeline.
    let is_program = |command: &ast::Command| {
        let ast::Command::Simple(command) = command else { return false };
        command
            .word_or_name
            .as_ref()
            .is_some_and(|word| shell.funcs().get(&word.value).is_none() && crate::launch::is_process(shell, &word.value))
    };
    let plain = list.additional.is_empty() && list.first.seq.iter().all(is_program);
    Shape { programs: if plain { list.first.seq.len() } else { 0 } }
}

/// Declares a command: its type, what `help` says of it, and that it takes its arguments as they are.
/// @param $doc: the type's documentation. @param $name: the type. @param $what: the description.
macro_rules! command {
    ($(#[$doc:meta])* $name:ident, $what:literal) => {
        $(#[$doc])*
        pub struct $name {
            args: Vec<CommandArg>,
        }

        impl ParseArgs for $name {
            /// @param name: the command. @param content_type: what is asked for. @param _options: unused.
            fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
                Ok(match content_type {
                    ContentType::ShortDescription => format!("{name} - {}\n", $what),
                    _ => String::new(),
                })
            }

            /// @param invocation: the command line.
            fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
                Ok(Self { args: invocation.into_args() })
            }
        }
    };
}

command!(
    /// The `jobs` builtin.
    Jobs,
    "list jobs"
);
command!(
    /// The `wait` builtin.
    Wait,
    "wait for jobs and return their status"
);
command!(
    /// The `fg` builtin.
    Fg,
    "have a job go on, and wait for it"
);
command!(
    /// The `bg` builtin.
    Bg,
    "have a stopped job go on"
);
command!(
    /// The `disown` builtin.
    Disown,
    "take jobs off the shell's list"
);
command!(
    /// The `logout` builtin.
    Logout,
    "leave a login shell"
);
command!(
    /// The `suspend` builtin.
    Suspend,
    "stop the shell, where job control can start it again"
);

/// The options of a command line, as bash's own commands read them: up to the first argument that is none.
struct Options<'a> {
    set: String,
    /// What the option that takes a value got.
    value: Option<&'a str>,
    rest: &'a [&'a str],
}

impl<'a> Options<'a> {
    /// `Err` is what is wrong. @param args: the arguments. @param flags: the options. @param valued: the one that takes a value.
    fn read(args: &'a [&'a str], flags: &str, valued: Option<char>) -> Result<Self, String> {
        let mut read = Options { set: String::new(), value: None, rest: args };
        while let [first, after @ ..] = read.rest {
            let Some(letters) = first.strip_prefix('-').filter(|l| !l.is_empty()) else { break };
            read.rest = after;
            if letters == "-" {
                break;
            }
            for (at, letter) in letters.char_indices() {
                if valued == Some(letter) {
                    let attached = &letters[at + letter.len_utf8()..];
                    read.value = Some(match (attached, read.rest) {
                        ("", [value, after @ ..]) => {
                            read.rest = after;
                            value
                        }
                        ("", []) => return Err(format!("-{letter}: option requires an argument")),
                        _ => attached,
                    });
                    break;
                }
                if !flags.contains(letter) {
                    return Err(format!("-{letter}: invalid option"));
                }
                read.set.push(letter);
            }
        }
        Ok(read)
    }

    /// @param letter: an option.
    fn has(&self, letter: char) -> bool {
        self.set.contains(letter)
    }
}

/// A job as `jobs` shows it. @param id: its number. @param mark: from [`mark`]. @param pid: its ID, with a space after it, or nothing.
/// @param state: what it does. @param text: its command line.
fn line(id: usize, mark: char, pid: &str, state: &str, text: &str) -> String {
    format!("[{id}]{mark}  {pid}{state:<24}{text}")
}

/// What bash calls the end that a signal made. @param signal: the signal.
fn signal_text(signal: i32) -> String {
    let known = [
        (1, "Hangup"),
        (2, "Interrupt"),
        (3, "Quit"),
        (6, "Aborted"),
        (9, "Killed"),
        (13, "Broken pipe"),
        (14, "Alarm clock"),
        (15, "Terminated"),
    ];
    known.iter().find(|(number, _)| *number == signal).map_or_else(|| format!("Signal {signal}"), |(_, text)| (*text).to_owned())
}

/// What `jobs -l` calls a stop. @param signal: what stopped the job.
fn stop_text(signal: i32) -> &'static str {
    match signal {
        19 => "Stopped (signal)",
        21 => "Stopped (tty input)",
        22 => "Stopped (tty output)",
        _ => "Stopped",
    }
}

/// The status of a job that a signal ended or stopped. @param signal: the signal.
fn status_of(signal: i32) -> u8 {
    u8::try_from(128 + signal).unwrap_or(u8::MAX)
}

/// What bash calls the end of a job. @param status: its status. @param signal: what ended it, if a signal did.
fn ending(status: u8, signal: Option<i32>) -> String {
    match (signal, status) {
        (Some(signal), _) => signal_text(signal),
        (None, 0) => "Done".to_owned(),
        (None, status) => format!("Exit {status}"),
    }
}

/// Takes the status of a job that is over, and takes it off the list. One that could not run says why, and has status 1.
/// @param context: the running command. @param row: the job.
async fn settle(context: &mut ExecutionContext<'_, Extensions>, row: Row) -> u8 {
    let mut err = context.stderr();
    let shell = &mut *context.shell;
    let signal = if let Kind::Work(work) = &row.kind { work.ended_by() } else { None };
    let id = if let Kind::Work(work) = &row.kind { work.given_id() } else { None };
    let result = match (row.kind, shell.jobs_mut().jobs.get_mut(row.place)) {
        (Kind::Over(result), _) => result,
        (_, Some(job)) if signal.is_none() => job.wait().await,
        _ => Ok(ExecutionResult::success()),
    };
    if let Some(job) = shell.jobs_mut().jobs.get_mut(row.place)
        && !matches!(job.state, JobState::Stopped(_))
    {
        job.state = JobState::Done;
    }
    trim(shell.jobs_mut());
    let status = match (signal, result) {
        (Some(signal), _) => status_of(signal),
        (None, Ok(result)) => result.exit_code.into(),
        (None, Err(e)) => {
            let _ = writeln!(err, "{}: {}: {}", context.command_name, row.text, reason(&e));
            1
        }
    };
    if let Some(id) = id {
        shell.task_spawner().remember(id, status);
    }
    status
}

/// The innermost of an error's causes, for the outer ones say only what kind it is. @param e: the error.
fn reason(e: &dyn std::error::Error) -> String {
    e.source().map_or_else(|| e.to_string(), reason)
}

/// Waits until one of these jobs is over. @param rows: the jobs. @returns its place among them.
async fn first_over(rows: &[Row]) -> usize {
    let mut waits: Vec<_> = rows
        .iter()
        .map(|row| {
            Box::pin(async {
                match &row.kind {
                    Kind::Work(work) => work.finished().await,
                    Kind::Programs => std::future::pending().await,
                    Kind::Over(_) => {}
                }
            })
        })
        .collect();
    std::future::poll_fn(|cx| {
        let over = waits.iter_mut().position(|wait| wait.as_mut().poll(cx).is_ready());
        over.map_or(std::task::Poll::Pending, std::task::Poll::Ready)
    })
    .await
}

/// Says what is wrong with a command line. @param context: the running command. @param why: the reason. @param usage: how it is used.
fn misused(context: &ExecutionContext<'_, Extensions>, why: &str, usage: &str) -> ExecutionResult {
    let name = &context.command_name;
    let _ = writeln!(context.stderr(), "{name}: {why}\n{name}: usage: {usage}");
    ExecutionResult::new(USAGE)
}

/// Finds the job an argument names, or says that there is none. @param context: the running command. @param rows: the jobs. @param spec: the job spec.
fn named(context: &ExecutionContext<'_, Extensions>, rows: &[Row], spec: &str) -> Option<usize> {
    let name = &context.command_name;
    let found = find(rows, spec);
    if let Err(why) = &found {
        let _ = writeln!(context.stderr(), "{name}: {why}");
    }
    let ambiguous = found.is_err();
    let found = found.ok().flatten();
    if found.is_none() && !(ambiguous && name == "wait") {
        let spec = if spec.is_empty() { "current" } else { spec };
        let _ = writeln!(context.stderr(), "{name}: {spec}: no such job");
    }
    found
}

/// The ID of a job's process, or the number that stands for one. @param shell: the shell. @param row: the job.
async fn id_of(shell: &Shell, row: &Row) -> i64 {
    match &row.kind {
        Kind::Work(work) => work.id().await,
        _ => shell.jobs().jobs.get(row.place).and_then(brush_core::jobs::Job::process_group_id).map_or(0, i64::from),
    }
}

/// The job with this ID. @param shell: the shell. @param rows: the jobs. @param pid: the ID.
async fn with_id(shell: &Shell, rows: &[Row], pid: i64) -> Option<usize> {
    for (at, row) in rows.iter().enumerate() {
        if id_of(shell, row).await == pid {
            return Some(at);
        }
    }
    None
}

impl Builtin<Extensions> for Jobs {
    type Error = brush_core::Error;

    /// Leaves out a job that is over once the shell has waited for another process, unless there is job control, as bash does; `wait` can still ask for its status. @param context: the running command.
    async fn execute(self, mut context: ExecutionContext<'_, Extensions>) -> Result<ExecutionResult, Self::Error> {
        const SYNOPSIS: &str = "jobs [-lnprs] [jobspec ...] or jobs -x command [args]";
        let texts = crate::builtin_io::arg_texts(&self.args);
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let options = match Options::read(&texts, "lnprsx", None) {
            Ok(options) => options,
            Err(why) => return Ok(misused(&context, &why, SYNOPSIS)),
        };
        let control = context.shell.options().enable_job_control;
        let mut rows = listed(context.shell);
        rows.retain(|row| row.is_listed(control));
        if options.has('x') {
            return run_with_ids(context, &rows, options.rest).await;
        }
        let marks = current(&rows);
        let mut status = 0;
        let mut shown = Vec::new();
        for spec in options.rest {
            match named(&context, &rows, spec) {
                Some(at) => shown.push(at),
                None => status = 1,
            }
        }
        if options.rest.is_empty() {
            shown.extend(0..rows.len());
        }
        let mut out = context.stdout();
        let mut rows: Vec<Option<Row>> = rows.into_iter().map(Some).collect();
        for at in shown {
            let Some(row) = &rows[at] else { continue };
            let over = row.is_over();
            if options.has('r') && (over || row.is_stopped()) || options.has('s') && !row.is_stopped() {
                continue;
            }
            if let Kind::Work(work) = &row.kind
                && work.show()
                && options.has('n')
                && !over
            {
                continue;
            }
            let id = if options.has('p') || options.has('l') { id_of(context.shell, row).await.to_string() } else { String::new() };
            if options.has('p') {
                writeln!(out, "{id}")?;
                continue;
            }
            let pid = if id.is_empty() { id } else { id + " " };
            if over {
                if let Some(row) = rows[at].take() {
                    tell(&mut context, row, mark(marks, at), &pid).await?;
                }
                continue;
            }
            let text = &row.text;
            let (state, text) = match row.stopped_by {
                Some(signal) if options.has('l') => (stop_text(signal), text.clone()),
                Some(_) => ("Stopped", text.clone()),
                None => ("Running", format!("{text} &")),
            };
            writeln!(out, "{}", line(row.id, mark(marks, at), &pid, state, &text))?;
        }
        Ok(ExecutionResult::new(status))
    }
}

/// Takes a job off the list; returns how it went as a line to show, and its status.
/// @param context: the running command. @param row: the job. @param mark: its mark. @param pid: its ID, if that is shown.
async fn report(context: &mut ExecutionContext<'_, Extensions>, row: Row, mark: char, pid: &str) -> (String, u8) {
    let id = row.id;
    let text = row.text.clone();
    let signal = if let Kind::Work(work) = &row.kind { work.ended_by() } else { None };
    let place = row.place;
    let status = settle(context, row).await;
    let is_stopped = context.shell.jobs().jobs.get(place).is_some_and(|job| matches!(job.state, JobState::Stopped(_)));
    let state = if is_stopped { "Stopped".to_owned() } else { ending(status, signal) };
    (line(id, mark, pid, &state, &text), status)
}

/// Shows how a job went, and takes it off the list. @param context: the running command. @param row: the job. @param mark: its mark. @param pid: its ID, if that is shown.
async fn tell(context: &mut ExecutionContext<'_, Extensions>, row: Row, mark: char, pid: &str) -> Result<u8, brush_core::Error> {
    let (line, status) = report(context, row, mark, pid).await;
    writeln!(context.stdout(), "{line}")?;
    Ok(status)
}

/// `jobs -x`: runs a command with the IDs of jobs in place of their job specs. @param context: the running command. @param rows: the jobs. @param words: the command.
async fn run_with_ids(
    context: ExecutionContext<'_, Extensions>,
    rows: &[Row],
    words: &[&str],
) -> Result<ExecutionResult, brush_core::Error> {
    let mut command = Vec::new();
    for word in words {
        let job = if word.starts_with('%') { find(rows, word).ok().flatten() } else { None };
        command.push(match job {
            Some(at) => id_of(context.shell, &rows[at]).await.to_string(),
            None => crate::builtin_io::bash_quote(word),
        });
    }
    let source = brush_core::SourceInfo::from("jobs");
    let result = context.shell.run_string(command.join(" "), &source, &context.params).await?;
    Ok(ExecutionResult::new(result.exit_code.into()))
}

impl Builtin<Extensions> for Wait {
    type Error = brush_core::Error;

    /// A signal the shell has a `trap` for ends the wait: its status is 128 and the signal's number, and the trap runs next. @param context: the running command.
    async fn execute(self, mut context: ExecutionContext<'_, Extensions>) -> Result<ExecutionResult, Self::Error> {
        let signals = std::sync::Arc::clone(context.shell.signals());
        tokio::select! {
            biased;
            done = self.wait(&mut context) => done,
            signal = signals.arrived() => {
                let number = i32::try_from(signal).ok().and_then(|number| u8::try_from(number).ok()).unwrap_or(0);
                Ok(ExecutionResult::new(128 + number))
            }
        }
    }
}

impl Wait {
    /// Waits for what the command line names. @param context: the running command.
    async fn wait(&self, context: &mut ExecutionContext<'_, Extensions>) -> Result<ExecutionResult, brush_core::Error> {
        const SYNOPSIS: &str = "wait [-fn] [-p var] [id ...]";
        let texts = crate::builtin_io::arg_texts(&self.args);
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let options = match Options::read(&texts, "fn", Some('p')) {
            Ok(options) => options,
            Err(why) => return Ok(misused(context, &why, SYNOPSIS)),
        };
        if let Some(name) = options.value {
            if !is_name(name) {
                writeln!(context.stderr(), "wait: `{name}': not a valid identifier")?;
                return Ok(ExecutionResult::new(1));
            }
            context.shell.env_mut().unset(name)?;
        }
        let next = options.has('n');
        if options.rest.is_empty() && !next {
            wait_for_all(context).await?;
            return Ok(ExecutionResult::new(0));
        }
        let mut status = NO_JOB;
        let mut asked = Vec::new();
        for id in options.rest {
            match wanted(context, id).await {
                Wanted::Job(row) if next => asked.push(row),
                Wanted::Job(row) => status = finish(context, row, options.value).await?,
                Wanted::Known(known) => status = known,
                Wanted::None(failed) => status = failed,
            }
        }
        if next {
            if options.rest.is_empty() {
                asked = rows(context.shell);
            }
            asked.retain(|row| !row.is_stopped());
            if !asked.is_empty() {
                let first = first_of(context.shell, &mut asked).await;
                status = finish(context, asked.swap_remove(first), options.value).await?;
            }
        }
        Ok(ExecutionResult::new(status))
    }
}

/// Waits until one of these jobs is over, also of those that are programs under job control, which nothing tells of. @param shell: the shell. @param rows: the jobs. @returns its place among them.
async fn first_of(shell: &mut Shell, rows: &mut [Row]) -> usize {
    while rows.iter().any(|row| matches!(row.kind, Kind::Programs)) {
        if let Ok(first) = tokio::time::timeout(LOOK, first_over(rows)).await {
            return first;
        }
        for row in &mut *rows {
            if matches!(row.kind, Kind::Programs)
                && let Look::Over(result) = background::look(&mut shell.jobs_mut().jobs[row.place])
            {
                row.kind = Kind::Over(result);
            }
        }
    }
    first_over(rows).await
}

/// Whether a word can name a variable. @param word: the word.
fn is_name(word: &str) -> bool {
    !word.starts_with(|c: char| c.is_ascii_digit()) && !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// What an argument of `wait` names.
enum Wanted {
    Job(Row),
    /// A job waited for before, with this status.
    Known(u8),
    /// Nothing: the status for that.
    None(u8),
}

/// Finds what an argument of `wait` names, or says why there is none. @param context: the running command. @param id: the argument.
async fn wanted(context: &mut ExecutionContext<'_, Extensions>, id: &str) -> Wanted {
    let mut rows = rows(context.shell);
    if id.starts_with('%') {
        return named(context, &rows, id).map_or(Wanted::None(NO_JOB), |at| Wanted::Job(rows.swap_remove(at)));
    }
    let Some(pid) = id.parse::<i64>().ok().filter(|_| id.starts_with(|c: char| c.is_ascii_digit())) else {
        let _ = writeln!(context.stderr(), "wait: `{id}': not a pid or valid job spec");
        return Wanted::None(1);
    };
    if let Some(at) = with_id(context.shell, &rows, pid).await {
        return Wanted::Job(rows.swap_remove(at));
    }
    context.shell.task_spawner().remembered(pid).map_or_else(
        || {
            let _ = writeln!(context.stderr(), "wait: pid {pid} is not a child of this shell");
            Wanted::None(NO_JOB)
        },
        Wanted::Known,
    )
}

/// Waits for a job and takes it off the list; returns its status. @param context: the running command. @param row: the job. @param variable: gets the job's ID.
async fn finish(context: &mut ExecutionContext<'_, Extensions>, row: Row, variable: Option<&str>) -> Result<u8, brush_core::Error> {
    let control = context.shell.options().enable_job_control;
    let stopped_by = match &row.kind {
        Kind::Work(work) if control => work.finished_or_stopped().await,
        Kind::Work(work) => {
            work.finished().await;
            None
        }
        _ => row.stopped_by,
    };
    if let Some(name) = variable {
        let id = id_of(context.shell, &row).await;
        context.shell.env_mut().set_global(name, ShellVariable::new(id.to_string()))?;
    }
    if control {
        let rows = rows(context.shell);
        let place = rows.iter().position(|other| other.id == row.id);
        let mark = mark(current(&rows), place.unwrap_or(usize::MAX));
        if let Some(signal) = stopped_by {
            writeln!(context.stderr(), "{}", line(row.id, mark, "", "Stopped", &row.text))?;
            return Ok(status_of(signal));
        }
        let (line, status) = report(context, row, mark, "").await;
        writeln!(context.stderr(), "{line}")?;
        return Ok(status);
    }
    Ok(settle(context, row).await)
}

/// Waits for every job, and takes them off the list. @param context: the running command.
async fn wait_for_all(context: &mut ExecutionContext<'_, Extensions>) -> Result<(), brush_core::Error> {
    for row in rows(context.shell) {
        if row.is_stopped() {
            let pid = id_of(context.shell, &row).await;
            writeln!(context.stderr(), "wait: warning: job {}[{pid}] stopped", row.id)?;
        } else {
            finish(context, row, None).await?;
        }
    }
    context.shell.task_spawner().forget();
    Ok(())
}

/// Finds the job that `fg` or `bg` is asked for, or says why it cannot. @param context: the running command. @param rows: the jobs. @param spec: the job spec, or nothing for the current job.
fn asked_for(context: &ExecutionContext<'_, Extensions>, rows: &[Row], spec: &str) -> Option<usize> {
    if context.shell.options().enable_job_control {
        return named(context, rows, spec);
    }
    let _ = writeln!(context.stderr(), "{}: no job control", context.command_name);
    None
}

/// Has a job go on; one that is over by now has a status to tell. @param shell: the shell. @param row: the job.
fn go_on(shell: &mut Shell, row: &Row) -> Result<(), brush_core::Error> {
    if let Kind::Work(work) = &row.kind {
        let _ = work.signal(CONT, crate::kill::deliver);
        return Ok(());
    }
    shell.jobs_mut().jobs[row.place].move_to_background()
}

impl Builtin<Extensions> for Fg {
    type Error = brush_core::Error;

    /// @param context: the running command.
    async fn execute(self, mut context: ExecutionContext<'_, Extensions>) -> Result<ExecutionResult, Self::Error> {
        let texts = crate::builtin_io::arg_texts(&self.args);
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let options = match Options::read(&texts, "", None) {
            Ok(options) => options,
            Err(why) => return Ok(misused(&context, &why, "fg [job_spec]")),
        };
        let mut rows = rows(context.shell);
        let Some(at) = asked_for(&context, &rows, options.rest.first().copied().unwrap_or_default()) else {
            return Ok(ExecutionResult::new(1));
        };
        let mark = mark(current(&rows), at);
        let row = rows.swap_remove(at);
        writeln!(context.stdout(), "{}", row.text)?;
        go_on(context.shell, &row)?;
        let (id, text) = (row.id, row.text.clone());
        let stopped_by = if let Kind::Work(work) = &row.kind { work.finished_or_stopped().await } else { None };
        let (line, status) = match stopped_by {
            Some(signal) => (line(id, mark, "", "Stopped", &text), status_of(signal)),
            None => report(&mut context, row, mark, "").await,
        };
        let is_stopped = stopped_by.is_some() || self::rows(context.shell).iter().any(|row| row.id == id && row.is_stopped());
        if is_stopped {
            writeln!(context.stderr(), "{line}")?;
        }
        Ok(ExecutionResult::new(status))
    }
}

impl Builtin<Extensions> for Bg {
    type Error = brush_core::Error;

    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, Extensions>) -> Result<ExecutionResult, Self::Error> {
        let texts = crate::builtin_io::arg_texts(&self.args);
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let options = match Options::read(&texts, "", None) {
            Ok(options) => options,
            Err(why) => return Ok(misused(&context, &why, "bg [job_spec ...]")),
        };
        let rows = rows(context.shell);
        let marks = current(&rows);
        let mut status = 0;
        for spec in if options.rest.is_empty() { &[""] } else { options.rest } {
            let Some(at) = asked_for(&context, &rows, spec) else {
                status = 1;
                continue;
            };
            let row = &rows[at];
            if row.is_stopped() {
                go_on(context.shell, row)?;
                writeln!(context.stdout(), "[{}]{} {} &", row.id, mark(marks, at), row.text)?;
            } else {
                writeln!(context.stderr(), "bg: job {} already in background", row.id)?;
            }
        }
        Ok(ExecutionResult::new(status))
    }
}

impl Builtin<Extensions> for Disown {
    type Error = brush_core::Error;

    /// With `-h` a job stays on the list: what that asks for, no `HUP` when the shell ends, is so for every job here. @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, Extensions>) -> Result<ExecutionResult, Self::Error> {
        const SYNOPSIS: &str = "disown [-h] [-ar] [jobspec ... | pid ...]";
        let texts = crate::builtin_io::arg_texts(&self.args);
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let options = match Options::read(&texts, "har", None) {
            Ok(options) => options,
            Err(why) => return Ok(misused(&context, &why, SYNOPSIS)),
        };
        let rows = rows(context.shell);
        let mut chosen = Vec::new();
        let mut status = 0;
        if options.rest.is_empty() && (options.has('a') || options.has('r')) {
            chosen.extend((0..rows.len()).filter(|&at| !(options.has('r') && (rows[at].is_stopped() || rows[at].is_over()))));
        } else {
            for spec in if options.rest.is_empty() { &[""] } else { options.rest } {
                let found = match spec.parse::<i64>() {
                    Ok(pid) if pid >= 0 => {
                        let found = with_id(context.shell, &rows, pid).await;
                        if found.is_none() {
                            writeln!(context.stderr(), "disown: {spec}: no such job")?;
                        }
                        found
                    }
                    _ => named(&context, &rows, spec),
                };
                match found {
                    Some(at) => chosen.push(at),
                    None => status = 1,
                }
            }
        }
        if !options.has('h') {
            for at in chosen {
                match &rows[at].kind {
                    Kind::Work(work) => work.disown(),
                    _ => context.shell.jobs_mut().jobs[rows[at].place].state = JobState::Done,
                }
            }
            trim(context.shell.jobs_mut());
        }
        Ok(ExecutionResult::new(status))
    }
}

impl Builtin<Extensions> for Logout {
    type Error = brush_core::Error;

    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, Extensions>) -> Result<ExecutionResult, Self::Error> {
        if !context.shell.options().login_shell {
            writeln!(context.stderr(), "logout: not login shell: use `exit'")?;
            return Ok(ExecutionResult::new(1));
        }
        let asked = self.args.first().and_then(|status| status.to_string().parse::<i64>().ok());
        let mut result = ExecutionResult::new(asked.map_or_else(|| context.shell.last_exit_status(), |status| (status & 0xff) as u8));
        result.next_control_flow = ExecutionControlFlow::ExitShell;
        Ok(result)
    }
}

impl Builtin<Extensions> for Suspend {
    type Error = brush_core::Error;

    /// Refuses: the process may serve other shells, and nothing would start it again. @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, Extensions>) -> Result<ExecutionResult, Self::Error> {
        let texts = crate::builtin_io::arg_texts(&self.args);
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        if let Err(why) = Options::read(&texts, "f", None) {
            return Ok(misused(&context, &why, "suspend [-f]"));
        }
        writeln!(context.stderr(), "suspend: cannot suspend: no job control")?;
        Ok(ExecutionResult::new(1))
    }
}
