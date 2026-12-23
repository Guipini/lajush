use brush_core::builtins::{Invocation, UsageError};
use brush_core::{ExecutionResult, builtins};

use crate::dirs::{DirError, DirsCommand, StackArgs, StackEntry, misused};

/// Pop a path from the current directory stack.
///
/// `+N` drops its Nth entry, counting from the working directory, which is number 0, and `-N`
/// the one counting from the other end.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct PopdCommand {
    /// Pop the path without changing the current working directory.
    #[arg(short = 'n')]
    no_directory_change: bool,

    /// The entry to drop.
    #[arg(skip)]
    entry: Option<StackEntry>,
}

brush_winnow_args_adapter::impl_parse_args!(PopdCommand, parse = parse);

fn parse(invocation: Invocation<'_>) -> Result<PopdCommand, UsageError> {
    const USAGE: &str = "[-n] [+N | -N]";

    crate::dirs::help_asked::<PopdCommand>(&invocation)?;
    let name = invocation.name();
    let args = StackArgs::parse(invocation, "n", USAGE)?;
    if let Some(word) = args.words.first() {
        return Err(misused(name, word, "invalid argument", USAGE));
    }
    Ok(PopdCommand {
        no_directory_change: args.options.contains('n'),
        entry: args.entry,
    })
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for PopdCommand {
    type Error = DirError;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        let stack = context.shell.directory_stack();
        let Some(top) = stack.last() else {
            return Err(DirError::DirStackEmpty);
        };
        let place = match self.entry {
            Some(entry) => entry.place(stack.len(), true)?,
            None => 0,
        };

        // Without the first entry, the next one is the working directory.
        if place == 0 && !self.no_directory_change {
            let top = top.clone();
            context.shell.set_working_dir(&top)?;
        }
        let stack = context.shell.directory_stack_mut();
        stack.remove(stack.len() - place.max(1));

        // Display dirs. The change to the stack decides the status, not the listing.
        let _ = DirsCommand::default().list(&context);
        Ok(ExecutionResult::success())
    }
}
