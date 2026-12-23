use brush_core::{ExecutionControlFlow, builtins};

use crate::numeric;

/// Exit the shell.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct ExitCommand {
    /// The exit code to return.
    #[arg(positional, value_name = "CODE")]
    args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(
    ExitCommand,
    parse = |invocation| Ok(Self {
        args: numeric::args(invocation)
    })
);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for ExitCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        let mut result = numeric::operand(&context, &self.args)?.status(context.shell);
        result.next_control_flow = ExecutionControlFlow::ExitShell;
        Ok(result)
    }
}
