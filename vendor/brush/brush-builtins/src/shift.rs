use std::io::Write;

use brush_core::{ExecutionResult, builtins};

use crate::numeric::{self, Operand};

/// Shift positional arguments.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct ShiftCommand {
    /// Number of positions to shift the arguments by (defaults to 1).
    #[arg(positional, value_name = "N")]
    args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(
    ShiftCommand,
    parse = |invocation| Ok(Self {
        args: numeric::args(invocation)
    })
);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for ShiftCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        let number = match numeric::operand(&context, &self.args)? {
            Operand::None => 1,
            Operand::Number(number) => number,
            Operand::NotANumber => return Ok(ExecutionResult::general_error()),
        };

        let is_verbose = context.shell.options().shift_verbose;
        let args = context.shell.current_shell_args_mut();
        if let Some(number) = usize::try_from(number).ok().filter(|n| *n <= args.len()) {
            args.drain(..number);
            return Ok(ExecutionResult::success());
        }

        if number < 0 || is_verbose {
            let command = &context.command_name;
            writeln!(
                context.stderr(),
                "{command}: {number}: shift count out of range"
            )?;
        }
        Ok(ExecutionResult::general_error())
    }
}
