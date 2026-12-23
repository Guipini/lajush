//! Where `read` and `mapfile` get their input from.

use std::io::{self, Write};

use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::terminal::{AutoModeGuard, Settings};
use brush_core::{ExecutionContext, ExecutionResult, ShellExtensions, ShellFd, scripts};

use crate::numeric;

/// Returns the file to read from and its number: the standard input, or the last of the
/// descriptors given. Returns `None` where that's not possible, which has been said.
///
/// # Arguments
///
/// * `context` - The running command.
/// * `descriptors` - The values of its `-u` options.
///
/// # Errors
///
/// Returns an error if the message can't be written.
pub(crate) fn open(
    context: &ExecutionContext<'_, impl ShellExtensions>,
    descriptors: &[String],
) -> Result<Option<(ShellFd, OpenFile)>, brush_core::Error> {
    let command = &context.command_name;
    let mut number = OpenFiles::STDIN_FD;
    for word in descriptors {
        let Some(given) = numeric::count(word).and_then(|n| ShellFd::try_from(n).ok()) else {
            writeln!(
                context.stderr(),
                "{command}: {word}: invalid file descriptor specification"
            )?;
            return Ok(None);
        };
        if context.try_fd(given).is_none() {
            writeln!(
                context.stderr(),
                "{command}: {given}: invalid file descriptor: Bad file descriptor"
            )?;
            return Ok(None);
        }
        number = given;
    }

    let file = context.try_fd(number);
    if file.is_none() {
        writeln!(
            context.stderr(),
            "{command}: read error: {number}: Bad file descriptor"
        )?;
    }
    Ok(file.map(|file| (number, file)))
}

/// Says that reading failed, and returns what the command ends with then.
///
/// # Arguments
///
/// * `context` - The running command.
/// * `number` - The descriptor it read from.
/// * `error` - What went wrong.
///
/// # Errors
///
/// Returns an error if the message can't be written.
pub(crate) fn failed(
    context: &ExecutionContext<'_, impl ShellExtensions>,
    number: ShellFd,
    error: &io::Error,
) -> Result<ExecutionResult, brush_core::Error> {
    let command = &context.command_name;
    let text = scripts::system_text(error);
    writeln!(context.stderr(), "{command}: read error: {number}: {text}")?;
    Ok(ExecutionResult::general_error())
}

/// Has a terminal give each character as it's typed, until the guard is dropped. Returns `None`
/// for anything else.
///
/// # Arguments
///
/// * `file` - The file that's read.
/// * `echoes` - Whether what's typed is shown.
///
/// # Errors
///
/// Returns an error if the terminal refuses.
pub(crate) fn set_terminal(
    file: &OpenFile,
    echoes: bool,
) -> Result<Option<AutoModeGuard>, brush_core::Error> {
    let mode = AutoModeGuard::new(file.to_owned()).ok();
    if let Some(mode) = &mode {
        let settings = Settings::builder()
            .line_input(false)
            .interrupt_signals(false)
            .echo_input(echoes)
            .build();
        mode.apply_settings(&settings)?;
    }
    Ok(mode)
}
