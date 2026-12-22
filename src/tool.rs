//! A frame for smaller in-process commands (`cmp`, `rev`, `xxd`, …), whose
//! functions take arguments and an [`Io`] and return the exit status.

use std::io::{self, BufWriter, Read, Write};
use std::path::PathBuf;

use brush_core::commands::ExecutionContext;
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::OpenFiles;

use crate::builtin_io::{BROKEN_PIPE_STATUS, device, os_error_text};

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
    open_device: &'a dyn Fn(&str) -> Option<Box<dyn Read>>,
    /// Makes a name absolute against the shell's folder.
    pub absolute: &'a dyn Fn(&str) -> PathBuf,
    env: &'a dyn Fn(&str) -> Option<String>,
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
            Ok(Box::new(std::fs::File::open(path)?))
        })
    }

    /// Standard input itself, for a reader that keeps it; nothing is left to read here.
    pub fn take_stdin(&mut self) -> Box<dyn Read> {
        std::mem::replace(&mut self.stdin, Box::new(io::empty()))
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

    /// `tool: name: reason` for an I/O error on `name`.
    pub fn complain_io(&mut self, tool: &str, name: &str, e: &io::Error) {
        let reason = os_error_text(e);
        let _ = writeln!(self.err, "{tool}: {name}: {reason}");
    }
}

/// @param context: execution context. @param args: command arguments.
/// @param run: command function; a closed pipe gives [`BROKEN_PIPE_STATUS`].
pub(crate) fn run_tool<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, args: &[&str], run: fn(&mut Io, &[&str]) -> u8) -> u8 {
    let open_device = |name: &str| -> Option<Box<dyn Read>> { device(context, name).map(|f| Box::new(f) as Box<dyn Read>) };
    let absolute = |name: &str| context.shell.absolute_path(name);
    let env = |name: &str| context.shell.env_str(name).map(std::borrow::Cow::into_owned);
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
        out: BufWriter::with_capacity(64 * 1024, Box::new(context.stdout())),
        out_is_tty,
        in_is_tty,
        err: Box::new(context.stderr()),
        stdin: Box::new(context.stdin()),
        open_device: &open_device,
        absolute: &absolute,
        env: &env,
        environment: &environment,
    };
    let status = run(&mut io, args);
    match io.out.flush() {
        Ok(()) => status,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => BROKEN_PIPE_STATUS,
        Err(e) => {
            let _ = writeln!(io.err, "write error: {}", os_error_text(&e));
            1
        }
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

            async fn execute(
                self,
                context: brush_core::commands::ExecutionContext<'_, SE>,
            ) -> Result<brush_core::ExecutionResult, Self::Error> {
                let args = crate::builtin_io::arg_texts(&self.args);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                Ok(brush_core::ExecutionResult::new(crate::tool::run_tool(&context, &args, $run)))
            }
        }
    };
}
pub(crate) use tool;
