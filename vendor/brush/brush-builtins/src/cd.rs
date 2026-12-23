use std::io::Write;
use std::path::{Component, Path, PathBuf};

use brush_core::{ExecutionResult, builtins, error};

/// Change the current shell working directory.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct CdCommand {
    /// Force following symlinks.
    #[arg(short = 'L', overrides = "-P")]
    force_follow_symlinks: bool,

    /// Use physical dir structure without following symlinks.
    #[arg(short = 'P', overrides = "-L")]
    use_physical_dir: bool,

    /// With `-P`, fail if the new working directory can't be told; it does so anyway.
    #[arg(short = 'e')]
    _exit_on_failed_cwd_resolution: bool,

    /// Show file with extended attributes as a dir with extended
    /// attributes.
    #[arg(short = '@')]
    file_with_xattr_as_dir: bool,

    /// By default it is the value of the HOME shell variable. If `TARGET_DIR` is "-", it is
    /// converted to $OLDPWD. One that isn't absolute, and doesn't start with "." or "..", is
    /// looked for in the directories of $CDPATH first.
    #[arg(positional)]
    target_dir: Option<String>,

    /// There can only be one directory.
    #[arg(positional, hide)]
    others: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(CdCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for CdCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        mut context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        // TODO(cd): implement 'cd -@'
        if self.file_with_xattr_as_dir {
            return error::unimp("cd -@");
        }
        if !self.others.is_empty() {
            writeln!(
                context.stderr(),
                "{}: too many arguments",
                context.command_name
            )?;
            return Ok(ExecutionResult::general_error());
        }

        let is_physical = self.use_physical_dir
            || (!self.force_follow_symlinks
                && context
                    .shell
                    .options()
                    .do_not_resolve_symlinks_when_changing_dir);
        change_dir(&mut context, self.target_dir.as_deref(), is_physical)
    }
}

/// Changes the shell's working directory as `cd` does.
///
/// # Arguments
///
/// * `context` - The context of the command.
/// * `target` - Where to go to: `-` for `$OLDPWD`; `$HOME`, if it's nothing.
/// * `is_physical` - Whether the working directory's path is to have no symbolic links.
pub(crate) fn change_dir<SE: brush_core::ShellExtensions>(
    context: &mut brush_core::ExecutionContext<'_, SE>,
    target: Option<&str>,
    is_physical: bool,
) -> Result<ExecutionResult, brush_core::Error> {
    let variable = match target {
        None => Some("HOME"),
        Some("-") => Some("OLDPWD"),
        Some(_) => None,
    };
    let target = if let Some(variable) = variable {
        let Some(value) = context.shell.env_str(variable) else {
            let name = &context.command_name;
            writeln!(context.stderr(), "{name}: {variable} not set")?;
            return Ok(ExecutionResult::general_error());
        };
        value.into_owned()
    } else {
        target.unwrap_or_default().to_owned()
    };
    if target.is_empty() {
        // Nothing leads nowhere else.
        let here = context.shell.working_dir().to_path_buf();
        context.shell.set_working_dir(here)?;
        return Ok(ExecutionResult::success());
    }

    // As the standard has it, a directory that isn't the one written is said.
    let found = if variable.is_none() {
        enter_from_cdpath(context, &target, is_physical)
    } else {
        None
    };
    let is_shown = if let Some(is_shown) = found {
        is_shown
    } else if let Err(error) = enter(context, &target, is_physical) {
        // The name may be that of a variable that holds the directory.
        let value = if variable.is_none() && context.shell.options().cdable_vars {
            context.shell.env_str(&target).map(|v| v.into_owned())
        } else {
            None
        };
        let is_entered = value.is_some_and(|dir| enter(context, &dir, is_physical).is_ok());
        if !is_entered {
            return Err(error);
        }
        true
    } else {
        variable == Some("OLDPWD")
    };
    if is_shown {
        let dir = context.shell.working_dir().to_string_lossy();
        writeln!(context.stdout(), "{dir}")?;
    }
    Ok(ExecutionResult::success())
}

/// Goes to a directory in one of `$CDPATH`'s. Returns `None` if there's none, and otherwise
/// whether to say which it is.
fn enter_from_cdpath<SE: brush_core::ShellExtensions>(
    context: &mut brush_core::ExecutionContext<'_, SE>,
    target: &str,
    is_physical: bool,
) -> Option<bool> {
    let first = Path::new(target).components().next();
    if !matches!(first, Some(Component::Normal(_))) {
        return None;
    }
    let dirs = context.shell.env_str("CDPATH")?;
    let dirs: Vec<PathBuf> = brush_core::sys::fs::split_paths(dirs.as_ref()).collect();
    for dir in dirs {
        // Nothing is the working directory, and there it's as without `CDPATH`.
        let is_here = dir.as_os_str().is_empty();
        let candidate = dir.join(target);
        if enter(context, &candidate.to_string_lossy(), is_physical).is_ok() {
            return Some(!is_here);
        }
    }
    None
}

/// Goes to a directory.
fn enter<SE: brush_core::ShellExtensions>(
    context: &mut brush_core::ExecutionContext<'_, SE>,
    dir: &str,
    is_physical: bool,
) -> Result<(), brush_core::Error> {
    if is_physical {
        // One that isn't there is reported by its name as written.
        if let Ok(dir) = brush_core::sys::fs::real_path(&context.shell.absolute_path(dir)) {
            return context.shell.set_working_dir(dir);
        }
    }
    context.shell.set_working_dir(dir)
}
