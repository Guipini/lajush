use brush_core::{ExecutionControlFlow, ExecutionResult, builtins};

use crate::{loop_control, numeric};

/// Exits from a `for`, `while` or `until` loop.
pub(crate) struct BreakCommand {
    args: Vec<String>,
}

impl builtins::ParseArgs for BreakCommand {
    fn content(
        name: &str,
        content_type: builtins::ContentType,
        _options: &builtins::ContentOptions,
    ) -> Result<String, brush_core::Error> {
        loop_control::content(
            name,
            content_type,
            "Exits from a for, while or until loop.",
            "which enclosing loop to break out of, counted from the innermost; 1 if not given",
        )
    }

    fn parse(invocation: builtins::Invocation<'_>) -> Result<Self, builtins::UsageError> {
        Ok(Self {
            args: numeric::args(invocation),
        })
    }
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for BreakCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        loop_control::leave(&context, &self.args, |levels| {
            ExecutionControlFlow::BreakLoop { levels }
        })
    }
}
