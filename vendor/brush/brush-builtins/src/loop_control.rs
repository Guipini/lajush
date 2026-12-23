//! What `break` and `continue` have in common.

use std::io::Write;

use brush_core::{ExecutionControlFlow, ExecutionExitCode, ExecutionResult, builtins};

use crate::numeric;

/// Returns what `help` says of one of the two.
///
/// # Arguments
///
/// * `name` - The command.
/// * `content_type` - What is asked for.
/// * `summary` - What the command does.
/// * `count` - What its argument is.
pub(crate) fn content(
    name: &str,
    content_type: builtins::ContentType,
    summary: &str,
    count: &str,
) -> Result<String, brush_core::Error> {
    match content_type {
        builtins::ContentType::DetailedHelp => {
            Ok(format!("{summary}\n\nUsage: {name} [N]\n\n  N  {count}\n"))
        }
        builtins::ContentType::ShortUsage => Ok(format!("{name}: {name} [N]\n")),
        builtins::ContentType::ShortDescription => Ok(format!("{name} - {summary}\n")),
        builtins::ContentType::ManPage => brush_core::error::unimp("man page not yet implemented"),
    }
}

/// Leaves as many loops as asked, as bash does: at most those there are, and all of them for a
/// count that's out of range.
///
/// # Arguments
///
/// * `context` - The running command.
/// * `args` - Its arguments.
/// * `flow` - Makes the transition out of the innermost loop and as many others as it's given.
pub(crate) fn leave(
    context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    args: &[String],
    flow: impl FnOnce(usize) -> ExecutionControlFlow,
) -> Result<ExecutionResult, brush_core::Error> {
    let name = &context.command_name;
    let args = match args {
        [first, rest @ ..] if first == "--" => rest,
        args => args,
    };

    let depth = context.shell.loop_depth();
    if depth == 0 {
        writeln!(
            context.stderr(),
            "{name}: only meaningful in a `for', `while', or `until' loop"
        )?;
        return Ok(ExecutionResult::success());
    }

    let count = match args.first() {
        None => 1,
        Some(count) => {
            let Some(number) = numeric::whole(count) else {
                writeln!(
                    context.stderr(),
                    "{name}: {count}: numeric argument required"
                )?;
                return Ok(ends_the_shell(ExecutionExitCode::Custom(128)));
            };
            if args.len() > 1 {
                writeln!(context.stderr(), "{name}: too many arguments")?;
                return Ok(ends_the_shell(ExecutionExitCode::GeneralError));
            }
            number
        }
    };

    let mut result = ExecutionResult::success();
    result.next_control_flow = if count <= 0 {
        writeln!(
            context.stderr(),
            "{name}: {}: loop count out of range",
            args[0]
        )?;
        result.exit_code = ExecutionExitCode::GeneralError;
        ExecutionControlFlow::BreakLoop { levels: depth - 1 }
    } else {
        flow(usize::try_from(count).map_or(depth, |count| count.min(depth)) - 1)
    };
    Ok(result)
}

fn ends_the_shell(exit_code: ExecutionExitCode) -> ExecutionResult {
    let mut result = ExecutionResult::from(exit_code);
    result.next_control_flow = ExecutionControlFlow::ExitShell;
    result
}
