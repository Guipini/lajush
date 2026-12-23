//! Whole numbers among the arguments of builtins.

use std::io::Write;

use brush_core::{ExecutionExitCode, ExecutionResult, builtins};

/// Returns the whole number in decimal that a word stands for; there may be blanks around it.
///
/// # Arguments
///
/// * `word` - The word.
pub(crate) fn whole(word: &str) -> Option<i64> {
    word.trim_ascii().parse().ok()
}

/// Returns how many of something a word asks for, which can't be fewer than none.
///
/// # Arguments
///
/// * `word` - The word.
pub(crate) fn count(word: &str) -> Option<usize> {
    whole(word).and_then(|number| number.try_into().ok())
}

/// Returns what's said of a word that should be a number.
///
/// # Arguments
///
/// * `word` - The word.
pub(crate) const fn problem(word: &str) -> &'static str {
    match word.as_bytes() {
        [b'0', b'x' | b'X', ..] => "invalid hex number",
        [b'0', b'0'..=b'9', ..] => "invalid octal number",
        _ => "invalid number",
    }
}

/// Returns the arguments of an invocation as they are: `-1` is a number here, not an option.
///
/// # Arguments
///
/// * `invocation` - The command line.
pub(crate) fn args(invocation: builtins::Invocation<'_>) -> Vec<String> {
    invocation
        .into_args()
        .into_iter()
        .map(String::from)
        .collect()
}

/// What the arguments of a command that takes one number at most say.
pub(crate) enum Operand {
    /// There are none.
    None,
    /// The number.
    Number(i64),
    /// The argument isn't a number, which has been said.
    NotANumber,
}

impl Operand {
    /// Returns the status that `exit` and `return` leave with.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell.
    pub(crate) fn status(
        &self,
        shell: &brush_core::Shell<impl brush_core::ShellExtensions>,
    ) -> ExecutionResult {
        match self {
            Self::None => ExecutionResult::new(shell.status_to_leave_with()),
            Self::Number(number) => {
                // Only the lowest byte is anyone's to see.
                let [status, ..] = number.to_le_bytes();
                ExecutionResult::new(status)
            }
            Self::NotANumber => ExecutionExitCode::InvalidUsage.into(),
        }
    }
}

/// Returns the number that a command was given.
///
/// # Arguments
///
/// * `context` - The running command.
/// * `args` - Its arguments.
///
/// # Errors
///
/// Returns an error for more than one argument. The rest of the line isn't run then.
pub(crate) fn operand(
    context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    args: &[String],
) -> Result<Operand, brush_core::Error> {
    let args = match args {
        [first, rest @ ..] if first == "--" => rest,
        args => args,
    };
    let Some(first) = args.first() else {
        return Ok(Operand::None);
    };
    let Some(number) = whole(first) else {
        let command = &context.command_name;
        writeln!(
            context.stderr(),
            "{command}: {first}: numeric argument required"
        )?;
        return Ok(Operand::NotANumber);
    };
    if args.len() > 1 {
        let error = brush_core::Error::from(brush_core::ErrorKind::TooManyArguments);
        return Err(error.abandoning_command());
    }
    Ok(Operand::Number(number))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_decimal_and_may_have_blanks_around_them() {
        let numbers = [
            "7", " 7", "7 ", "+7", "007", "-7", "", " ", "7x", "0x7", "1e1",
        ];
        let found: Vec<_> = numbers.iter().map(|word| whole(word)).collect();
        let seven = Some(7);
        assert_eq!(
            found,
            [
                seven,
                seven,
                seven,
                seven,
                seven,
                Some(-7),
                None,
                None,
                None,
                None,
                None
            ]
        );
        assert_eq!([count("3"), count("-3")], [Some(3), None]);
        assert_eq!(whole("99999999999999999999"), None);
    }
}
