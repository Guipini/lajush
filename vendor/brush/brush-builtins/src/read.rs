use std::collections::VecDeque;
use std::io::{self, Write};
use std::time::Duration;

use brush_core::reading::{Input, Next};
use brush_core::variables::ShellValueLiteral;
use brush_core::{
    ErrorKind, ExecutionContext, ExecutionResult, ShellExtensions, builtins, env, error, places,
    rawbytes, signals,
};

use crate::{input, numeric};

/// The status where the time was up: as if by `SIGALRM`.
const TIMED_OUT: u8 = 142;
/// What Ctrl+C types.
const CTRL_C: char = '\x03';
/// What Ctrl+D types.
const CTRL_D: char = '\x04';
/// The variable that gets the line where no name is given.
const REPLY: &str = "REPLY";

/// Parse standard input.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct ReadCommand {
    /// Use readline-like input, where the input is a terminal.
    #[arg(short = 'e')]
    use_readline: bool,

    /// Read input in raw mode; no escape sequences.
    #[arg(short = 'r')]
    raw_mode: bool,

    /// Do not echo input.
    #[arg(short = 's')]
    silent: bool,

    /// Optionally, name of an array variable to receive read words
    /// of input.
    #[arg(short = 'a', value_name = "VAR_NAME", allow_hyphen_values)]
    array_variable: Option<String>,

    /// Optionally, a delimiter to use other than a newline character.
    #[arg(short = 'd', allow_hyphen_values)]
    delimiter: Option<String>,

    /// Provide text to use as initial input for readline.
    #[arg(short = 'i', value_name = "STR", allow_hyphen_values)]
    initial_text: Option<String>,

    /// Read only the first N characters or until a specified
    /// delimiter is reached, whichever happens first.
    #[arg(short = 'n', value_name = "COUNT", allow_hyphen_values)]
    most_characters: Vec<String>,

    /// Read exactly N characters, ignoring any specified delimiter.
    #[arg(short = 'N', value_name = "COUNT", allow_hyphen_values)]
    exact_characters: Vec<String>,

    /// Prompt to display before reading.
    #[arg(short = 'p', allow_hyphen_values)]
    prompt: Option<String>,

    /// Specify timeout in seconds; fail if the timeout elapses before
    /// input is completed.
    #[arg(short = 't', value_name = "SECONDS", allow_hyphen_values)]
    timeout_in_seconds: Vec<String>,

    /// File descriptor to read from instead of stdin.
    #[arg(short = 'u', value_name = "FD", allow_hyphen_values)]
    descriptors: Vec<String>,

    /// Optionally, names of variables to receive read input.
    #[arg(positional, stop_flags)]
    variable_names: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(ReadCommand);

impl<SE: ShellExtensions> builtins::Builtin<SE> for ReadCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        mut context: ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        // Every value given is checked, and the last one is used.
        let command = &context.command_name;
        let mut limit = None;
        for word in self.most_characters.iter().chain(&self.exact_characters) {
            limit = numeric::count(word);
            if limit.is_none() {
                let problem = numeric::problem(word);
                writeln!(context.stderr(), "{command}: {word}: {problem}")?;
                return Ok(ExecutionResult::general_error());
            }
        }
        let mut timeout = None;
        for word in &self.timeout_in_seconds {
            timeout = seconds(word);
            if timeout.is_none() {
                writeln!(
                    context.stderr(),
                    "{command}: {word}: invalid timeout specification"
                )?;
                return Ok(ExecutionResult::general_error());
            }
        }

        // Nothing is read where the first name can't be a variable's.
        if self.array_variable.is_none()
            && let Some(name) = self.variable_names.first()
            && !env::valid_reference_target(name)
        {
            return Err(ErrorKind::InvalidIdentifier(name.clone()).into());
        }

        let Some((number, file)) = input::open(&context, &self.descriptors)? else {
            return Ok(ExecutionResult::general_error());
        };
        let is_terminal = file.is_terminal();
        if is_terminal && self.initial_text.is_some() {
            return error::unimp("read -i");
        }

        if timeout == Some(Duration::ZERO) {
            let input = Input::new(file, context.shell.signals().clone(), None);
            return Ok(if input.is_ready() {
                ExecutionResult::success()
            } else {
                ExecutionResult::general_error()
            });
        }
        let timeout = timeout.or_else(|| {
            let default = context.shell.env_str("TMOUT")?;
            seconds(&default).filter(|timeout| !timeout.is_zero())
        });

        let _terminal = input::set_terminal(&file, !self.silent)?;
        if is_terminal && let Some(prompt) = &self.prompt {
            let mut stderr = context.stderr();
            write!(stderr, "{prompt}")?;
            stderr.flush()?;
        }

        let input = Input::new(file, context.shell.signals().clone(), timeout);
        let mut reader = LineReader {
            characters: Characters::new(input),
            delimiter: self.delimiter(),
            limit,
            is_raw: self.raw_mode,
            is_terminal,
            line: Line::default(),
            count: 0,
            is_after_backslash: false,
        };
        let result = loop {
            match reader.read().await {
                Ok(Ended::Line) => break ExecutionResult::success(),
                Ok(Ended::Input) => break ExecutionResult::general_error(),
                Ok(Ended::Time) => break ExecutionResult::new(TIMED_OUT),
                Ok(Ended::Interrupted) => {
                    reader.line = Line::default();
                    break ExecutionResult::general_error();
                }
                Ok(Ended::Signal) => {
                    // The traps run, and reading goes on. In POSIX mode they run after it.
                    if context.shell.options().posix_mode
                        && let Some(signal) = context.shell.signals().first_arrived()
                    {
                        reader.line = Line::default();
                        break ExecutionResult::new(signals::status_of(signal));
                    }
                    let left = context.shell.run_pending_traps(&context.params).await?;
                    if let Some(result) = left {
                        return Ok(result);
                    }
                }
                Err(error) => return input::failed(&context, number, &error),
            }
        };

        self.assign(&mut context, &reader.line).await?;
        Ok(result)
    }
}

impl ReadCommand {
    /// Returns what ends the line, if anything does.
    fn delimiter(&self) -> Option<char> {
        if !self.exact_characters.is_empty() {
            return None;
        }
        let delimiter = self.delimiter.as_deref().unwrap_or("\n");
        Some(delimiter.chars().next().unwrap_or('\0'))
    }

    /// Assigns the words of a line to the variables.
    ///
    /// # Arguments
    ///
    /// * `context` - The running command.
    /// * `line` - The line.
    async fn assign(
        &self,
        context: &mut ExecutionContext<'_, impl ShellExtensions>,
        line: &Line,
    ) -> Result<(), brush_core::Error> {
        let ifs = context.shell.ifs().into_owned();
        // What `-N` reads is one word.
        let words = |most: Option<usize>| {
            if self.exact_characters.is_empty() {
                line.words(&ifs, most)
            } else {
                VecDeque::from([line.text.clone()])
            }
        };

        if let Some(name) = &self.array_variable {
            if !env::valid_variable_name(name) {
                return Err(ErrorKind::InvalidIdentifier(name.clone()).into());
            }
            let var = context.shell.env().get(name);
            if var.is_some_and(|(_, var)| var.value().is_associative_array()) {
                let problem = format!("{name}: not an indexed array");
                return Err(ErrorKind::Declaration(problem).into());
            }
            let words = words(None).into_iter().map(|word| (None, word));
            let value = ShellValueLiteral::Array(words.collect());
            return places::assign(context.shell, &context.params, name, None, value).await;
        }

        if self.variable_names.is_empty() {
            let value = ShellValueLiteral::Scalar(line.text.clone());
            return places::assign(context.shell, &context.params, REPLY, None, value).await;
        }

        let mut words = words(Some(self.variable_names.len()));
        for name in &self.variable_names {
            let value = ShellValueLiteral::Scalar(words.pop_front().unwrap_or_default());
            places::assign_to_word(context.shell, &context.params, name, value).await?;
        }
        Ok(())
    }
}

/// Returns the time a word stands for, in seconds, unless it's no such number.
///
/// # Arguments
///
/// * `word` - The word.
fn seconds(word: &str) -> Option<Duration> {
    let (is_negative, digits) = word.strip_prefix('-').map_or_else(
        || (false, word.strip_prefix('+').unwrap_or(word)),
        |digits| (true, digits),
    );
    let is_number = |c: char| c.is_ascii_digit() || c == '.';
    if !digits.chars().all(is_number) || digits.matches('.').count() > 1 {
        return None;
    }

    // Nothing is none, on either side of the point.
    let seconds: f64 = format!("0{digits}0").parse().ok()?;
    let seconds = if digits.contains('.') {
        seconds
    } else {
        seconds / 10.0
    };
    if is_negative && seconds > 0.0 {
        return None;
    }
    // A time too long to represent is as good as one that never ends.
    Some(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
}

/// What comes next in the input.
enum Got {
    /// A character.
    Character(char),
    /// The end.
    End,
    /// Nothing came in time.
    TimedOut,
    /// A signal came. Reading can go on after that.
    Signal,
}

/// The characters of some input. What isn't UTF-8 is given a byte at a time, each as what
/// stands for it (see [`brush_core::rawbytes`]).
struct Characters {
    input: Input,
    /// The start of a character whose rest hasn't come yet.
    begun: Vec<u8>,
    /// What has been read, and not been asked for yet.
    ahead: VecDeque<char>,
}

impl Characters {
    /// Returns the characters of the given input.
    ///
    /// # Arguments
    ///
    /// * `input` - The input.
    const fn new(input: Input) -> Self {
        Self {
            input,
            begun: vec![],
            ahead: VecDeque::new(),
        }
    }

    /// Returns what comes next, once it has come.
    async fn next(&mut self) -> io::Result<Got> {
        loop {
            if let Some(character) = self.ahead.pop_front() {
                return Ok(Got::Character(character));
            }
            let last = match self.input.next().await? {
                Next::Byte(byte) if byte.is_ascii() && self.begun.is_empty() => {
                    return Ok(Got::Character(byte.into()));
                }
                Next::Byte(byte) => {
                    self.begun.push(byte);
                    self.decode();
                    continue;
                }
                Next::Signal => return Ok(Got::Signal),
                Next::End => Got::End,
                Next::TimedOut => Got::TimedOut,
            };
            if self.begun.is_empty() {
                return Ok(last);
            }
            // The rest of the character doesn't come any more.
            let begun = self.begun.drain(..).map(rawbytes::char_for);
            self.ahead.extend(begun);
        }
    }

    /// Takes the characters out of what has begun, as far as they are whole.
    fn decode(&mut self) {
        while let Some(invalid) = match std::str::from_utf8(&self.begun) {
            Ok(text) => {
                self.ahead.extend(rawbytes::decode(text.as_bytes()).chars());
                self.begun.clear();
                None
            }
            Err(error) => error.error_len(),
        } {
            let invalid = self.begun.drain(..invalid).map(rawbytes::char_for);
            self.ahead.extend(invalid);
        }
    }

    /// Returns what has been read and not been asked for: what came after the start of a
    /// character and isn't its rest.
    fn rest(&mut self) -> impl Iterator<Item = char> + '_ {
        self.ahead.drain(..)
    }
}

/// A line.
#[derive(Default)]
struct Line {
    text: String,
    /// Where the characters are that a backslash came before, which don't separate words.
    escaped: Vec<usize>,
}

/// What a character of a line is to its words.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Part of a word.
    Text,
    /// A blank that separates words, together with those next to it.
    Blank,
    /// Something else that separates words, together with the blanks next to it.
    Separator,
}

impl Line {
    /// Returns the words of the line.
    ///
    /// # Arguments
    ///
    /// * `ifs` - What separates them.
    /// * `most` - How many there may be; the last one is all that's left then.
    fn words(&self, ifs: &str, most: Option<usize>) -> VecDeque<String> {
        let text = self.text.as_str();
        let role = |(at, c): (usize, char)| {
            if !ifs.contains(c) || self.escaped.binary_search(&at).is_ok() {
                Role::Text
            } else if matches!(c, ' ' | '\t' | '\n') {
                Role::Blank
            } else {
                Role::Separator
            }
        };
        let after = |at: usize| text.split_at(at).1;
        let characters = |from: usize| after(from).char_indices().map(move |(i, c)| (from + i, c));
        let after_blanks = |from: usize| {
            let mut rest = characters(from);
            rest.find(|found| role(*found) != Role::Blank)
                .map_or(text.len(), |(at, _)| at)
        };

        let mut words = VecDeque::new();
        let mut start = after_blanks(0);
        while start < text.len() {
            let mut end = text.len();
            let mut next = end;
            if let Some(found) = characters(start).find(|found| role(*found) != Role::Text) {
                end = found.0;
                next = after_blanks(end);
                // One separator counts, whether or not there are blanks before it.
                if let Some(found) = characters(next)
                    .next()
                    .filter(|_| role(found) == Role::Blank || next == end)
                    && role(found) == Role::Separator
                {
                    next = after_blanks(next + found.1.len_utf8());
                }
            }

            if most == Some(words.len() + 1) && next < text.len() {
                let is_blank = |(i, _): &(usize, char)| {
                    let at = start + i;
                    characters(at).next().map(role) == Some(Role::Blank)
                };
                let blanks = after(start).char_indices().rev().take_while(is_blank);
                end = blanks.last().map_or(text.len(), |(i, _)| start + i);
                next = text.len();
            }
            words.push_back(after(start).split_at(end - start).0.to_owned());
            start = next;
        }
        words
    }
}

/// How the reading of a line ended.
enum Ended {
    /// The line is whole.
    Line,
    /// The input is over.
    Input,
    /// The time is up.
    Time,
    /// It was given up at the terminal.
    Interrupted,
    /// It hasn't: a signal came, and reading can go on after that.
    Signal,
}

/// Reads a line.
struct LineReader {
    characters: Characters,
    /// What ends the line.
    delimiter: Option<char>,
    /// How many characters it has at most.
    limit: Option<usize>,
    /// Whether a backslash is a character like any other.
    is_raw: bool,
    is_terminal: bool,
    /// The line so far.
    line: Line,
    /// How many characters it has.
    count: usize,
    is_after_backslash: bool,
}

impl LineReader {
    /// Reads until the line ends, or something else ends the reading.
    async fn read(&mut self) -> io::Result<Ended> {
        while self.limit.is_none_or(|limit| self.count < limit) {
            let character = match self.characters.next().await? {
                Got::Character(character) => character,
                Got::End => return Ok(Ended::Input),
                Got::TimedOut => return Ok(Ended::Time),
                Got::Signal => return Ok(Ended::Signal),
            };

            if self.is_terminal {
                match character {
                    CTRL_C => return Ok(Ended::Interrupted),
                    CTRL_D if self.line.text.is_empty() => return Ok(Ended::Input),
                    CTRL_D => return Ok(Ended::Line),
                    _ => (),
                }
            }
            // Variables can't hold these.
            if character == '\0' && self.delimiter != Some(character) {
                continue;
            }

            if std::mem::take(&mut self.is_after_backslash) {
                // At the end of a line of the input, the two of them are nothing.
                if character == '\n' {
                    continue;
                }
                self.line.escaped.push(self.line.text.len());
            } else if character == '\\' && !self.is_raw {
                self.is_after_backslash = true;
                continue;
            } else if Some(character) == self.delimiter {
                return Ok(Ended::Line);
            }
            self.line.text.push(character);
            self.count += 1;
        }

        // What has been taken from the input can't be given back.
        let rest = self.characters.rest();
        let delimiter = self.delimiter;
        self.line
            .text
            .extend(rest.filter(|character| Some(*character) != delimiter));
        Ok(Ended::Line)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use brush_core::openfiles::OpenFile;

    use super::*;

    /// A reader of the lines of a file.
    fn reader(file: OpenFile, timeout: Option<Duration>) -> LineReader {
        LineReader {
            characters: Characters::new(Input::new(file, Arc::default(), timeout)),
            delimiter: Some('\n'),
            limit: None,
            is_raw: false,
            is_terminal: false,
            line: Line::default(),
            count: 0,
            is_after_backslash: false,
        }
    }

    // `-t` needs a system that says whether a pipe has something.
    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn the_start_of_a_character_isnt_lost_when_the_time_is_up() {
        let (rx, mut tx) = std::io::pipe().unwrap();
        tx.write_all(b"a\xc3").unwrap();

        let mut reader = reader(rx.into(), Some(Duration::from_millis(100)));
        assert!(matches!(reader.read().await.unwrap(), Ended::Time));
        drop(tx);
        assert_eq!(reader.line.text, rawbytes::decode(b"a\xc3"));
    }

    #[tokio::test]
    async fn input_that_isnt_ready_yet_is_waited_for() {
        // Before the line starts, within it, and within a character.
        let file = crate::not_ready::NotReadyYet::file([
            None,
            Some(b"ab".as_slice()),
            None,
            Some(b"c\xc3".as_slice()),
            None,
            Some(b"\xa9d\nrest".as_slice()),
        ]);
        let mut reader = reader(file, None);
        assert!(matches!(reader.read().await.unwrap(), Ended::Line));
        assert_eq!(reader.line.text, "abc\u{e9}d");
    }

    #[tokio::test]
    async fn bytes_that_arent_characters_are_kept() {
        for (input, limit, expected) in [
            (&b"a\xc3b\nc"[..], None, &b"a\xc3b"[..]),
            (b"a\xc3\nb", None, b"a\xc3"),
            (b"\xe2\x82x\n", Some(1), b"\xe2\x82x"),
            (b"\xc3\nb", Some(1), b"\xc3"),
            (b"\xff\xfe\n", None, b"\xff\xfe"),
            (b"a\0b\n", None, b"ab"),
            (b"a\x03\x04\x01b\n", None, b"a\x03\x04\x01b"),
        ] {
            let mut reader = reader(crate::not_ready::NotReadyYet::file([Some(input)]), None);
            reader.limit = limit;
            assert!(matches!(reader.read().await.unwrap(), Ended::Line));
            assert_eq!(*rawbytes::encode(&reader.line.text), *expected);
        }
    }

    #[test]
    fn times_are_plain_numbers_of_seconds() {
        let times = ["", "0", "-0", ".5", "1.", "+2", "1.25"].map(seconds);
        let millis = [0, 0, 0, 500, 1000, 2000, 1250];
        assert_eq!(times, millis.map(|ms| Some(Duration::from_millis(ms))));
        let others = ["-1", "1e1", "1.5x", " 2", "1.2.3", "x", "inf", "nan"];
        assert!(others.iter().all(|word| seconds(word).is_none()));
        assert_eq!(seconds(&"9".repeat(400)), Some(Duration::MAX));
    }

    #[test]
    fn lines_are_split_as_bash_does() {
        // `^` escapes the next character.
        for (ifs, line, most, expected) in [
            (",", "a,b,c", None, &["a", "b", "c"][..]),
            (" ", "  a  b c ", None, &["a", "b", "c"]),
            (",", ",a,,b", None, &["", "a", "", "b"]),
            (",", "a,b,c,", None, &["a", "b", "c"]),
            (":", ":", None, &[""]),
            (": ", "a : b  c:d", None, &["a", "b", "c", "d"]),
            (": ", "a : : b", None, &["a", "", "b"]),
            (" ", "", None, &[]),
            (" ", "   ", None, &[]),
            ("", " a b ", None, &[" a b "]),
            (" ", " a b  c d ", Some(2), &["a", "b  c d"]),
            (" ", " a b ", Some(1), &["a b"]),
            (" ", " a ", Some(1), &["a"]),
            (",", "a,b,c,d", Some(2), &["a", "b,c,d"]),
            (":", "x::y", Some(2), &["x", ":y"]),
            (":", "x:", Some(1), &["x"]),
            (":", "x::", Some(1), &["x::"]),
            (":", "x:y:", Some(2), &["x", "y"]),
            (": ", "x : y : ", Some(2), &["x", "y"]),
            (" ", "a^ b c", Some(2), &["a b", "c"]),
            (" ", "^ a^ ", Some(1), &[" a "]),
            (" ", "a b^ ", Some(2), &["a", "b "]),
            ("x\u{e9}", "q\u{e9}w", Some(2), &["q", "w"]),
        ] {
            let mut split = Line::default();
            let mut is_escaped = false;
            for c in line.chars() {
                if c == '^' {
                    is_escaped = true;
                    continue;
                }
                if std::mem::take(&mut is_escaped) {
                    split.escaped.push(split.text.len());
                }
                split.text.push(c);
            }
            assert_eq!(split.words(ifs, most), expected, "{line:?} at {ifs:?}");
        }
    }
}
