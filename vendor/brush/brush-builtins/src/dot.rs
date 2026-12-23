use std::io::Write as _;

use brush_core::{builtins, error};

/// Evaluate the provided script in the current shell environment.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct DotCommand {
    /// The script to evaluate: a name alone is looked for in the folders of `PATH` first, unless
    /// `sourcepath` is off, and then in the current one.
    #[arg(positional, value_name = "filename", double_dash = "automatic")]
    script_path: Option<String>,

    /// Any arguments to be passed as positional parameters to the script.
    #[arg(positional, value_name = "arguments", allow_negative_numbers)]
    script_args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(DotCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for DotCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        let Some(name) = self.script_path else {
            let command = &context.command_name;
            writeln!(context.stderr(), "{command}: filename argument required")?;
            writeln!(
                context.stderr(),
                "{command}: usage: {command} filename [arguments]"
            )?;
            return builtins::misused(&context);
        };

        let options = context.shell.options();
        let (is_posix, searches_path) = (options.posix_mode, options.source_builtin_searches_path);
        let is_name = !name.is_empty() && !name.contains(std::path::is_separator);
        let found = if is_name && searches_path {
            context.shell.find_script_in_path(&name)
        } else {
            None
        };
        let path = match found {
            Some(path) => path,
            None if is_name && is_posix => {
                return Err(error::ErrorKind::ScriptNotInPath(name).into());
            }
            None => name.into(),
        };

        context
            .shell
            .source_script(path, self.script_args.iter(), &context.params)
            .await
    }
}
