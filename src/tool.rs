//! A frame for smaller in-process commands (`cmp`, `rev`, `xxd`, …), whose
//! functions take arguments and an [`Io`] and return the exit status.

use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::PathBuf;

use brush_core::ExecutionResult;
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::OpenFiles;

use crate::builtin_io::{BROKEN_PIPE_STATUS, device, os_error_text, system_file};
use crate::stop::Watched;

/// Opens an input operand when it is called.
pub(crate) type Opener = Box<dyn FnOnce() -> io::Result<Box<dyn Read>>>;

/// What a command reads and writes.
pub(crate) struct Io<'a> {
    pub out: BufWriter<Box<dyn Write>>,
    /// Whether standard output is a terminal, for colour defaults.
    pub out_is_tty: bool,
    /// Whether standard input is a terminal.
    pub in_is_tty: bool,
    pub err: Box<dyn Write>,
    stdin: Box<dyn Read>,
    stdin_file: &'a dyn Fn() -> Option<File>,
    stdout_file: &'a dyn Fn() -> io::Result<Option<File>>,
    open_device: &'a dyn Fn(&str) -> Option<Box<dyn Read>>,
    /// Makes a name absolute against the shell's folder.
    pub absolute: &'a dyn Fn(&str) -> PathBuf,
    env: &'a dyn Fn(&str) -> Option<String>,
    system: &'a dyn Fn() -> Option<PathBuf>,
    /// The system's program the command line was left to.
    left_to: Option<PathBuf>,
    /// The variables a command started here would get.
    pub environment: &'a dyn Fn() -> Vec<(String, String)>,
}

impl Io<'_> {
    /// `name` made absolute against the shell's folder.
    pub fn path(&self, name: &str) -> PathBuf {
        (self.absolute)(name)
    }

    /// The shell variable `name` (the environment it was started with
    /// included), if set.
    pub fn env(&self, name: &str) -> Option<String> {
        (self.env)(name)
    }

    /// The time zone the shell's `TZ` names, else the system's.
    pub fn time_zone(&self) -> jiff::tz::TimeZone {
        crate::ls::time_zone(self.env("TZ").as_deref())
    }

    /// Leaves the command line to the system's own program of this name, before anything is read or written.
    /// @returns whether there is one: the built-in then returns at once, its status unused.
    pub fn leave_to_system(&mut self) -> bool {
        self.left_to = (self.system)();
        self.left_to.is_some()
    }

    /// Ends a command line the built-in cannot take: left to the system's program, or refused with `status` after `message` and a newline.
    /// @param status: the status. @param message: what to say.
    pub fn refuse(&mut self, status: u8, message: &str) -> u8 {
        if !self.leave_to_system() {
            let _ = writeln!(self.err, "{message}");
        }
        status
    }

    /// @param name: an input operand: `-` is stdin, `/dev/…` a shell descriptor or the null device, anything else a file.
    pub fn open(&mut self, name: &str) -> io::Result<Box<dyn Read + '_>> {
        if name == "-" {
            return Ok(Box::new(&mut self.stdin));
        }
        self.opener(name)()
    }

    /// @param name: an input operand other than `-`. @returns what opens it, once it is called.
    pub fn opener(&self, name: &str) -> Opener {
        if let Some(dev) = (self.open_device)(name) {
            return Box::new(move || Ok(dev));
        }
        let path = self.path(name);
        Box::new(move || {
            if path.is_dir() {
                return Err(io::Error::new(io::ErrorKind::IsADirectory, "Is a directory"));
            }
            Ok(Box::new(Watched(std::fs::File::open(path)?)))
        })
    }

    /// What reads a name that stands for a device or a descriptor of the shell, if it is one. @param name: an input operand.
    pub fn device(&self, name: &str) -> Option<Box<dyn Read>> {
        (self.open_device)(name)
    }

    /// The file standard input is, for the questions only the system answers; none for the shell's own streams.
    pub fn stdin_file(&self) -> Option<File> {
        (self.stdin_file)()
    }

    /// The file standard output is, for the questions only the system answers; none for the shell's own streams, and an error if it is closed.
    pub fn stdout_file(&self) -> io::Result<Option<File>> {
        (self.stdout_file)()
    }

    /// Standard input itself, for a reader that keeps it; nothing is left to read here.
    pub fn take_stdin(&mut self) -> Box<dyn Read> {
        std::mem::replace(&mut self.stdin, Box::new(io::empty()))
    }

    /// An input operand opened as [`Io::open`] does, and standard output to copy it to.
    /// @param name: the file, or `-`.
    pub fn open_beside_out(&mut self, name: &str) -> io::Result<(Box<dyn Read + '_>, &mut dyn Write)> {
        let from: Box<dyn Read + '_> = if name == "-" {
            Box::new(&mut self.stdin)
        } else if let Some(device) = (self.open_device)(name) {
            device
        } else {
            Box::new(Watched(std::fs::File::open((self.absolute)(name))?))
        };
        Ok((from, &mut self.out))
    }

    /// All of an input operand.
    pub fn read_all(&mut self, name: &str) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.open(name)?.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Standard input.
    pub fn stdin(&mut self) -> &mut dyn Read {
        &mut self.stdin
    }

    /// Writes `tool: message` and a newline to stderr.
    pub fn complain(&mut self, tool: &str, message: &str) {
        let _ = writeln!(self.err, "{tool}: {message}");
    }

    /// Says that standard output cannot be written to, and lets go of what it did not take, so that it is said once.
    /// @param tool: the name the command runs by; @param e: the error.
    pub fn complain_out(&mut self, tool: &str, e: &io::Error) {
        self.complain_io(tool, "standard output", e);
        drop(std::mem::replace(&mut self.out, BufWriter::new(Box::new(io::sink()))).into_parts());
    }

    /// `tool: name: reason` for an I/O error on `name`.
    pub fn complain_io(&mut self, tool: &str, name: &str, e: &io::Error) {
        let reason = os_error_text(e);
        let _ = writeln!(self.err, "{tool}: {name}: {reason}");
    }
}

/// Runs a built-in made of `run`, or the system's program it leaves its command line to.
/// @param context: execution context; @param args: command arguments; @param run: the command's function.
pub(crate) async fn run_builtin<SE: ShellExtensions>(
    context: ExecutionContext<'_, SE>,
    args: Vec<CommandArg>,
    run: fn(&mut Io, &[&str]) -> u8,
) -> Result<ExecutionResult, brush_core::Error> {
    let texts = crate::builtin_io::arg_texts(&args);
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    match run_tool(&context, &texts, run) {
        Ok(status) => Ok(ExecutionResult::new(status)),
        Err(program) => crate::system::run(context, program, args).await,
    }
}

/// The status of `run`, or the system's program it left the command line to.
/// @param context: execution context; @param args: command arguments; @param run: command function; a closed pipe gives [`BROKEN_PIPE_STATUS`].
fn run_tool<SE: ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    args: &[&str],
    run: fn(&mut Io, &[&str]) -> u8,
) -> Result<u8, PathBuf> {
    // @param name: the device.
    let open_device = |name: &str| -> Option<Box<dyn Read>> { device(context, name).map(|f| Box::new(Watched(f)) as Box<dyn Read>) };
    let absolute = |name: &str| context.shell.absolute_path(name);
    let env = |name: &str| context.shell.env_str(name).map(std::borrow::Cow::into_owned);
    let system = || crate::system::program(context);
    let stdin_file = || context.try_fd(OpenFiles::STDIN_FD).and_then(system_file);
    let stdout_file = || context.try_fd(OpenFiles::STDOUT_FD).map(system_file).ok_or_else(|| io::Error::other("Bad file descriptor"));
    let environment = || {
        let exported = context.shell.env().iter_exported();
        exported.map(|(name, variable)| (name.clone(), variable.value().to_cow_str(context.shell).into_owned())).collect()
    };
    let mut terminals = [false; 2];
    for (terminal, fd) in terminals.iter_mut().zip([OpenFiles::STDIN_FD, OpenFiles::STDOUT_FD]) {
        *terminal = context.try_fd(fd).is_some_and(|file| file.is_terminal());
    }
    let [in_is_tty, out_is_tty] = terminals;
    let mut io = Io {
        out: BufWriter::with_capacity(64 * 1024, Box::new(Watched(context.stdout()))),
        out_is_tty,
        in_is_tty,
        err: Box::new(context.stderr()),
        stdin: Box::new(Watched(context.stdin())),
        stdin_file: &stdin_file,
        stdout_file: &stdout_file,
        open_device: &open_device,
        absolute: &absolute,
        env: &env,
        system: &system,
        left_to: None,
        environment: &environment,
    };
    let status = run(&mut io, args);
    if let Some(program) = io.left_to.take() {
        return Err(program);
    }
    Ok(match io.out.flush() {
        Ok(()) => status,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => BROKEN_PIPE_STATUS,
        Err(e) => {
            io.complain(&context.command_name, &format!("write error: {}", os_error_text(&e)));
            1
        }
    })
}

/// How getopt words the first thing it does not know in an argument.
/// @param arg: the argument. @param known: the letters that may stand together before it.
pub(crate) fn unknown_option(arg: &str, known: &str) -> String {
    match arg.strip_prefix("--") {
        Some(long) => format!("unrecognized option '--{long}'"),
        None => format!("invalid option -- '{}'", arg[1..].chars().find(|c| !known.contains(*c)).unwrap_or('-')),
    }
}

/// Whether a write failed because the reader went away.
pub(crate) fn broken_pipe(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::BrokenPipe
}

/// Makes the brush builtin `$name` (command `$cmd`, described as `$what`)
/// around `$run: fn(&mut Io, &[&str]) -> u8`.
macro_rules! tool {
    ($name:ident, $cmd:literal, $what:literal, $run:path) => {
        #[doc = concat!("The `", $cmd, "` builtin: ", $what, ".")]
        pub struct $name {
            args: Vec<brush_core::commands::CommandArg>,
        }

        impl brush_core::builtins::ParseArgs for $name {
            fn content(
                name: &str,
                content_type: brush_core::builtins::ContentType,
                _options: &brush_core::builtins::ContentOptions,
            ) -> Result<String, brush_core::Error> {
                Ok(match content_type {
                    brush_core::builtins::ContentType::ShortDescription => format!("{name} - {}\n", $what),
                    _ => String::new(),
                })
            }

            fn parse(invocation: brush_core::builtins::Invocation<'_>) -> Result<Self, brush_core::builtins::UsageError> {
                Ok(Self { args: invocation.into_args() })
            }
        }

        impl<SE: brush_core::extensions::ShellExtensions> brush_core::builtins::Builtin<SE> for $name {
            type Error = brush_core::Error;

            /// Runs the tool.
            /// @param context: the running command.
            async fn execute(
                self,
                context: brush_core::commands::ExecutionContext<'_, SE>,
            ) -> Result<brush_core::ExecutionResult, Self::Error> {
                crate::tool::run_builtin(context, self.args, $run).await
            }
        }
    };
}
pub(crate) use tool;
