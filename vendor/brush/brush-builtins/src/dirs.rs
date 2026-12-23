use std::fmt::{Display, Write as _};
use std::io::Write as _;

use brush_core::builtins::{Invocation, UsageError};
use brush_core::{ExecutionResult, builtins};

#[derive(Debug, thiserror::Error)]
pub(crate) enum DirError {
    /// Directory stack is empty.
    #[error("directory stack empty")]
    DirStackEmpty,

    /// The directory stack has no such entry.
    #[error("{0}: directory stack index out of range")]
    NoSuchEntry(String),

    /// There are more directories than one.
    #[error("too many arguments")]
    TooManyArguments,

    /// There is no other directory to exchange with the current one.
    #[error("no other directory")]
    NoOtherDirectory,

    /// A shell error occurred.
    #[error(transparent)]
    ShellError(#[from] brush_core::Error),
}

impl From<&DirError> for brush_core::ExecutionExitCode {
    fn from(value: &DirError) -> Self {
        match value {
            DirError::DirStackEmpty
            | DirError::NoSuchEntry(_)
            | DirError::TooManyArguments
            | DirError::NoOtherDirectory => Self::GeneralError,
            DirError::ShellError(e) => e.into(),
        }
    }
}

impl brush_core::BuiltinError for DirError {
    fn as_io_error(&self) -> Option<&std::io::Error> {
        match self {
            Self::ShellError(e) => e.as_io_error(),
            _ => None,
        }
    }
}

/// Which entry of the directory stack is meant: a number, counted from the working directory
/// (`+N`) or from the other end (`-N`).
#[derive(Clone, Copy)]
pub(crate) enum StackEntry {
    FromFirst(usize),
    FromLast(usize),
}

impl StackEntry {
    /// Reads `+N` or `-N`; `None` for a word that starts with neither sign.
    ///
    /// # Arguments
    ///
    /// * `word` - The word.
    pub(crate) fn parse(word: &str) -> Option<Result<Self, std::num::ParseIntError>> {
        let (is_first, number) = match word.strip_prefix('+') {
            Some(number) => (true, number),
            None => (false, word.strip_prefix('-')?),
        };
        Some(number.parse().map(|number| {
            if is_first {
                Self::FromFirst(number)
            } else {
                Self::FromLast(number)
            }
        }))
    }

    /// Returns the entry's place, counted from the working directory.
    ///
    /// # Arguments
    ///
    /// * `below` - How many entries there are below the working directory.
    /// * `is_signed` - Whether to name the entry with its sign, if there's no such one.
    pub(crate) fn place(self, below: usize, is_signed: bool) -> Result<usize, DirError> {
        let (sign, number, place) = match self {
            Self::FromFirst(number) => ("+", number, Some(number)),
            Self::FromLast(number) => ("-", number, below.checked_sub(number)),
        };
        match place {
            Some(place) if place <= below => Ok(place),
            _ if below == 0 => Err(DirError::DirStackEmpty),
            _ if is_signed => Err(DirError::NoSuchEntry(std::format!("{sign}{number}"))),
            _ => Err(DirError::NoSuchEntry(number.to_string())),
        }
    }
}

/// The arguments of `dirs`, `pushd` and `popd`, whose options and entries both start with a sign.
#[derive(Default)]
pub(crate) struct StackArgs {
    /// The options.
    pub options: String,
    /// The entry.
    pub entry: Option<StackEntry>,
    /// The other words.
    pub words: Vec<String>,
}

impl StackArgs {
    /// Parses them.
    ///
    /// # Arguments
    ///
    /// * `invocation` - The command.
    /// * `options` - The letters of the command's options.
    /// * `usage` - How the command is used.
    pub(crate) fn parse(
        invocation: Invocation<'_>,
        options: &str,
        usage: &str,
    ) -> Result<Self, UsageError> {
        let name = invocation.name();
        let mut parsed = Self::default();
        let mut are_options = true;
        for word in invocation.into_args() {
            let word = String::from(word);
            let letters = word.strip_prefix('-').unwrap_or_default();
            if !are_options || word == "-" {
                parsed.words.push(word);
            } else if word == "--" {
                are_options = false;
            } else if !letters.is_empty() && letters.chars().all(|c| options.contains(c)) {
                parsed.options.push_str(letters);
            } else {
                match StackEntry::parse(&word) {
                    Some(Ok(entry)) => parsed.entry = Some(entry),
                    Some(Err(_)) => return Err(misused(name, &word, "invalid number", usage)),
                    None => parsed.words.push(word),
                }
            }
        }
        Ok(parsed)
    }
}

/// Returns the command's help as an error, if it's asked for.
///
/// # Arguments
///
/// * `invocation` - The command.
pub(crate) fn help_asked<T: builtins::ParseArgs>(
    invocation: &Invocation<'_>,
) -> Result<(), UsageError> {
    let mut args = invocation.args().iter();
    if args.next().is_none_or(|arg| arg.to_string() != "--help") {
        return Ok(());
    }
    let options = builtins::ContentOptions::default();
    let help = T::content(
        invocation.name(),
        builtins::ContentType::DetailedHelp,
        &options,
    );
    Err(help.map_or_else(|e| UsageError::new(e.to_string()), UsageError::help))
}

/// Returns the error for a word a command can't be given.
///
/// # Arguments
///
/// * `name` - The command's name.
/// * `word` - The word.
/// * `problem` - What's wrong with it.
/// * `usage` - How the command is used.
pub(crate) fn misused(name: &str, word: &str, problem: impl Display, usage: &str) -> UsageError {
    UsageError::new(std::format!(
        "{name}: {word}: {problem}\n{name}: usage: {name} {usage}"
    ))
}

/// Manage the current directory stack.
///
/// `+N` shows the Nth entry counting from the working directory, which is number 0, and `-N` the
/// one counting from the other end.
#[derive(Default, winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct DirsCommand {
    /// Clear the directory stack.
    #[arg(short = 'c')]
    clear: bool,

    /// Don't tilde-shorten paths.
    #[arg(short = 'l')]
    tilde_long: bool,

    /// Print one directory per line instead of all on one line.
    #[arg(short = 'p')]
    print_one_per_line: bool,

    /// Print one directory per line with its index.
    #[arg(short = 'v')]
    print_one_per_line_with_index: bool,

    /// The entry to show, instead of all.
    #[arg(skip)]
    entry: Option<StackEntry>,
}

brush_winnow_args_adapter::impl_parse_args!(DirsCommand, parse = parse);

fn parse(invocation: Invocation<'_>) -> Result<DirsCommand, UsageError> {
    const USAGE: &str = "[-clpv] [+N] [-N]";

    help_asked::<DirsCommand>(&invocation)?;
    let name = invocation.name();
    let args = StackArgs::parse(invocation, "clpv", USAGE)?;
    if let Some(word) = args.words.first() {
        return Err(misused(name, word, "invalid option", USAGE));
    }
    Ok(DirsCommand {
        clear: args.options.contains('c'),
        tilde_long: args.options.contains('l'),
        print_one_per_line: args.options.contains('p'),
        print_one_per_line_with_index: args.options.contains('v'),
        entry: args.entry,
    })
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for DirsCommand {
    type Error = DirError;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        if self.clear {
            context.shell.directory_stack_mut().clear();
            return Ok(ExecutionResult::success());
        }
        self.list(&context)?;
        Ok(ExecutionResult::success())
    }
}

impl DirsCommand {
    /// Writes the entries of the directory stack.
    ///
    /// # Arguments
    ///
    /// * `context` - The context of the command.
    pub(crate) fn list<SE: brush_core::ShellExtensions>(
        &self,
        context: &brush_core::ExecutionContext<'_, SE>,
    ) -> Result<(), DirError> {
        let shell = &*context.shell;
        let below = shell.directory_stack();
        let shown = match self.entry {
            Some(entry) => {
                let place = entry.place(below.len(), false)?;
                place..=place
            }
            None => 0..=below.len(),
        };
        let separator = if self.print_one_per_line || self.print_one_per_line_with_index {
            '\n'
        } else {
            ' '
        };

        let mut text = String::new();
        for place in shown {
            if !text.is_empty() {
                text.push(separator);
            }
            if self.print_one_per_line_with_index {
                let _ = write!(text, "{place:2}  ");
            }
            let dir = match below.len().checked_sub(place) {
                Some(index) if place > 0 => below[index].as_path(),
                _ => shell.working_dir(),
            };
            let dir = dir.to_string_lossy().into_owned();
            text.push_str(&if self.tilde_long {
                dir
            } else {
                shell.tilde_shorten(dir)
            });
        }
        writeln!(context.stdout(), "{text}").map_err(brush_core::Error::from)?;
        Ok(())
    }
}
