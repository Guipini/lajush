use std::io::Write;

use brush_core::{
    ExecutionResult, builtins, escape, places, rawbytes, variables::ShellValueLiteral,
};
use number::{Float, Read, Written};

mod number;

/// Formats and prints arguments under control of a format.
#[derive(winnow_args::Args)]
#[arg(disable_help_flag, disable_version_flag, disable_help_subcommand)]
pub(crate) struct PrintfCommand {
    /// Assign the output to this variable instead of printing it.
    #[arg(short = 'v', allow_hyphen_values)]
    output_variables: Vec<String>,

    /// Format string + arguments to the format string.
    #[arg(positional, stop_flags)]
    format_and_args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(PrintfCommand);

/// The output kept before it is written.
const CHUNK: usize = 1 << 16;

/// Why a format ended before its last character.
enum Stop {
    /// `\\c` in an argument of `%b`: nothing more is written, and that is no failure.
    Asked,
    /// Something in the format or an argument that a message has told of.
    Failed,
    /// An error of the shell.
    Error(brush_core::Error),
}

impl<E: Into<brush_core::Error>> From<E> for Stop {
    fn from(error: E) -> Self {
        Self::Error(error.into())
    }
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for PrintfCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        // Every -v name must be valid, not just the last one, which is used.
        let options = context.shell.parser_options();
        if let Some(invalid) = self
            .output_variables
            .iter()
            .find(|name| !is_output_variable(name, &options))
        {
            invalid_identifier(&context, invalid)?;
            return Ok(ExecutionResult::new(2));
        }
        let [format, arguments @ ..] = self.format_and_args.as_slice() else {
            let command = &context.command_name;
            writeln!(
                context.stderr(),
                "{command}: usage: {command} [-v var] format [arguments]"
            )?;
            return Ok(ExecutionResult::new(2));
        };

        let mut printer = Printer {
            context,
            arguments,
            out: Vec::new(),
            is_kept: !self.output_variables.is_empty(),
            count: 0,
            has_failed: false,
        };
        let stop = printer.print(&rawbytes::encode(format)).await.err();
        if let Some(Stop::Error(error)) = stop {
            return Err(error);
        }
        let has_failed = printer.has_failed || matches!(stop, Some(Stop::Failed));
        if let Some(name) = self.output_variables.last() {
            // A value ends at the first NUL, as in bash.
            let end = printer
                .out
                .iter()
                .position(|b| *b == 0)
                .unwrap_or(printer.out.len());
            let value = rawbytes::decode(&printer.out[..end]);
            let context = printer.context;
            let value = ShellValueLiteral::Scalar(value);
            places::assign_to_word(context.shell, &context.params, name, value).await?;
        } else {
            printer.write_out()?;
            printer.context.stdout().flush()?;
        }
        Ok(if has_failed {
            ExecutionResult::general_error()
        } else {
            ExecutionResult::success()
        })
    }
}

/// Whether `name` is a variable name, or one followed by a non-empty `[subscript]`,
/// by the grammar of an assignment's name. The subscript isn't evaluated here.
fn is_output_variable(name: &str, options: &brush_parser::ParserOptions) -> bool {
    use brush_parser::ast::{AssignmentName, AssignmentValue};
    match brush_parser::word::parse_scalar_assignment(&format!("{name}="), options) {
        Ok(assignment) if !assignment.append => {
            matches!(&assignment.value, AssignmentValue::Scalar(word) if word.value.is_empty())
                && match assignment.name {
                    AssignmentName::VariableName(_) => true,
                    AssignmentName::ArrayElementName(_, index) => !index.is_empty(),
                }
        }
        _ => false,
    }
}

/// Says that `word` isn't a name.
fn invalid_identifier(
    context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    word: &str,
) -> Result<(), std::io::Error> {
    let command = &context.command_name;
    writeln!(
        context.stderr(),
        "{command}: `{word}': not a valid identifier"
    )
}

/// What stands between a `%` and its letter.
#[derive(Clone, Copy, Default)]
struct Spec {
    is_left: bool,
    /// Whether `+` is given.
    has_sign: bool,
    has_space: bool,
    has_zeros: bool,
    /// Whether `#` is given.
    is_alternative: bool,
    width: usize,
    precision: Option<usize>,
}

/// Runs a format over its arguments.
struct Printer<'a, 'c, SE: brush_core::ShellExtensions> {
    context: brush_core::ExecutionContext<'c, SE>,
    /// The arguments left.
    arguments: &'a [String],
    /// What isn't written out yet.
    out: Vec<u8>,
    /// Whether the output goes to a variable, and so is kept whole.
    is_kept: bool,
    /// The bytes of the output so far.
    count: usize,
    has_failed: bool,
}

impl<'a, SE: brush_core::ShellExtensions> Printer<'a, '_, SE> {
    /// Prints the arguments, the format taken again until none is left.
    ///
    /// # Arguments
    ///
    /// * `format` - The format.
    async fn print(&mut self, format: &[u8]) -> Result<(), Stop> {
        loop {
            let before = self.arguments.len();
            self.print_once(format).await?;
            if self.arguments.is_empty() || self.arguments.len() == before {
                return Ok(());
            }
        }
    }

    /// Goes through the format once.
    ///
    /// # Arguments
    ///
    /// * `format` - The format.
    async fn print_once(&mut self, format: &[u8]) -> Result<(), Stop> {
        let mut rest = format;
        while let Some(at) = rest.iter().position(|b| matches!(b, b'%' | b'\\')) {
            self.put(&rest[..at])?;
            rest = &rest[at..];
            if rest[0] == b'\\' {
                let read = self.escape(&rest[1..], false)?;
                rest = &rest[1 + read..];
            } else if rest.get(1) == Some(&b'%') {
                self.put(b"%")?;
                rest = &rest[2..];
            } else {
                rest = self.convert(rest).await?;
            }
        }
        self.put(rest)
    }

    /// Writes out what is kept back.
    fn write_out(&mut self) -> Result<(), std::io::Error> {
        let result = self.context.stdout().write_all(&self.out);
        self.out.clear();
        result
    }

    /// Adds bytes to the output.
    ///
    /// # Arguments
    ///
    /// * `bytes` - The bytes.
    fn put(&mut self, bytes: &[u8]) -> Result<(), Stop> {
        self.out.extend_from_slice(bytes);
        self.count += bytes.len();
        if !self.is_kept && self.out.len() >= CHUNK {
            self.write_out()?;
        }
        Ok(())
    }

    /// Adds one byte to the output many times.
    ///
    /// # Arguments
    ///
    /// * `byte` - The byte.
    /// * `count` - How many times.
    fn fill(&mut self, byte: u8, count: usize) -> Result<(), Stop> {
        let mut missing = count;
        while missing > 0 {
            let some = missing.min(CHUNK);
            self.out.resize(self.out.len() + some, byte);
            self.put(&[])?;
            missing -= some;
        }
        self.count += count;
        Ok(())
    }

    /// Writes a message.
    ///
    /// # Arguments
    ///
    /// * `message` - The message.
    fn say(&mut self, message: std::fmt::Arguments<'_>) -> Result<(), Stop> {
        // What stands before it in the output is printed before it.
        if !self.is_kept {
            self.write_out()?;
        }
        let command = &self.context.command_name;
        writeln!(self.context.stderr(), "{command}: {message}")?;
        Ok(())
    }

    /// Adds what a backslash and the characters after it stand for; how many bytes that took.
    ///
    /// # Arguments
    ///
    /// * `text` - What follows the backslash.
    /// * `is_argument` - Whether this is in an argument of `%b`, not in the format.
    fn escape(&mut self, text: &[u8], is_argument: bool) -> Result<usize, Stop> {
        let Some(&letter) = text.first() else {
            self.put(b"\\")?;
            return Ok(0);
        };
        let digits = |from: usize, most: usize, radix: u32| {
            let digits = text[from..].iter().take(most);
            digits
                .take_while(|b| char::from(**b).is_digit(radix))
                .count()
        };
        let value = |from: usize, count: usize, radix: u32| {
            let digits = text[from..from + count]
                .iter()
                .filter_map(|b| char::from(*b).to_digit(radix));
            digits.fold(0_u32, |value, digit| {
                value.wrapping_mul(radix).wrapping_add(digit)
            })
        };
        let simple = match letter {
            b'a' => 0x07,
            b'b' => 0x08,
            b'e' | b'E' => 0x1b,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 0x0b,
            b'\\' => b'\\',
            b'"' | b'\'' | b'?' if !is_argument => letter,
            b'c' if is_argument => return Err(Stop::Asked),
            b'0'..=b'7' => {
                let most = if is_argument && letter == b'0' { 4 } else { 3 };
                let count = digits(0, most, 8);
                self.put(&[value(0, count, 8).to_le_bytes()[0]])?;
                return Ok(count);
            }
            b'x' | b'u' | b'U' => {
                let most = match letter {
                    b'x' => 2,
                    b'u' => 4,
                    _ => 8,
                };
                let count = digits(1, most, 16);
                let code = value(1, count, 16);
                if count == 0 {
                    let kind = if letter == b'x' { "hex" } else { "unicode" };
                    self.say(format_args!(
                        "missing {kind} digit for \\{}",
                        char::from(letter)
                    ))?;
                    self.put(&[b'\\', letter])?;
                } else if letter == b'x' {
                    self.put(&[code.to_le_bytes()[0]])?;
                } else {
                    self.put(&encode_code(code))?;
                }
                return Ok(1 + count);
            }
            _ => {
                self.put(b"\\")?;
                return Ok(0);
            }
        };
        self.put(&[simple])?;
        Ok(1)
    }

    /// Takes the next argument, if one is left.
    fn next(&mut self) -> Option<&'a str> {
        let (first, rest) = self.arguments.split_first()?;
        self.arguments = rest;
        Some(first)
    }

    /// Reads the next argument as a number: the code of the character after a quote, or what
    /// `read` finds. What isn't a number, or not all of it, is told of and fails the command.
    ///
    /// # Arguments
    ///
    /// * `of_code` - Turns a character's code into the number.
    /// * `read` - Reads the number.
    fn number<T: Default>(
        &mut self,
        of_code: impl Fn(u32) -> T,
        read: impl Fn(&'a str) -> Read<'a, T>,
    ) -> Result<T, Stop> {
        let Some(text) = self.next() else {
            return Ok(T::default());
        };
        if let Some(quoted) = text.strip_prefix(['\'', '"']) {
            let code = |c| rawbytes::byte_for(c).map_or_else(|| u32::from(c), u32::from);
            return Ok(of_code(quoted.chars().next().map_or(0, code)));
        }
        let number = read(text);
        if !number.rest.is_empty() {
            let mut start = text.chars();
            let kind = match (start.next(), start.next()) {
                (Some('0'), Some('0'..='9')) => "octal ",
                (Some('0'), Some('x')) => "hex ",
                _ => "",
            };
            self.say(format_args!("{text}: invalid {kind}number"))?;
            self.has_failed = true;
        } else if number.is_out_of_range {
            self.say(format_args!(
                "warning: {text}: Numerical result out of range"
            ))?;
        }
        Ok(number.value)
    }

    /// Reads the next argument as a signed integer.
    fn signed(&mut self) -> Result<i64, Stop> {
        self.number(i64::from, number::read_signed)
    }

    /// Reads a width or a precision: digits, or `*` for the next argument.
    ///
    /// # Arguments
    ///
    /// * `rest` - What follows in the format.
    fn size<'f>(&mut self, rest: &'f [u8]) -> Result<(i64, &'f [u8]), Stop> {
        if let Some(rest) = rest.strip_prefix(b"*") {
            return Ok((self.signed()?, rest));
        }
        let count = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        let digit = |b: &u8| i64::from(b - b'0');
        let size = rest[..count].iter().fold(0_i64, |size, b| {
            size.saturating_mul(10).saturating_add(digit(b))
        });
        Ok((size, &rest[count..]))
    }

    /// Prints what one conversion asks for; what follows it in the format.
    ///
    /// # Arguments
    ///
    /// * `format` - The format from the conversion's `%` on.
    async fn convert<'f>(&mut self, format: &'f [u8]) -> Result<&'f [u8], Stop> {
        let (mut spec, mut rest) = Spec::of_flags(&format[1..]);
        // More than a C `int` holds makes C's `printf` fail, and nothing is printed.
        let limit = i64::from(i32::MAX);
        let (width, after) = self.size(rest)?;
        let mut is_too_wide = width.unsigned_abs() >= limit.unsigned_abs();
        spec.is_left |= width < 0;
        spec.width = usize::try_from(width.unsigned_abs()).unwrap_or(usize::MAX);
        rest = after;
        if let Some(after) = rest.strip_prefix(b".") {
            let (precision, after) = self.size(after)?;
            is_too_wide |= precision >= limit;
            spec.precision = usize::try_from(precision).ok();
            rest = after;
        }
        while let [b'h' | b'j' | b'l' | b'L' | b't' | b'z', after @ ..] = rest {
            rest = after;
        }
        let Some((&conversion, after)) = rest.split_first() else {
            let written = rawbytes::decode(format);
            self.say(format_args!("`{written}': missing format character"))?;
            return Err(Stop::Failed);
        };
        let is_number = b"diouxXaAeEfFgG".contains(&conversion);
        if is_too_wide {
            // A text is only as long as it is; a number would be filled up.
            spec.width = 0;
            if is_number || width.unsigned_abs() >= limit.unsigned_abs() {
                self.next();
                return Ok(after);
            }
        }
        match conversion {
            b'd' | b'i' => {
                let value = self.signed()?;
                self.put_integer(&spec, value < 0, "", value.unsigned_abs().to_string(), true)?;
            }
            b'o' | b'u' | b'x' | b'X' => {
                let value = self.number(u64::from, number::read_unsigned)?;
                let digits = match conversion {
                    b'o' if spec.is_alternative && value != 0 => format!("0{value:o}"),
                    b'o' => format!("{value:o}"),
                    b'x' => format!("{value:x}"),
                    b'X' => format!("{value:X}"),
                    _ => value.to_string(),
                };
                let prefix = match conversion {
                    b'x' if spec.is_alternative && value != 0 => "0x",
                    b'X' if spec.is_alternative && value != 0 => "0X",
                    _ => "",
                };
                self.put_integer(&spec, false, prefix, digits, false)?;
            }
            b'a' | b'A' | b'e' | b'E' | b'f' | b'F' | b'g' | b'G' => {
                let value = self.number(Float::from_code, Float::read)?;
                let conversion = char::from(conversion);
                let written = value.format(conversion, spec.precision, spec.is_alternative);
                let sign = spec.sign(written.is_negative, true);
                let has_zeros = spec.has_zeros && !written.is_word;
                self.put_number(&spec, sign, has_zeros, &written)?;
            }
            b'c' => {
                let text = self.next().unwrap_or_default();
                let first = rawbytes::encode(text).first().copied().unwrap_or(0);
                spec.precision = None;
                self.put_text(&spec, &[first])?;
            }
            b's' => {
                let text = self.next().unwrap_or_default();
                self.put_text(&spec, &rawbytes::encode(text))?;
            }
            b'b' => self.put_escaped(&spec)?,
            b'q' => {
                let text = quote(self.next().unwrap_or_default());
                self.put_text(&spec, &rawbytes::encode(&text))?;
            }
            // The precision is that of the text before it's quoted.
            b'Q' => {
                let bytes = rawbytes::encode(self.next().unwrap_or_default());
                let kept = spec.precision.take().unwrap_or(usize::MAX).min(bytes.len());
                let text = quote(&rawbytes::decode(&bytes[..kept]));
                self.put_text(&spec, &rawbytes::encode(&text))?;
            }
            b'n' => {
                if let Some(name) = self.next() {
                    self.store_count(name).await?;
                }
            }
            b'(' => return self.put_time(&spec, after),
            _ => {
                let rest = rawbytes::decode(rest);
                let conversion = rest.chars().next().unwrap_or_default();
                return self.refuse(conversion);
            }
        }
        Ok(after)
    }

    /// Says that a character is no conversion, which ends the format.
    ///
    /// # Arguments
    ///
    /// * `conversion` - The character.
    fn refuse<T>(&mut self, conversion: char) -> Result<T, Stop> {
        self.say(format_args!("`{conversion}': invalid format character"))?;
        Err(Stop::Failed)
    }

    /// `%n`: assigns the number of bytes printed so far.
    ///
    /// # Arguments
    ///
    /// * `name` - The variable.
    async fn store_count(&mut self, name: &str) -> Result<(), Stop> {
        let options = self.context.shell.parser_options();
        if name.contains('[') || !is_output_variable(name, &options) {
            invalid_identifier(&self.context, name)?;
            return Err(Stop::Failed);
        }
        let count = ShellValueLiteral::Scalar(self.count.to_string());
        let params = self.context.params.clone();
        places::assign_to_word(self.context.shell, &params, name, count).await?;
        Ok(())
    }

    /// Adds a text of at most as many bytes as the precision, filled up to the width.
    ///
    /// # Arguments
    ///
    /// * `spec` - How to print it.
    /// * `text` - The text.
    fn put_text(&mut self, spec: &Spec, text: &[u8]) -> Result<(), Stop> {
        let text = &text[..spec.precision.unwrap_or(text.len()).min(text.len())];
        let missing = spec.width.saturating_sub(text.len());
        self.fill(b' ', if spec.is_left { 0 } else { missing })?;
        self.put(text)?;
        self.fill(b' ', if spec.is_left { missing } else { 0 })
    }

    /// Adds an integer.
    ///
    /// # Arguments
    ///
    /// * `spec` - How to print it.
    /// * `is_negative` - Whether it is below 0.
    /// * `prefix` - `0x` or nothing.
    /// * `digits` - Its digits.
    /// * `is_signed` - Whether `+` and a space count.
    fn put_integer(
        &mut self,
        spec: &Spec,
        is_negative: bool,
        prefix: &'static str,
        digits: String,
        is_signed: bool,
    ) -> Result<(), Stop> {
        let digits = if spec.precision == Some(0) && digits == "0" {
            String::new()
        } else {
            digits
        };
        let leading = spec.precision.unwrap_or(0).saturating_sub(digits.len());
        let sign = spec.sign(is_negative, is_signed);
        let written = Written {
            prefix,
            exponent: digits,
            zeros: leading,
            ..Written::default()
        };
        self.put_number(
            spec,
            sign,
            spec.has_zeros && spec.precision.is_none(),
            &written,
        )
    }

    /// Adds a number, filled up to the width.
    ///
    /// # Arguments
    ///
    /// * `spec` - How to print it.
    /// * `sign` - Its sign.
    /// * `has_zeros` - Whether zeros fill it up.
    /// * `number` - The number.
    fn put_number(
        &mut self,
        spec: &Spec,
        sign: &str,
        has_zeros: bool,
        number: &Written,
    ) -> Result<(), Stop> {
        let length = sign.len()
            + number.prefix.len()
            + number.digits.len()
            + number.zeros
            + number.exponent.len();
        let missing = spec.width.saturating_sub(length);
        let (before, zeros, behind) = match (spec.is_left, has_zeros) {
            (true, _) => (0, 0, missing),
            (_, true) => (0, missing, 0),
            _ => (missing, 0, 0),
        };
        self.fill(b' ', before)?;
        self.put(sign.as_bytes())?;
        self.put(number.prefix.as_bytes())?;
        self.fill(b'0', zeros)?;
        self.put(number.digits.as_bytes())?;
        self.fill(b'0', number.zeros)?;
        self.put(number.exponent.as_bytes())?;
        self.fill(b' ', behind)
    }

    /// `%b`: adds an argument with its escapes read.
    ///
    /// # Arguments
    ///
    /// * `spec` - How to print it.
    fn put_escaped(&mut self, spec: &Spec) -> Result<(), Stop> {
        let text = rawbytes::encode(self.next().unwrap_or_default());
        // The text is made apart from the output, for its length is needed first.
        let (out, count, is_kept) = (std::mem::take(&mut self.out), self.count, self.is_kept);
        self.is_kept = true;
        let mut rest = &text[..];
        let mut stop = Ok(());
        while let Some(at) = rest.iter().position(|b| *b == b'\\') {
            self.out.extend_from_slice(&rest[..at]);
            rest = &rest[at + 1..];
            match self.escape(rest, true) {
                Ok(read) => rest = &rest[read..],
                Err(why) => {
                    rest = &[];
                    stop = Err(why);
                }
            }
        }
        self.out.extend_from_slice(rest);
        self.is_kept = is_kept;
        self.count = count;
        let text = std::mem::replace(&mut self.out, out);
        self.put_text(spec, &text)?;
        stop
    }

    /// `%(format)T`: adds a time; what follows it in the format.
    ///
    /// # Arguments
    ///
    /// * `spec` - How to print it.
    /// * `rest` - What follows the `(`.
    fn put_time<'f>(&mut self, spec: &Spec, rest: &'f [u8]) -> Result<&'f [u8], Stop> {
        let mut depth = 0_usize;
        let end = rest.iter().position(|b| {
            match b {
                b'(' => depth += 1,
                b')' if depth == 0 => return true,
                b')' => depth -= 1,
                _ => (),
            }
            false
        });
        let after = end.and_then(|end| rest.get(end + 1..)).unwrap_or_default();
        let Some(after) = after.strip_prefix(b"T") else {
            let end = rawbytes::decode(after);
            let end = end.chars().next().map(String::from).unwrap_or_default();
            self.say(format_args!(
                "warning: `{end}': invalid time format specification"
            ))?;
            return Err(Stop::Failed);
        };
        let format = rawbytes::decode(&rest[..end.unwrap_or(0)]);
        let format = if format.is_empty() { "%X" } else { &format };
        let seconds = |time: std::time::SystemTime| {
            let since = time
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        };
        let asked = if self.arguments.is_empty() {
            -1
        } else {
            self.signed()?
        };
        let time = match asked {
            -1 => seconds(std::time::SystemTime::now()),
            -2 => seconds(self.context.shell.last_stopwatch_time()),
            time => time,
        };
        let zone = self.context.shell.time_zone();
        let text = brush_core::strftime::strftime(format, time, &zone);
        self.put_text(spec, &rawbytes::encode(&text))?;
        Ok(after)
    }
}

impl Spec {
    /// Reads the flags of a conversion; what follows them in the format.
    ///
    /// # Arguments
    ///
    /// * `format` - The format behind the conversion's `%`.
    fn of_flags(format: &[u8]) -> (Self, &[u8]) {
        let mut spec = Self::default();
        let mut rest = format;
        while let Some((flag, after)) = rest.split_first() {
            match flag {
                b'-' => spec.is_left = true,
                b'+' => spec.has_sign = true,
                b' ' => spec.has_space = true,
                b'0' => spec.has_zeros = true,
                b'#' => spec.is_alternative = true,
                // Groups of thousands, which the POSIX locale doesn't have.
                b'\'' => (),
                _ => break,
            }
            rest = after;
        }
        (spec, rest)
    }

    /// What stands before a number.
    ///
    /// # Arguments
    ///
    /// * `is_negative` - Whether the number is below 0.
    /// * `is_signed` - Whether `+` and a space count.
    const fn sign(&self, is_negative: bool, is_signed: bool) -> &'static str {
        if is_negative {
            "-"
        } else if self.has_sign && is_signed {
            "+"
        } else if self.has_space && is_signed {
            " "
        } else {
            ""
        }
    }
}

/// Quotes a text as `%q` does. Like bash's, this escapes commas too, so the result is safe even
/// inside a brace expansion.
///
/// # Arguments
///
/// * `text` - The text.
fn quote(text: &str) -> String {
    let options = escape::QuoteOptions::builder()
        .preferred_mode(escape::QuoteMode::BackslashEscape)
        .quote_commas(true)
        .build();
    escape::quote(text, &options).into_owned()
}

/// The UTF-8 bytes of a code, also of those that are no characters.
///
/// # Arguments
///
/// * `code` - The code.
fn encode_code(code: u32) -> Vec<u8> {
    let tail = |shift: u32| 0x80 | (code >> shift).to_le_bytes()[0] & 0x3f;
    let head = |mark: u8, shift: u32| mark | (code >> shift).to_le_bytes()[0];
    match code {
        0..0x80 => vec![head(0, 0)],
        0x80..0x800 => vec![head(0xc0, 6), tail(0)],
        0x800..0x1_0000 => vec![head(0xe0, 12), tail(6), tail(0)],
        0x1_0000..0x20_0000 => vec![head(0xf0, 18), tail(12), tail(6), tail(0)],
        0x20_0000..0x400_0000 => {
            vec![head(0xf8, 24), tail(18), tail(12), tail(6), tail(0)]
        }
        0x400_0000..0x8000_0000 => {
            vec![
                head(0xfc, 30),
                tail(24),
                tail(18),
                tail(12),
                tail(6),
                tail(0),
            ]
        }
        _ => Vec::new(),
    }
}
