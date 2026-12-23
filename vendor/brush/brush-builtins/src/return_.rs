use std::io::Write;

use brush_core::{ExecutionControlFlow, builtins};

use crate::numeric;

/// Return from the current function.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct ReturnCommand {
    /// The exit code to return.
    #[arg(positional, value_name = "CODE")]
    args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(
    ReturnCommand,
    parse = |invocation| Ok(Self {
        args: numeric::args(invocation)
    })
);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for ReturnCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        let mut result = numeric::operand(&context, &self.args)?.status(context.shell);
        if context.shell.in_function() || context.shell.in_sourced_script() {
            context.shell.note_return();
            result.next_control_flow = ExecutionControlFlow::ReturnFromFunctionOrScript;
            return Ok(result);
        }

        let command = &context.command_name;
        writeln!(
            context.stderr(),
            "{command}: can only `return' from a function or sourced script"
        )?;
        builtins::misused(&context)
    }
}
