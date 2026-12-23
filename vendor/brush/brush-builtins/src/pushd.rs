use brush_core::builtins::{Invocation, UsageError};
use brush_core::{ExecutionResult, builtins};

use crate::dirs::{DirError, DirsCommand, StackArgs, StackEntry};

/// Push a path onto the current directory stack.
///
/// `+N` turns the stack so that its Nth entry, counting from the working directory, which is
/// number 0, comes first and becomes the working directory; `-N` the one counting from the other
/// end.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct PushdCommand {
    /// Push the path without changing the current working directory.
    #[arg(short = 'n')]
    no_directory_change: bool,

    /// Directory to push on the directory stack. Without one, the top two
    /// directories on the stack are exchanged.
    #[arg(positional)]
    dir: Option<String>,

    /// The entry to have first.
    #[arg(skip)]
    entry: Option<StackEntry>,

    /// Whether there are more directories.
    #[arg(skip)]
    has_others: bool,
}

brush_winnow_args_adapter::impl_parse_args!(PushdCommand, parse = parse);

fn parse(invocation: Invocation<'_>) -> Result<PushdCommand, UsageError> {
    crate::dirs::help_asked::<PushdCommand>(&invocation)?;
    let args = StackArgs::parse(invocation, "n", "[-n] [+N | -N | dir]")?;
    let mut words = args.words.into_iter();
    Ok(PushdCommand {
        no_directory_change: args.options.contains('n'),
        dir: words.next(),
        entry: args.entry,
        has_others: words.next().is_some(),
    })
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for PushdCommand {
    type Error = DirError;

    async fn execute(
        self,
        mut context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        if self.has_others {
            return Err(DirError::TooManyArguments);
        }

        let below = context.shell.directory_stack().len();
        if let Some(dir) = &self.dir {
            let pushed = if self.no_directory_change {
                std::path::PathBuf::from(dir)
            } else {
                let previous = context.shell.working_dir().to_path_buf();
                let result = crate::cd::change_dir(&mut context, Some(dir), false)?;
                if !result.is_success() {
                    return Ok(result);
                }
                previous
            };
            context.shell.directory_stack_mut().push(pushed);
        } else {
            let place = match self.entry {
                Some(entry) if below > 0 => entry.place(below, true)?,
                Some(_) => return Err(DirError::DirStackEmpty),
                None if below > 0 => 1,
                None => return Err(DirError::NoOtherDirectory),
            };
            // As in bash, -n leaves both the stack and the current directory alone here.
            if self.no_directory_change {
                return Ok(ExecutionResult::success());
            }
            self.turn(&mut context, place)?;
        }

        // Display dirs. The change to the stack decides the status, not the listing.
        let _ = DirsCommand::default().list(&context);
        Ok(ExecutionResult::success())
    }
}

impl PushdCommand {
    /// Has the entry at `place` first: with a place given it's turned to, and else exchanged
    /// with the working directory.
    fn turn<SE: brush_core::ShellExtensions>(
        &self,
        context: &mut brush_core::ExecutionContext<'_, SE>,
        place: usize,
    ) -> Result<(), DirError> {
        let shell = &mut *context.shell;
        // The stack as it's shown, from the working directory on.
        let mut entries = vec![shell.working_dir().to_path_buf()];
        entries.extend(shell.directory_stack().iter().rev().cloned());
        if self.entry.is_some() {
            entries.rotate_left(place);
        } else {
            entries.swap(0, place);
        }

        shell.set_working_dir(&entries[0])?;
        let below = entries.drain(1..).rev().collect();
        *shell.directory_stack_mut() = below;
        Ok(())
    }
}
