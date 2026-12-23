use brush_core::{ExecutionControlFlow, ExecutionResult, builtins};

use crate::{loop_control, numeric};

/// Goes on with the next turn of a `for`, `while` or `until` loop.
pub(crate) struct ContinueCommand {
    args: Vec<String>,
}

impl builtins::ParseArgs for ContinueCommand {
    fn content(
        name: &str,
        content_type: builtins::ContentType,
        _options: &builtins::ContentOptions,
    ) -> Result<String, brush_core::Error> {
        loop_control::content(
            name,
            content_type,
            "Goes on with the next turn of a for, while or until loop.",
            "which enclosing loop to resume, counted from the innermost; 1 if not given",
        )
    }

    fn parse(invocation: builtins::Invocation<'_>) -> Result<Self, builtins::UsageError> {
        Ok(Self {
            args: numeric::args(invocation),
        })
    }
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for ContinueCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        loop_control::leave(&context, &self.args, |levels| {
            ExecutionControlFlow::ContinueLoop { levels }
        })
    }
}
