use std::io::{self, Write};

use brush_core::reading::{Input, Next};
use brush_core::variables::ShellValueLiteral;
use brush_core::{
    ErrorKind, ExecutionContext, ExecutionExitCode, ExecutionResult, ShellExtensions, builtins,
    env, escape, places, rawbytes,
};

use crate::{input, numeric};

/// The array that gets the lines where no name is given.
const DEFAULT_ARRAY: &str = "MAPFILE";
/// How many lines are in a group where `-c` doesn't say.
const DEFAULT_GROUP: usize = 5000;
/// What Ctrl+C types.
const CTRL_C: u8 = 3;
/// What Ctrl+D types.
const CTRL_D: u8 = 4;

/// Read lines from standard input into an indexed array variable.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct MapFileCommand {
    /// Delimiter to use (defaults to newline).
    #[arg(short = 'd', allow_hyphen_values)]
    delimiter: Option<String>,

    /// Maximum number of entries to read (0 means no limit).
    #[arg(short = 'n', value_name = "COUNT", allow_hyphen_values)]
    max_count: Vec<String>,

    /// Index into array at which to start assignment.
    #[arg(short = 'O', allow_hyphen_values)]
    origin: Vec<String>,

    /// Number of initial entries to skip.
    #[arg(short = 's', value_name = "COUNT", allow_hyphen_values)]
    skip_count: Vec<String>,

    /// Whether or not to remove the delimiter from each read line.
    #[arg(short = 't')]
    remove_delimiter: bool,

    /// File descriptor to read from (defaults to stdin).
    #[arg(short = 'u', value_name = "FD", allow_hyphen_values)]
    descriptors: Vec<String>,

    /// Command to run each time a group of lines has been read, with the index and the text of the
    /// last one.
    #[arg(short = 'C', allow_hyphen_values)]
    callback: Option<String>,

    /// Number of lines in a group.
    #[arg(short = 'c', value_name = "QUANTUM", allow_hyphen_values)]
    callback_group_size: Vec<String>,

    /// Name of array to read into.
    #[arg(positional, stop_flags, value_name = "ARRAY")]
    names: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(MapFileCommand);

impl<SE: ShellExtensions> builtins::Builtin<SE> for MapFileCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        mut context: ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        // Every value given is checked, and the last one is used.
        let command = context.command_name.clone();
        let mut counts = [None; 4];
        let asked = [
            (&self.max_count, 0, "invalid line count"),
            (&self.skip_count, 0, "invalid line count"),
            (&self.origin, 0, "invalid array origin"),
            (&self.callback_group_size, 1, "invalid callback quantum"),
        ];
        for (count, (words, least, problem)) in counts.iter_mut().zip(asked) {
            for word in words {
                *count = numeric::count(word).filter(|count| *count >= least);
                if count.is_none() {
                    writeln!(context.stderr(), "{command}: {word}: {problem}")?;
                    return Ok(ExecutionResult::general_error());
                }
            }
        }
        let [most, skipped, origin, group] = counts;
        let most = most.filter(|most| *most > 0);
        let group = group.unwrap_or(DEFAULT_GROUP);

        let name = self.names.first().map_or(DEFAULT_ARRAY, String::as_str);
        if name.is_empty() {
            writeln!(context.stderr(), "{command}: empty array variable name")?;
            return Ok(ExecutionExitCode::InvalidUsage.into());
        }
        if !env::valid_variable_name(name) {
            return Err(ErrorKind::InvalidIdentifier(name.to_owned()).into());
        }
        let var = context.shell.env().get(name);
        if var.is_some_and(|(_, var)| var.value().is_associative_array()) {
            writeln!(context.stderr(), "{command}: {name}: not an indexed array")?;
            return Ok(ExecutionResult::general_error());
        }

        let Some((number, file)) = input::open(&context, &self.descriptors)? else {
            return Ok(ExecutionResult::general_error());
        };

        // Without -O the array starts empty. What the name refers to is found once.
        let mut place = places::find(context.shell, &context.params, name, None).await?;
        if place.key.is_some() {
            return Err(ErrorKind::InvalidIdentifier(name.to_owned()).into());
        }
        if origin.is_none() {
            let empty = ShellValueLiteral::from(Vec::<String>::new());
            places::assign_at(context.shell, &context.params, place.clone(), empty)?;
        }

        let _terminal = input::set_terminal(&file, true)?;
        let is_terminal = file.is_terminal();
        let mut input = Input::new(file, context.shell.signals().clone(), None);
        if most.is_none() && self.callback.is_none() {
            input = input.taking_all();
        }
        let delimiter = self.delimiter.as_deref().unwrap_or("\n");
        let mut lines = Lines {
            input,
            delimiter: delimiter.as_bytes().first().copied().unwrap_or(0),
            is_terminal,
            line: vec![],
        };

        let skipped = skipped.unwrap_or(0);
        let last = most.map(|most| most.saturating_add(skipped));
        let mut count = 0_usize;
        while last.is_none_or(|last| count < last) {
            let mut line = match lines.next().await {
                Ok(Got::Line(line)) => line,
                Ok(Got::End) => break,
                Ok(Got::Signal) => {
                    let left = context.shell.run_pending_traps(&context.params).await?;
                    if let Some(result) = left {
                        return Ok(result);
                    }
                    continue;
                }
                Err(error) => return input::failed(&context, number, &error),
            };
            count += 1;
            if count <= skipped {
                continue;
            }

            // Variables can't hold a NUL byte.
            if (self.remove_delimiter || lines.delimiter == 0)
                && line.last() == Some(&lines.delimiter)
            {
                line.pop();
            }
            let line = rawbytes::decode(&line);
            let position = count - skipped;
            let index = (origin.unwrap_or(0) + position - 1).to_string();
            if let Some(callback) = &self.callback
                && position.is_multiple_of(group)
            {
                let result = call(&mut context, callback, &index, &line).await?;
                if result.is_return_or_exit() {
                    return Ok(result);
                }
            }

            place.key = Some(index);
            let line = ShellValueLiteral::Scalar(line);
            places::assign_at(context.shell, &context.params, place.clone(), line)?;
        }

        Ok(ExecutionResult::success())
    }
}

/// Runs what's to be run for a group of lines.
///
/// # Arguments
///
/// * `context` - The running command.
/// * `callback` - What's run.
/// * `index` - The index of the group's last line.
/// * `line` - That line.
async fn call(
    context: &mut ExecutionContext<'_, impl ShellExtensions>,
    callback: &str,
    index: &str,
    line: &str,
) -> Result<ExecutionResult, brush_core::Error> {
    let line = escape::force_quote(line, escape::QuoteMode::SingleQuote);
    let text = format!("{callback} {index} {line}");
    context.shell.run_text(text, &context.params).await
}

/// What comes next in the input.
enum Got {
    /// A line, with what ends it.
    Line(Vec<u8>),
    /// The end.
    End,
    /// A signal came. Reading can go on after that.
    Signal,
}

/// The lines of some input.
struct Lines {
    input: Input,
    /// What ends a line.
    delimiter: u8,
    is_terminal: bool,
    /// The line that's being read.
    line: Vec<u8>,
}

impl Lines {
    /// Returns what comes next, once it has come.
    async fn next(&mut self) -> io::Result<Got> {
        loop {
            let byte = match self.input.next().await? {
                Next::Byte(byte) => byte,
                Next::Signal => return Ok(Got::Signal),
                Next::End | Next::TimedOut => break,
            };
            let is_first = self.line.is_empty();
            if self.is_terminal && (byte == CTRL_C || byte == CTRL_D && is_first) {
                break;
            }
            if byte == 0 && self.delimiter != 0 {
                continue;
            }
            self.line.push(byte);
            if byte == self.delimiter {
                return Ok(Got::Line(std::mem::take(&mut self.line)));
            }
        }
        if self.line.is_empty() {
            return Ok(Got::End);
        }
        Ok(Got::Line(std::mem::take(&mut self.line)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn lines_that_arent_ready_yet_are_waited_for() {
        let file = crate::not_ready::NotReadyYet::file([
            None,
            Some(b"a\nb".as_slice()),
            None,
            Some(b"\x04\0\nc".as_slice()),
        ]);
        let mut lines = Lines {
            input: Input::new(file, Arc::default(), None).taking_all(),
            delimiter: b'\n',
            is_terminal: false,
            line: vec![],
        };
        for expected in [&b"a\n"[..], b"b\x04\n", b"c"] {
            assert!(matches!(lines.next().await.unwrap(), Got::Line(line) if line == expected));
        }
        assert!(matches!(lines.next().await.unwrap(), Got::End));
    }
}
