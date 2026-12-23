use std::io::Write;

use brush_core::traps::TrapSignal;
use brush_core::{ExecutionResult, builtins};

/// Manage signal traps.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct TrapCommand {
    /// List all signal names.
    #[arg(short = 'l')]
    list_signals: bool,

    /// Print registered trap commands.
    #[arg(short = 'p')]
    print_trap_commands: bool,

    #[arg(positional, double_dash = "automatic")]
    args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(TrapCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for TrapCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        mut context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        if self.list_signals {
            brush_core::traps::format_signals(context.stdout(), TrapSignal::iterator())?;
            return Ok(ExecutionResult::success());
        }

        if self.args.is_empty() {
            for (signal, _) in context.shell.traps().iter_handlers() {
                Self::display_handler(&context, signal)?;
            }
            return Ok(ExecutionResult::success());
        }

        if self.print_trap_commands {
            return Self::for_each_signal(&mut context, &self.args, |context, signal| {
                Self::display_handler(context, signal)
            });
        }

        // The first argument is the handler for the signals after it, or "-" to remove theirs.
        // Handlers are also removed where it's a signal's number, or a signal and the only one.
        let (first, rest) = (self.args[0].as_str(), &self.args[1..]);
        let is_signal = first.parse::<TrapSignal>().is_ok();
        let is_number = first.starts_with(|c: char| c.is_ascii_digit());
        if is_signal && (is_number || rest.is_empty()) {
            return Self::remove_handlers(&mut context, &self.args);
        }
        if rest.is_empty() {
            writeln!(
                context.stderr(),
                "{}: usage: trap [-lp] [[arg] signal_spec ...]",
                context.command_name
            )?;
            return builtins::misused(&context);
        }
        if first == "-" {
            return Self::remove_handlers(&mut context, rest);
        }

        // Our new source context is relative to the current position.
        // TODO(source-info): Provide the location of the specific token that makes up
        // `self.args[0]`.
        let source_info = context.shell.call_stack().current_pos_as_source_info();
        Self::for_each_signal(&mut context, rest, |context, signal| {
            context.shell.traps_mut().register_handler(
                signal,
                first.to_owned(),
                source_info.clone(),
            );
            Ok(())
        })
    }
}

impl TrapCommand {
    /// Does something for each of the signals named. One that isn't a signal is reported and
    /// fails the command, but the others are still seen to.
    fn for_each_signal<'a, SE: brush_core::ShellExtensions>(
        context: &mut brush_core::ExecutionContext<'a, SE>,
        names: &[String],
        mut action: impl FnMut(
            &mut brush_core::ExecutionContext<'a, SE>,
            TrapSignal,
        ) -> Result<(), brush_core::Error>,
    ) -> Result<ExecutionResult, brush_core::Error> {
        let mut result = ExecutionResult::success();
        for name in names {
            match name.parse() {
                Ok(signal) => action(context, signal)?,
                Err(error) => {
                    let error: brush_core::Error = error;
                    writeln!(context.stderr(), "{}: {error}", context.command_name)?;
                    result = ExecutionResult::general_error();
                }
            }
        }
        Ok(result)
    }

    /// Prints the handler of a signal, if it has one, as a command that sets it.
    fn display_handler(
        context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        signal: TrapSignal,
    ) -> Result<(), brush_core::Error> {
        if let Some(handler) = context.shell.traps().listed_handler(signal) {
            let quoted = handler.command.replace('\'', r"'\''");
            let line = format!("trap -- '{quoted}' {signal}\n");
            context
                .stdout()
                .write_all(&brush_core::rawbytes::encode(&line))?;
        }
        Ok(())
    }

    /// Has the signals named do what they do without a handler.
    fn remove_handlers(
        context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        names: &[String],
    ) -> Result<ExecutionResult, brush_core::Error> {
        Self::for_each_signal(context, names, |context, signal| {
            context.shell.traps_mut().remove_handlers(signal);
            Ok(())
        })
    }
}
