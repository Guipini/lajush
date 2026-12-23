//! The menu of a `select` command.

use std::fmt::Write as _;
use std::io::Write as _;

use unicode_width::UnicodeWidthStr;

use crate::{ExecutionParameters, ExecutionResult, Shell, commands, error, extensions};

/// How far apart a terminal's tab stops are.
const TAB: usize = 8;
/// What stands between a choice's number and its text.
const AFTER_NUMBER: &str = ") ";
/// How wide the menu may be where `COLUMNS` doesn't say.
const DEFAULT_COLUMNS: usize = 80;
/// The prompt where `PS3` isn't set.
const DEFAULT_PROMPT: &str = "#? ";

/// Asks for a choice, on the standard error. Returns the choice, which is empty if the answer
/// is none of them, or `None` where the input ends. `$REPLY` has the answer.
///
/// # Arguments
///
/// * `shell` - The shell, which reads the answer as its `read` command does.
/// * `params` - Where the command's files are.
/// * `choices` - What there is to choose from.
/// * `shows_menu` - Whether the menu is shown before the first question.
pub(crate) async fn ask(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    choices: &[String],
    mut shows_menu: bool,
) -> Result<Option<String>, error::Error> {
    const READ: &str = "read";
    loop {
        let mut question = if shows_menu {
            let columns = shell.env_str("COLUMNS").and_then(|c| c.parse().ok());
            menu(choices, columns.unwrap_or(DEFAULT_COLUMNS))
        } else {
            String::new()
        };
        question.push_str(shell.env_str("PS3").as_deref().unwrap_or(DEFAULT_PROMPT));
        if let Some(mut stderr) = params.try_stderr(shell) {
            stderr.write_all(question.as_bytes())?;
            stderr.flush()?;
        }

        let mut read = commands::SimpleCommand::new(
            commands::ShellForCommand::ParentShell(shell),
            params.clone(),
            READ.to_owned(),
            [commands::CommandArg::String(READ.to_owned())],
        );
        read.use_functions = false;
        let result = ExecutionResult::from(read.execute().await?.wait().await?);
        if !result.is_success() {
            return Ok(None);
        }

        let answer = shell.env_str("REPLY").unwrap_or_default();
        if answer.is_empty() {
            shows_menu = true;
            continue;
        }
        let index = answer
            .trim_ascii()
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1));
        let choice = index.and_then(|index| choices.get(index));
        return Ok(Some(choice.cloned().unwrap_or_default()));
    }
}

/// Lays the choices out as bash does: numbered down the columns, as many as fit.
///
/// # Arguments
///
/// * `choices` - The choices.
/// * `columns` - How wide the terminal is.
fn menu(choices: &[String], columns: usize) -> String {
    let digits = |n: usize| n.to_string().len();
    let widest = choices
        .iter()
        .map(|choice| width(choice))
        .max()
        .unwrap_or(0);
    let cell = widest + digits(choices.len()) + AFTER_NUMBER.len() + 2;

    let across = (columns / cell).max(1);
    let mut rows = choices.len().div_ceil(across);
    if rows == 1 {
        rows = choices.len();
    }

    let mut text = String::new();
    for row in 0..rows {
        let mut start = 0;
        for (column, index) in (row..choices.len()).step_by(rows).enumerate() {
            let number_width = digits(if column == 0 { rows } else { choices.len() });
            if column > 0 {
                start += cell;
            }
            let choice = &choices[index];
            let _ = write!(text, "{:>number_width$}{AFTER_NUMBER}{choice}", index + 1);
            if index + rows < choices.len() {
                let end = start + number_width + AFTER_NUMBER.len() + width(choice);
                indent(&mut text, end, start + cell);
            }
        }
        text.push('\n');
    }
    text
}

/// Moves on to a position in the line, with tabs where they get there.
///
/// # Arguments
///
/// * `text` - The line.
/// * `from` - Where it is.
/// * `to` - Where it shall be.
fn indent(text: &mut String, mut from: usize, to: usize) {
    while from < to {
        if to / TAB > from / TAB {
            text.push('\t');
            from += TAB - from % TAB;
        } else {
            text.push(' ');
            from += 1;
        }
    }
}

/// Returns how many columns a choice takes; one with control characters counts its bytes.
fn width(choice: &str) -> usize {
    if choice.contains(char::is_control) {
        choice.len()
    } else {
        choice.width()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The menu of the numbers from `first` to `last`.
    fn numbers(first: usize, last: usize, columns: usize) -> String {
        let choices: Vec<_> = (first..=last).map(|n| n.to_string()).collect();
        menu(&choices, columns)
    }

    #[test]
    fn the_menu_is_laid_out_as_bash_does() {
        assert_eq!(numbers(1, 3, 80), "1) 1\n2) 2\n3) 3\n");
        assert_eq!(
            numbers(1, 30, 80),
            "1) 1\t 4) 4\t 7) 7\t10) 10\t13) 13\t16) 16\t19) 19\t22) 22\t25) 25\t28) 28\n\
             2) 2\t 5) 5\t 8) 8\t11) 11\t14) 14\t17) 17\t20) 20\t23) 23\t26) 26\t29) 29\n\
             3) 3\t 6) 6\t 9) 9\t12) 12\t15) 15\t18) 18\t21) 21\t24) 24\t27) 27\t30) 30\n"
        );
        assert_eq!(numbers(1, 2, 0), "1) 1\n2) 2\n");
        let words = "one two three four five six seven eight nine ten";
        let words: Vec<_> = words.split(' ').map(str::to_owned).collect();
        assert_eq!(
            menu(&words, 30),
            "1) one\t    6) six\n2) two\t    7) seven\n3) three    8) eight\n\
             4) four\t    9) nine\n5) five\t   10) ten\n"
        );
    }
}
