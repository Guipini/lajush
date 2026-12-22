//! `xargs`, as GNU findutils 4.11.0's: makes command lines of its input and runs them, up to `-P` at a time. See `docs/file-tools.md`.

mod input;
mod options;

use std::future::{Future, poll_fn};
use std::io::Write;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::{ShellExtensions, TaskSpawner};
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::variables::{ShellValue, ShellVariable};
use brush_core::{ExecutionParameters, ExecutionResult, Shell, rawbytes};

use crate::builtin_io::{gnu_quote, os_error_text};
use crate::launch::{Ended, is_process, run};
use input::{Fault, Input, Item};
use options::{Options, SPEC, Stop};

const VERSION: &str = "xargs (GNU findutils) 4.11.0";
const USAGE: &str = include_str!("xargs/usage.txt");
const QUOTE_RULE: &str = "by default quotes are special to xargs unless you use the -0 option";
const NUL_WARNING: &str = "xargs: WARNING: a NUL character occurred in the input.  It cannot be passed through in the argument list.  Did you mean to use the --null option?";

/// The bytes of a command line, unless `-s` says otherwise: GNU's choice.
const DEFAULT_CHARS: usize = 128 * 1024;
/// The bytes GNU leaves free in the system's own limit.
const HEADROOM: usize = 2048;

/// The status when something is wrong with the command line, the input or a command's length.
const FAILED: u8 = 1;
/// The statuses for commands that failed, one that ended with 255, and one that a signal ended.
const COMMAND_FAILED: u8 = 123;
const COMMAND_SAID_STOP: u8 = 124;
const COMMAND_KILLED: u8 = 125;

/// The `xargs` builtin.
pub struct Xargs {
    args: Vec<CommandArg>,
}

impl ParseArgs for Xargs {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - build and run command lines from standard input\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

impl<SE: ShellExtensions> Builtin<SE> for Xargs {
    type Error = brush_core::Error;

    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let texts = crate::builtin_io::arg_texts(&self.args);
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let (items, first) = crate::getopt::scan_to_operand(&texts, &SPEC);
        if items.last().is_some_and(Result::is_err)
            && let Some(program) = crate::system::program(&context)
        {
            return crate::system::run(context, program, self.args).await;
        }
        let mut notes = String::new();
        let read = Options::read(items, &mut notes);
        let mut err = context.stderr();
        let _ = err.write_all(notes.as_bytes());
        let status = match read {
            Ok(o) => {
                let mut command: Vec<String> = self.args[first..].iter().map(ToString::to_string).collect();
                if command.is_empty() {
                    command.push("echo".to_owned());
                }
                build(&context, &o, &command).await
            }
            Err(Stop::Usage(message)) => {
                let _ = write!(err, "xargs: {message}\nTry 'xargs --help' for more information.\n");
                FAILED
            }
            Err(Stop::Value(message)) => {
                let _ = writeln!(err, "xargs: {message}");
                FAILED
            }
            Err(Stop::Help) => print(&context, USAGE),
            Err(Stop::Version) => print(&context, &format!("{VERSION}\n")),
        };
        Ok(ExecutionResult::new(status))
    }
}

/// Prints a text that was asked for; returns the status. @param context: the running command. @param text: the text.
fn print<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, text: &str) -> u8 {
    let mut out = context.stdout();
    out.write_all(text.as_bytes()).and_then(|()| out.flush()).map_or(FAILED, |()| 0)
}

/// Reads the input and runs the commands made of it; returns the status.
/// @param context: the running command. @param o: the options. @param command: the command's name and first arguments.
async fn build<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, o: &Options, command: &[String]) -> u8 {
    let mut err = context.stderr();
    let limit = match Limit::of(context, o, &command[0], &mut err) {
        Ok(limit) => limit,
        Err(status) => return status,
    };
    let mut params = context.params.clone();
    let from = match &o.file {
        Some(name) if name != "-" => match crate::builtin_io::device(context, name) {
            Some(file) => Ok(file),
            None => std::fs::File::open(context.shell.absolute_path(name)).map(OpenFile::from),
        },
        _ => {
            if let Ok(null) = brush_core::openfiles::null() {
                params.set_fd(OpenFiles::STDIN_FD, null);
            }
            context.try_fd(OpenFiles::STDIN_FD).ok_or_else(|| std::io::ErrorKind::NotFound.into())
        }
    };
    let from: Box<dyn std::io::Read + Send> = match (from, &o.file) {
        (Ok(file), _) => Box::new(file),
        (Err(_), None) => Box::new(std::io::empty()),
        (Err(_), Some(name)) if context.shell.absolute_path(name).is_dir() => Box::new(std::io::empty()),
        (Err(e), Some(name)) => {
            let _ = writeln!(err, "xargs: Cannot open input file '{name}': {}", os_error_text(&e));
            return FAILED;
        }
    };
    let mut input = Input::new(from, o.split, o.last.as_ref().map(|text| text.clone().into_bytes()));
    let mut pool = Pool::new(context, o, params, &command[0]);
    let done = match &o.replace {
        Some(mark) => replace_each(&mut input, &limit, command, mark, &mut pool).await,
        None => append(&mut input, &limit, command, o, &mut pool).await,
    };
    if done.is_err() {
        pool.end_with(FAILED);
    }
    pool.finish().await
}

/// The size a command line may have.
struct Limit {
    chars: usize,
    /// On Windows, the longest command line a process takes: it counts the quotes too.
    line: Option<usize>,
}

/// Windows takes 32,767 characters for a command line, the program's path included.
const WINDOWS_LINE: usize = 32_000;

impl Limit {
    /// The limit `-s` asks for, within the system's, or GNU's default. `Err` is the status to end with.
    /// @param context: the running command. @param o: the options. @param name: the command. @param err: gets what there is to say.
    fn of<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, o: &Options, name: &str, err: &mut impl Write) -> Result<Self, u8> {
        let environment = context.shell.env().iter_exported().map(|(name, value)| {
            let value = value.value().to_cow_str(context.shell).len();
            name.len() + value + 2
        });
        let environment: usize = environment.sum();
        let line = (cfg!(windows) && is_process(context.shell, name)).then_some(WINDOWS_LINE);
        let most = line.unwrap_or_else(|| argument_space().saturating_sub(HEADROOM + environment));
        let mut chars = DEFAULT_CHARS.min(most);
        if let Some((text, wanted)) = &o.max_chars {
            chars = usize::try_from(*wanted).unwrap_or(0).clamp(1, most);
            if *wanted < 1 {
                let _ = writeln!(err, "xargs: value {text} for -s option should be >= 1");
            } else if usize::try_from(*wanted).unwrap_or(usize::MAX) > most {
                let _ = writeln!(err, "xargs: value {text} for -s option should be <= {most}");
            }
        }
        if o.show_limits {
            let _ = write!(
                err,
                "Your environment variables take up {environment} bytes\n\
                 POSIX upper limit on argument length (this system): {most}\n\
                 POSIX smallest allowable upper limit on argument length (all systems): 4096\n\
                 Maximum length of command we could actually use: {}\n\
                 Size of command buffer we are actually using: {chars}\n\
                 Maximum parallelism (--max-procs must be no greater): {}\n",
                most.saturating_sub(environment),
                i32::MAX
            );
        }
        Ok(Self { chars, line })
    }

    /// Whether a line may grow to this. @param chars: its bytes. @param quoted: its bytes with Windows' quotes.
    fn holds(&self, chars: usize, quoted: usize) -> bool {
        chars <= self.chars && self.line.is_none_or(|line| quoted <= line)
    }
}

/// A command line being made.
struct Line {
    words: Vec<String>,
    /// Its bytes as `-s` counts them: each word's length and one more.
    chars: usize,
    /// Its bytes with the quotes Windows needs.
    quoted: usize,
    items: usize,
    lines: usize,
}

impl Line {
    /// @param words: the command's name, and arguments that come first.
    fn new(words: &[String]) -> Self {
        let mut line = Self { words: words.to_vec(), chars: 0, quoted: 0, items: 0, lines: 0 };
        for word in words {
            line.count(&rawbytes::encode(word));
        }
        line
    }

    /// Counts a word. @param text: the word.
    fn count(&mut self, text: &[u8]) {
        self.chars += text.len() + 1;
        self.quoted += quoted_len(text);
    }

    /// Whether another word fits. @param text: the word. @param limit: the limit.
    fn takes(&self, text: &[u8], limit: &Limit) -> bool {
        limit.holds(self.chars + text.len() + 1, self.quoted + quoted_len(text))
    }

    /// Adds a word, which a NUL ends. @param text: the word.
    fn push(&mut self, text: &[u8]) {
        self.count(text);
        let end = memchr::memchr(0, text).unwrap_or(text.len());
        self.words.push(rawbytes::decode(&text[..end]));
    }
}

/// The length of a word on a Windows command line, with a blank after it. @param text: the word.
fn quoted_len(text: &[u8]) -> usize {
    let quotes = text.iter().filter(|&&b| matches!(b, b'"' | b'\\')).count();
    let quoted = text.is_empty() || quotes > 0 || text.iter().any(|b| b.is_ascii_whitespace());
    text.len() + 1 + quotes + if quoted { 2 } else { 0 }
}

/// Something was wrong with the input or a command's length, and was said.
struct Said;

/// Runs the command with as many items after it as it may have, again and again.
/// @param input: the items; @param limit: a line's size; @param command: the command; @param o: the options; @param pool: runs it.
async fn append<R: std::io::Read, SE: ShellExtensions>(
    input: &mut Input<R>,
    limit: &Limit,
    command: &[String],
    o: &Options,
    pool: &mut Pool<'_, SE>,
) -> Result<(), Said> {
    let mut line = Line::new(command);
    if !limit.holds(line.chars, line.quoted) {
        return Err(pool.fail("cannot fit single argument within argument list size limit"));
    }
    let room = limit.chars - line.chars;
    let mut ran = false;
    loop {
        let item = match input.next(room) {
            Ok(item) => item,
            Err(fault) => {
                let said = pool.fail(&said(&fault));
                if !o.exact && line.items > 0 {
                    pool.launch(line.words).await;
                }
                return Err(said);
            }
        };
        pool.warn_of_nul(input.nul);
        let Some(Item { text, ends_line }) = item else { break };
        if !line.takes(&text, limit) && line.items > 0 {
            if o.exact && (o.max_args.is_some() || o.max_lines.is_some()) {
                return Err(pool.fail("argument list too long"));
            }
            ran = true;
            if !pool.launch(std::mem::replace(&mut line, Line::new(command)).words).await {
                return Ok(());
            }
        }
        line.push(&text);
        line.items += 1;
        line.lines += usize::from(ends_line);
        if o.max_args.is_some_and(|most| line.items >= most) || o.max_lines.is_some_and(|most| line.lines >= most) {
            ran = true;
            if !pool.launch(std::mem::replace(&mut line, Line::new(command)).words).await {
                return Ok(());
            }
        }
    }
    if line.items > 0 || !(ran || o.no_empty) {
        pool.launch(line.words).await;
    }
    Ok(())
}

/// Runs the command for each item, which stands where `mark` is in the arguments.
/// @param input: the items; @param limit: a line's size; @param command: the command; @param mark: what an item replaces; @param pool: runs it.
async fn replace_each<R: std::io::Read, SE: ShellExtensions>(
    input: &mut Input<R>,
    limit: &Limit,
    command: &[String],
    mark: &str,
    pool: &mut Pool<'_, SE>,
) -> Result<(), Said> {
    let mark = rawbytes::encode(mark);
    let arguments: Vec<_> = command[1..].iter().map(|word| rawbytes::encode(word)).collect();
    let mut room = limit.chars;
    loop {
        let item = input.next(room);
        pool.warn_of_nul(input.nul);
        let item = match item {
            Ok(Some(item)) => item,
            Ok(None) => return Ok(()),
            Err(fault) => return Err(pool.fail(&said(&fault))),
        };
        let mut line = Line::new(&command[..1]);
        if !limit.holds(line.chars, line.quoted) {
            return Err(pool.fail("cannot fit single argument within argument list size limit"));
        }
        room = limit.chars - line.chars;
        for argument in &arguments {
            let word = replaced(argument, &mark, &item.text);
            if mark.is_empty() || word.len() + 1 >= limit.chars {
                return Err(pool.fail("command too long"));
            }
            if !line.takes(&word, limit) {
                return Err(pool.fail("argument list too long"));
            }
            line.push(&word);
        }
        if !pool.launch(line.words).await {
            return Ok(());
        }
    }
}

/// `word` with `item` in place of every `mark`. @param word: an argument. @param mark: what is replaced. @param item: by what.
fn replaced(word: &[u8], mark: &[u8], item: &[u8]) -> Vec<u8> {
    let mut text = Vec::with_capacity(word.len() + item.len());
    let mut from = 0;
    for at in memchr::memmem::find_iter(word, mark) {
        text.extend_from_slice(&word[from..at]);
        text.extend_from_slice(item);
        from = at + mark.len();
    }
    text.extend_from_slice(&word[from..]);
    text
}

/// @param fault: what is wrong with the input. @returns GNU's message.
fn said(fault: &Fault) -> String {
    match fault {
        Fault::TooLong => "argument line too long".to_owned(),
        Fault::Quote(q) => format!("unmatched {} quote; {QUOTE_RULE}", if *q == b'"' { "double" } else { "single" }),
    }
}

/// A command that runs, and the shell it had once it is done.
type Work<SE> = Pin<Box<dyn Future<Output = (Option<Shell<SE>>, Ended)> + Send>>;

/// The commands that run, at most so many at a time: processes by themselves, in-process commands on threads of their own.
struct Pool<'s, SE: ShellExtensions> {
    shell: &'s Shell<SE>,
    params: ExecutionParameters,
    o: &'s Options,
    name: String,
    most: usize,
    processes: bool,
    /// Copies of the shell that no command uses.
    idle: Vec<Shell<SE>>,
    /// What runs, each with its number for `--process-slot-var`.
    running: Vec<(usize, Work<SE>)>,
    err: Box<dyn Write + Send>,
    warned_of_nul: bool,
    status: u8,
    /// The status that ends `xargs` before its input does.
    stopped: Option<u8>,
}

impl<'s, SE: ShellExtensions> Pool<'s, SE> {
    /// @param context: the running command; @param o: the options; @param params: the open files of the commands; @param name: the command.
    fn new(context: &'s ExecutionContext<'_, SE>, o: &'s Options, params: ExecutionParameters, name: &str) -> Self {
        Self {
            shell: context.shell,
            params,
            o,
            name: name.to_owned(),
            most: if o.procs == 0 { usize::MAX } else { o.procs },
            processes: is_process(context.shell, name),
            idle: Vec::new(),
            running: Vec::new(),
            err: Box::new(context.stderr()),
            warned_of_nul: false,
            status: 0,
            stopped: None,
        }
    }

    /// Says something after the program's name. @param message: what.
    fn say(&mut self, message: &str) {
        let _ = self.err.write_all(&rawbytes::encode(&format!("xargs: {message}\n")));
    }

    /// Says what is wrong. @param message: what.
    fn fail(&mut self, message: &str) -> Said {
        self.say(message);
        Said
    }

    /// Warns once of a NUL that no argument can hold. @param found: whether there is one.
    fn warn_of_nul(&mut self, found: bool) {
        if found && !self.warned_of_nul {
            self.warned_of_nul = true;
            let _ = writeln!(self.err, "{NUL_WARNING}");
        }
    }

    /// Ends `xargs` with this status, unless it ends already. @param status: the status.
    fn end_with(&mut self, status: u8) {
        self.stopped.get_or_insert(status);
    }

    /// Starts a command line once there is room for it; returns whether there may be another. @param words: the command line.
    async fn launch(&mut self, mut words: Vec<String>) -> bool {
        if self.o.ask {
            self.show(&words);
        }
        if self.o.ask || self.o.terminal {
            self.say("failed to open /dev/tty for reading: No such device or address");
            self.end_with(FAILED);
        }
        while self.stopped.is_none() && self.running.len() >= self.most {
            self.wait_for_one().await;
        }
        if self.stopped.is_none() && self.o.verbose {
            self.show(&words);
            let _ = writeln!(self.err);
        }
        while self.stopped.is_none() {
            let again = (self.processes && !self.running.is_empty()).then(|| words.clone());
            let Some(why) = self.start(words).await else { break };
            let Some(again) = again else {
                self.say(&format!("cannot fork: {why}"));
                self.end_with(FAILED);
                break;
            };
            self.wait_for_one().await;
            words = again;
        }
        self.stopped.is_none()
    }

    /// Shows a command line as it could be typed. @param words: the command line.
    fn show(&mut self, words: &[String]) {
        let words: Vec<_> =
            words.iter().map(|word| crate::ls::quotearg(&rawbytes::encode(word), crate::ls::Style::ShellEscape, None)).collect();
        let _ = self.err.write_all(&words.join(&b' '));
    }

    /// Starts a command line; returns why not, if the system had no room for another process. @param words: the command line.
    async fn start(&mut self, words: Vec<String>) -> Option<String> {
        let mut shell = self.idle.pop().unwrap_or_else(|| self.shell.clone());
        let mut slot = 0;
        if let Some(name) = &self.o.slot_var {
            while self.running.iter().any(|(taken, _)| *taken == slot) {
                slot += 1;
            }
            let mut value = ShellVariable::new(ShellValue::String(slot.to_string()));
            value.export();
            let _ = shell.env_mut().set_global(name, value);
        }
        let mut work =
            if self.processes || self.most == 1 { here(shell, self.params.clone(), words) } else { self.on_a_thread(shell, words) };
        match poll_fn(|cx| Poll::Ready(work.as_mut().poll(cx))).await {
            Poll::Pending => self.running.push((slot, work)),
            Poll::Ready((shell, Ended::Busy(why))) => {
                self.idle.extend(shell);
                return Some(why);
            }
            Poll::Ready((shell, ended)) => self.note(shell, ended),
        }
        None
    }

    /// A command line on a thread of its own, or here if there is none to have. @param shell: the shell. @param words: the command line.
    fn on_a_thread(&self, shell: Shell<SE>, words: Vec<String>) -> Work<SE> {
        let spawner = shell.task_spawner().clone();
        let parts = Arc::new(std::sync::Mutex::new(Some((shell, self.params.clone(), words))));
        let theirs = Arc::clone(&parts);
        let task = spawner.spawn(async move {
            let (shell, params, words) = take(&theirs)?;
            Some(here(shell, params, words).await)
        });
        Box::pin(async move {
            let done = task.await;
            if let Some((shell, params, words)) = take(&parts) {
                return here(shell, params, words).await;
            }
            match done {
                Ok(Some(done)) => done,
                Ok(None) => (None, Ended::Exited(FAILED)),
                Err(e) => (None, Ended::NotRun(crate::program::CANNOT_INVOKE, e.to_string())),
            }
        })
    }

    /// Waits until one of the commands is done.
    async fn wait_for_one(&mut self) {
        let next = poll_fn(|cx: &mut Context<'_>| {
            for (i, (_, work)) in self.running.iter_mut().enumerate() {
                if let Poll::Ready(done) = work.as_mut().poll(cx) {
                    return Poll::Ready((i, done));
                }
            }
            Poll::Pending
        });
        let (i, (shell, ended)) = next.await;
        drop(self.running.swap_remove(i));
        self.note(shell, ended);
    }

    /// Takes note of how a command ended. @param shell: the shell it had. @param ended: how.
    fn note(&mut self, shell: Option<Shell<SE>>, ended: Ended) {
        self.idle.extend(shell);
        let name = &self.name;
        let (status, message) = match ended {
            Ended::Exited(0) => return,
            Ended::Exited(255) => (COMMAND_SAID_STOP, format!("{name}: exited with status 255; aborting")),
            Ended::Exited(_) => {
                self.status = COMMAND_FAILED;
                return;
            }
            Ended::Killed(signal) => (COMMAND_KILLED, format!("{name}: terminated by signal {signal}")),
            Ended::NotRun(status, why) => (status, format!("failed to run command {}: {why}", gnu_quote(&rawbytes::encode(name)))),
            Ended::TooLong => (FAILED, "can't call exec() due to argument size restrictions".to_owned()),
            Ended::Busy(why) => (FAILED, format!("cannot fork: {why}")),
        };
        self.say(&message);
        self.end_with(status);
    }

    /// Waits for every command that still runs; returns the status of `xargs`.
    async fn finish(mut self) -> u8 {
        while !self.running.is_empty() {
            self.wait_for_one().await;
        }
        self.stopped.unwrap_or(self.status)
    }
}

/// A command line run by whoever waits for it. @param shell: the shell. @param params: its open files. @param words: the command line.
fn here<SE: ShellExtensions>(mut shell: Shell<SE>, params: ExecutionParameters, words: Vec<String>) -> Work<SE> {
    Box::pin(async move {
        let ended = run(&mut shell, params, words).await;
        (Some(shell), ended)
    })
}

/// Takes what only one may have. @param from: where it is.
fn take<T>(from: &std::sync::Mutex<Option<T>>) -> Option<T> {
    from.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
}

/// The bytes the system gives a new process for its arguments and environment.
fn argument_space() -> usize {
    #[cfg(unix)]
    // SAFETY: sysconf only reads a number.
    let space = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
    #[cfg(windows)]
    let space = 2 * 1024 * 1024;
    usize::try_from(space).unwrap_or(DEFAULT_CHARS)
}
