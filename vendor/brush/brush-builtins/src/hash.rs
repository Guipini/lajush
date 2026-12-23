use std::{
    io::Write,
    path::{Path, PathBuf},
};

use brush_core::{ExecutionResult, builtins, escape};

#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct HashCommand {
    /// Display paths in a format usable for input.
    #[arg(short = 'l')]
    display_as_usable_input: bool,

    /// Remove all entries.
    #[arg(short = 'r')]
    remove_all: bool,

    /// The path to associate with the names.
    #[arg(short = 'p', value_name = "PATH")]
    path_to_use: Option<PathBuf>,

    /// Remove entries associated with the given names.
    #[arg(short = 'd')]
    remove: bool,

    /// Display the paths associated with the names.
    #[arg(short = 't')]
    display_paths: bool,

    /// Names to process.
    #[arg(positional)]
    names: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(HashCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for HashCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        let mut result = ExecutionResult::success();
        let cmd = &context.command_name;

        // -d and -t need at least one name, and bash checks this before anything else.
        if (self.remove || self.display_paths) && self.names.is_empty() {
            let option = if self.remove { "-d" } else { "-t" };
            writeln!(
                context.stderr(),
                "{cmd}: {option}: option requires an argument"
            )?;
            return Ok(ExecutionResult::general_error());
        }

        if !context.shell.options().remember_command_locations {
            writeln!(context.stderr(), "{cmd}: hashing disabled")?;
            return Ok(ExecutionResult::general_error());
        }

        if self.remove_all {
            context.shell.program_location_cache_mut().reset();
        } else if self.remove {
            for name in &self.names {
                if !context.shell.program_location_cache_mut().unset(name) {
                    writeln!(context.stderr(), "{cmd}: {name}: not found")?;
                    result = ExecutionResult::general_error();
                }
            }
        } else if self.display_paths {
            for name in &self.names {
                if let Some(path) = context.shell.program_location_cache_mut().get(name) {
                    if self.display_as_usable_input {
                        writeln!(context.stdout(), "{}", as_input(name, &path))?;
                    } else {
                        let mut prefix = String::new();

                        if self.names.len() > 1 {
                            prefix.push_str(name.as_str());
                            prefix.push('\t');
                        }

                        writeln!(context.stdout(), "{prefix}{}", shown(&path))?;
                    }
                } else {
                    writeln!(context.stderr(), "{cmd}: {name}: not found")?;
                    result = ExecutionResult::general_error();
                }
            }
        } else if self.names.is_empty() {
            self.list(&context)?;
        } else if let Some(path) = &self.path_to_use {
            // The shell's working directory is its own state, not the process's, so a
            // relative path is resolved against it before it's inspected -- but reported as given.
            let is_dir = context.shell.absolute_path(path).is_dir();

            for name in &self.names {
                if is_dir {
                    writeln!(
                        context.stderr(),
                        "{cmd}: {}: Is a directory",
                        path.display()
                    )?;
                    result = ExecutionResult::general_error();
                    continue;
                }

                context
                    .shell
                    .program_location_cache_mut()
                    .set(name, path.clone());
            }
        } else {
            for name in &self.names {
                // Names with slashes are accepted silently, as are those of what's no program.
                let shell = &*context.shell;
                if name.contains('/')
                    || shell.funcs().get(name).is_some()
                    || shell.builtins().get(name).is_some_and(|b| b.is_enabled())
                {
                    continue;
                }

                // Remove from the cache if already hashed.
                let _ = context.shell.program_location_cache_mut().unset(name);

                // Hash the path
                if context
                    .shell
                    .find_first_executable_in_path_using_cache(name)
                    .is_none()
                {
                    writeln!(context.stderr(), "{cmd}: {name}: not found")?;
                    result = ExecutionResult::general_error();
                }
            }
        }

        Ok(result)
    }
}

/// Returns where a program is as the shell shows it.
///
/// # Arguments
///
/// * `path` - Where it is.
fn shown(path: &Path) -> String {
    let path = brush_core::sys::fs::shell_path(path.to_path_buf());
    path.to_string_lossy().into_owned()
}

/// Returns the command that has the shell remember where a program is.
///
/// # Arguments
///
/// * `name` - The program's name.
/// * `path` - Where it is.
fn as_input(name: &str, path: &Path) -> String {
    let path = shown(path);
    let path = escape::quote_if_needed(&path, escape::QuoteMode::BackslashEscape);
    format!("builtin hash -p {path} {name}")
}

impl HashCommand {
    /// Writes where the shell found programs.
    fn list<SE: brush_core::ShellExtensions>(
        &self,
        context: &brush_core::ExecutionContext<'_, SE>,
    ) -> Result<(), brush_core::Error> {
        let mut out = context.stdout();
        let known = context.shell.known_programs().unwrap_or_default();
        let mut programs = known.iter().peekable();
        if programs.peek().is_none() {
            // As input it's empty; bash says so in its POSIX mode only by saying nothing.
            if !context.shell.options().posix_mode {
                writeln!(out, "{}: hash table empty", context.command_name)?;
            }
            return Ok(());
        }
        if self.display_as_usable_input {
            for (name, path, _) in programs {
                writeln!(out, "{}", as_input(name, path))?;
            }
        } else {
            writeln!(out, "hits\tcommand")?;
            for (_, path, hits) in programs {
                writeln!(out, "{hits:4}\t{}", shown(path))?;
            }
        }
        Ok(())
    }
}
