//! Error facilities

use std::path::PathBuf;

use crate::{Shell, ShellFd, extensions, results, sys};

/// Unified error type for this crate. Contains just a kind for now,
/// but will be extended later with additional context.
#[derive(thiserror::Error, Debug)]
#[error("{kind}")]
pub struct Error {
    /// The kind of error.
    #[source]
    kind: Box<ErrorKind>,

    /// Whether or not the error should be considered a "fatal" error that would
    /// result in abnormal exit of a non-interactive shell.
    fatal: bool,

    /// Whether the rest of the complete command it happens in isn't run.
    abandons_command: bool,
    /// Whether it's been shown, where the command it happened in writes its errors.
    is_reported: bool,
}

/// Monolithic error type for the shell
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum ErrorKind {
    /// A tilde expression was used without a valid HOME variable
    #[error("cannot expand tilde expression with HOME not set")]
    TildeWithoutValidHome,

    /// An attempt was made to assign a list to an array member
    #[error("cannot assign list to array member")]
    AssigningListToArrayMember,

    /// An attempt was made to convert an associative array to an indexed array.
    #[error("cannot convert associative array to indexed array")]
    ConvertingAssociativeArrayToIndexedArray,

    /// An attempt was made to convert an indexed array to an associative array.
    #[error("cannot convert indexed array to associative array")]
    ConvertingIndexedArrayToAssociativeArray,

    /// A script couldn't be read.
    #[error("{0}: {text}", text = crate::scripts::system_text(.1))]
    FailedSourcingFile(String, #[source] std::io::Error),

    /// What was given as a script to read is a folder.
    #[error("{0}: is a directory")]
    ScriptIsADirectory(String),

    /// No folder of `PATH` has the script, in POSIX mode.
    #[error("{0}: file not found")]
    ScriptNotInPath(String),

    /// The process or process group does not exist.
    #[error("no such process")]
    NoSuchProcess,

    /// The process or process group exists, but cannot be signaled.
    #[error("operation not permitted")]
    PermissionDenied,

    /// The shell failed to send a signal to a process.
    #[error("failed to send signal to process")]
    FailedToSendSignal,

    /// An attempt was made to assign a value to a special parameter.
    #[error("cannot assign in this way")]
    CannotAssignToSpecialParameter,

    /// Checked expansion error.
    #[error("expansion error: {0}")]
    CheckedExpansionError(String),

    /// An expansion required a parameter that's unset or empty.
    #[error("{0}: {1}")]
    RequiredParameterMissing(String, String),

    /// A reference was made to an unknown shell function.
    #[error("function not found: {0}")]
    FunctionNotFound(String),

    /// Command was not found.
    #[error("command not found: {0}")]
    CommandNotFound(String),

    /// Not a builtin.
    #[error("not a shell builtin: {0}")]
    BuiltinNotFound(String),

    /// The working directory does not exist.
    #[error("working directory does not exist: {0}")]
    WorkingDirMissing(PathBuf),

    /// A program that was given by its path is missing, or something it needs is.
    #[error("{0}: {1}")]
    ProgramNotFound(String, String),

    /// Failed to execute command.
    #[error("{0}: {text}", text = crate::scripts::system_text(.1))]
    FailedToExecuteCommand(String, #[source] std::io::Error),

    /// History item was not found.
    #[error("history item not found")]
    HistoryItemNotFound,

    /// The requested functionality has not yet been implemented in this shell.
    #[error("not yet implemented: {0}")]
    Unimplemented(&'static str),

    /// An expected environment scope could not be found.
    #[error("missing environment scope")]
    MissingScope,

    /// The environment scope required for a new variable is not available.
    #[error("environment scope required for new variable is not available")]
    MissingScopeForNewVariable,

    /// An unexpected environment scope type was encountered.
    #[error("unexpected environment scope type: expected '{expected}', found '{actual}'")]
    UnexpectedScopeType {
        /// The expected scope type.
        expected: crate::env::EnvironmentScope,
        /// The actual scope type.
        actual: crate::env::EnvironmentScope,
    },

    /// The shell can't work in the given directory, for the given reason.
    #[error("{0}: {1}")]
    UnusableDirectory(String, String),

    /// The given path is a directory.
    #[error("path is a directory")]
    IsADirectory,

    /// The given variable is not an array.
    #[error("variable is not an array")]
    NotArray,

    /// The current user could not be determined.
    #[error("no current user")]
    NoCurrentUser,

    /// The requested input or output redirection is invalid.
    #[error("invalid redirection target")]
    InvalidRedirection,

    /// The variable that a redirection takes its descriptor from doesn't have one.
    #[error("{0}: ambiguous redirect")]
    AmbiguousRedirection(String),

    /// An error occurred while redirecting input or output with the given file.
    #[error("{0}: {1}")]
    RedirectionFailure(String, String),

    /// An error occurred evaluating an arithmetic expression.
    #[error("{0}")]
    EvalError(#[from] crate::arithmetic::EvalError),

    /// The given string could not be parsed as an integer.
    #[error("failed to parse '{s}' as a {int_type_name}, base-{radix} integer: {inner}")]
    IntParseError {
        /// The string that failed to parse.
        s: String,
        /// The integer type being parsed.
        int_type_name: &'static str,
        /// The radix (base) used for parsing.
        radix: u32,
        /// The underlying parse error.
        inner: std::num::ParseIntError,
    },

    /// The given integer could not be converted to the target type.
    #[error("integer conversion error")]
    TryIntParseError(#[from] std::num::TryFromIntError),

    /// A byte sequence could not be decoded as a valid UTF-8 string.
    #[error("failed to decode utf-8")]
    FromUtf8Error(#[from] std::string::FromUtf8Error),

    /// A byte sequence could not be decoded as a valid UTF-8 string.
    #[error("failed to decode utf-8")]
    Utf8Error(#[from] std::str::Utf8Error),

    /// An attempt was made to modify the readonly variable of this name.
    #[error("{0}: readonly variable")]
    ReadonlyVariable(String),

    /// An attempt was made to define the readonly function of this name anew, or to undefine it.
    #[error("{0}: readonly function")]
    ReadonlyFunction(String),

    /// Name references lead back to the one of this name.
    #[error("{0}: circular name reference")]
    CircularNameReference(String),

    /// The given text isn't a variable's name.
    #[error("`{0}': not a valid identifier")]
    InvalidIdentifier(String),

    /// A command was not used as it can be; it has said so.
    #[error("invalid usage")]
    Misuse,

    /// A command was given more arguments than it takes.
    #[error("too many arguments")]
    TooManyArguments,

    /// A declaration can't be made, for the reason given.
    #[error("{0}")]
    Declaration(String),

    /// The name reference of this name has nothing to expand to.
    #[error("{0}: invalid indirect expansion")]
    InvalidIndirectExpansion(String),

    /// The given element is assigned to with a subscript that names no single element.
    #[error("{0}: bad array subscript")]
    BadArraySubscript(String),

    /// The indicated pattern is invalid.
    #[error("invalid pattern: '{0}'")]
    InvalidPattern(String),

    /// A regular expression error occurred
    #[error("regex error: {0}")]
    RegexError(#[from] fancy_regex::Error),

    /// An invalid regular expression was provided.
    #[error("invalid regex: {0}; expression: '{1}'")]
    InvalidRegexError(fancy_regex::Error, String),

    /// An I/O error occurred.
    #[error("i/o error: {0}")]
    IoError(#[from] std::io::Error),

    /// An indirect expansion of something that isn't a variable's name.
    #[error("{0}: invalid variable name")]
    InvalidVariableName(String),

    /// Invalid substitution syntax.
    #[error("{0}: bad substitution")]
    BadSubstitution(String),

    /// An error occurred while creating a child process.
    #[error("failed to create child process")]
    ChildCreationFailure,

    /// An error occurred while formatting a string.
    #[error(transparent)]
    FormattingError(#[from] std::fmt::Error),

    /// An error occurred while parsing.
    #[error("{1}: {0}")]
    ParseError(crate::parser::ParseError, crate::SourceInfo),

    /// An error occurred while parsing a function body.
    #[error("{0}: {1}")]
    FunctionParseError(String, crate::parser::ParseError),

    /// An error occurred while parsing a word.
    #[error(transparent)]
    WordParseError(#[from] crate::parser::WordParseError),

    /// Unable to parse a test command.
    #[error("invalid test command")]
    TestCommandParseError(#[from] crate::parser::TestCommandParseError),

    /// An operand of an arithmetic comparison in a test command isn't an integer.
    #[error("{0}: integer expression expected")]
    IntegerExpressionExpected(String),

    /// Unable to parse a key binding specification.
    #[error(transparent)]
    BindingParseError(#[from] crate::parser::BindingParseError),

    /// A task the shell started couldn't run to completion (e.g., it panicked).
    #[error("task error")]
    TaskError(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// An invalid signal was referenced.
    #[error("{0}: invalid signal specification")]
    InvalidSignal(String),

    /// A platform error occurred.
    #[error("platform error: {0}")]
    PlatformError(#[from] sys::PlatformError),

    /// The given open file cannot be read from.
    #[error("cannot read from {0}")]
    OpenFileNotReadable(&'static str),

    /// The given open file cannot be written to.
    #[error("cannot write to {0}")]
    OpenFileNotWritable(&'static str),

    /// Bad file descriptor.
    #[error("bad file descriptor: {0}")]
    BadFileDescriptor(ShellFd),

    /// Printf failure
    #[error("printf failure: {0}")]
    PrintfFailure(i32),

    /// Printf invalid usage
    #[error("printf: {0}")]
    PrintfInvalidUsage(String),

    /// Interrupted
    #[error("interrupted")]
    Interrupted,

    /// Maximum function call depth was exceeded.
    #[error("maximum function call depth exceeded")]
    MaxFunctionCallDepthExceeded,

    /// System time error.
    #[error("system time error: {0}")]
    TimeError(#[from] std::time::SystemTimeError),

    /// Array index out of range.
    #[error("array index out of range: {0}")]
    ArrayIndexOutOfRange(String),

    /// Unhandled key code.
    #[error("unhandled key code: {0:?}")]
    UnhandledKeyCode(Vec<u8>),

    /// An error occurred in a built-in command.
    #[error("{1}: {text}", text = builtin_text(&**.0))]
    BuiltinError(Box<dyn BuiltinError>, String),

    /// Operation not supported on this platform.
    #[error("operation not supported on this platform: {0}")]
    NotSupportedOnThisPlatform(&'static str),

    /// Command history is not enabled in this shell.
    #[error("command history is not enabled in this shell")]
    HistoryNotEnabled,

    /// Expanding an unset variable.
    #[error("{0}: unbound variable")]
    ExpandingUnsetVariable(String),

    /// An internal error occurred.
    #[error("internal shell error: {0}")]
    InternalError(String),

    /// A position to complete at isn't a char boundary in the line being completed.
    #[error("completion position {0} isn't a char boundary in the input line")]
    InvalidCompletionPosition(usize),

    /// Attempted to perform an operation that requires an interactive session.
    #[error("operation requires an interactive session")]
    NotInInteractiveSession,

    /// Attempted to perform an operation that requires command-string mode.
    #[error("operation requires command-string mode")]
    NotExecutingCommandString,

    /// Too much data was provided to an operation.
    #[error("too much data")]
    TooMuchData,

    /// Cannot convert open file to native file descriptor.
    #[error("cannot convert open file to native file descriptor")]
    CannotConvertToNativeFd,

    /// History file is too large to import.
    #[error("history file is too large to import")]
    HistoryFileTooLargeToImport,

    /// Too many open files.
    #[error("too many open files")]
    TooManyOpenFiles,

    /// The function name shadows a special built-in command.
    #[error("function name '{}' shadows a special built-in command", .name)]
    FunctionNameShadowsSpecialBuiltin {
        /// Name of the function.
        name: String,
    },

    /// A glob pattern failed to match any files (failglob).
    #[error("no match: {0}")]
    NoMatch(String),
}

/// Trait implementable by built-in commands to represent errors.
pub trait BuiltinError: std::error::Error + ConvertibleToExitCode + Send + Sync {
    /// Try to extract a reference to the underlying `std::io::Error`, if any.
    /// Implementations should return `None` if there is no inner I/O error.
    /// They should not attempt to *synthesize* an I/O error if one does not
    /// naturally exist.
    fn as_io_error(&self) -> Option<&std::io::Error> {
        None
    }

    /// Returns whether the rest of the complete command the built-in runs in isn't run.
    fn abandons_command(&self) -> bool {
        false
    }

    /// Returns whether the built-in has shown the error itself.
    fn is_reported(&self) -> bool {
        false
    }
}

/// What a failed built-in command says after its name. The files that it reads are named by errors
/// of their own, so that a bare I/O error is one of what it wrote.
fn builtin_text(error: &dyn BuiltinError) -> String {
    error.as_io_error().map_or_else(
        || error.to_string(),
        |e| std::format!("write error: {}", crate::scripts::system_text(e)),
    )
}

impl BuiltinError for Error {
    fn as_io_error(&self) -> Option<&std::io::Error> {
        self.as_io_error()
    }

    fn abandons_command(&self) -> bool {
        self.abandons_command()
    }

    fn is_reported(&self) -> bool {
        self.is_reported()
    }
}

/// Helper trait for converting values to exit codes.
pub trait ConvertibleToExitCode {
    /// Converts to an exit code.
    fn as_exit_code(&self) -> results::ExecutionExitCode;
}

impl<T> ConvertibleToExitCode for T
where
    results::ExecutionExitCode: for<'a> From<&'a T>,
{
    fn as_exit_code(&self) -> results::ExecutionExitCode {
        self.into()
    }
}

impl From<&ErrorKind> for results::ExecutionExitCode {
    fn from(value: &ErrorKind) -> Self {
        match value {
            ErrorKind::CommandNotFound(..) | ErrorKind::ProgramNotFound(..) => Self::NotFound,
            ErrorKind::Unimplemented(..) => Self::Unimplemented,
            ErrorKind::Misuse | ErrorKind::ParseError(..) => Self::InvalidUsage,
            ErrorKind::FunctionParseError(..) => Self::InvalidUsage,
            ErrorKind::TestCommandParseError(..) => Self::InvalidUsage,
            ErrorKind::IntegerExpressionExpected(..) => Self::InvalidUsage,
            ErrorKind::FailedToExecuteCommand(..) => Self::CannotExecute,
            ErrorKind::FunctionNameShadowsSpecialBuiltin { .. } => Self::InvalidUsage,
            ErrorKind::IoError(io_err) => io_err.into(),
            ErrorKind::BuiltinError(inner, ..) => inner.as_exit_code(),
            _ => Self::GeneralError,
        }
    }
}

impl From<&std::io::Error> for results::ExecutionExitCode {
    fn from(io_err: &std::io::Error) -> Self {
        if io_err.kind() == std::io::ErrorKind::BrokenPipe {
            Self::BrokenPipe
        } else {
            Self::GeneralError
        }
    }
}

impl From<&Error> for results::ExecutionExitCode {
    fn from(error: &Error) -> Self {
        Self::from(&*error.kind)
    }
}

impl<T> From<T> for Error
where
    ErrorKind: From<T>,
{
    fn from(convertible_to_kind: T) -> Self {
        Self {
            kind: Box::new(convertible_to_kind.into()),
            fatal: false,
            abandons_command: false,
            is_reported: false,
        }
    }
}

impl Error {
    /// Has an error about a variable name it, if it doesn't yet.
    ///
    /// # Arguments
    ///
    /// * `name` - The variable's name.
    #[must_use]
    pub fn about(mut self, name: &str) -> Self {
        if let ErrorKind::ReadonlyVariable(unnamed) = &mut *self.kind
            && unnamed.is_empty()
        {
            name.clone_into(unnamed);
        }
        self
    }

    /// Marks this error as fatal.
    #[must_use]
    pub const fn into_fatal(mut self) -> Self {
        self.fatal = true;
        self
    }

    /// Has the rest of the complete command the error happens in not run, as after an error in
    /// an assignment. From a builtin, an error otherwise is only that builtin's.
    #[must_use]
    pub const fn abandoning_command(mut self) -> Self {
        self.abandons_command = true;
        self
    }

    /// Notes that the error has been shown, so that whoever it ends up with doesn't show it again.
    #[must_use]
    pub const fn reported(mut self) -> Self {
        self.is_reported = true;
        self
    }

    /// Returns whether the error has been shown.
    pub fn is_reported(&self) -> bool {
        self.is_reported
            || matches!(&*self.kind, ErrorKind::BuiltinError(inner, _) if inner.is_reported())
    }

    /// Returns whether the rest of the complete command the error happens in isn't run.
    pub fn abandons_command(&self) -> bool {
        self.abandons_command
            || matches!(&*self.kind, ErrorKind::BuiltinError(inner, _) if inner.abandons_command())
    }

    /// Returns whether the error is one in expanding a word.
    pub const fn is_in_expansion(&self) -> bool {
        matches!(
            *self.kind,
            ErrorKind::EvalError(_)
                | ErrorKind::BadSubstitution(_)
                | ErrorKind::BadArraySubscript(_)
                | ErrorKind::CheckedExpansionError(_)
                | ErrorKind::InvalidIndirectExpansion(_)
                | ErrorKind::InvalidVariableName(_)
                | ErrorKind::NoMatch(_)
        )
    }

    /// Returns whether or not this error is fatal.
    pub const fn is_fatal(&self) -> bool {
        self.fatal
    }

    /// Returns a reference to the error kind.
    pub fn kind(&self) -> &ErrorKind {
        &self.kind
    }

    /// Try to extract a reference to the underlying `std::io::Error`, if any.
    pub fn as_io_error(&self) -> Option<&std::io::Error> {
        match &*self.kind {
            ErrorKind::IoError(io_err) => Some(io_err),
            ErrorKind::BuiltinError(inner, _) => inner.as_io_error(),
            _ => None,
        }
    }

    /// Converts this error into the appropriate control flow based on the shell's current state.
    /// This centralizes the logic for determining how fatal errors should affect execution flow.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell instance, used to check interactive mode and script call stack.
    pub(crate) fn to_control_flow(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> results::ExecutionControlFlow {
        if self.is_fatal() && !shell.options().interactive {
            results::ExecutionControlFlow::ExitShell
        } else {
            results::ExecutionControlFlow::Normal
        }
    }

    /// Converts this error into an execution result for the shell.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell instance, used to determine control flow.
    pub(crate) fn into_result(
        self,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> results::ExecutionResult {
        let next_control_flow = self.to_control_flow(shell);
        let is_about_value = matches!(
            *self.kind,
            ErrorKind::RequiredParameterMissing(..)
                | ErrorKind::ExpandingUnsetVariable(_)
                | ErrorKind::BadSubstitution(_)
        );
        let exit_code = if is_about_value && self.fatal && shell.runs_command_string() {
            // As in bash, where a script, and a subshell, end with 1.
            results::ExecutionExitCode::NotFound
        } else {
            results::ExecutionExitCode::from(&self)
        };

        results::ExecutionResult {
            next_control_flow,
            exit_code,
            ended_by: None,
        }
    }
}

/// Convenience function for returning an error for unimplemented functionality.
///
/// # Arguments
///
/// * `msg` - The message to include in the error
pub fn unimp<T>(msg: &'static str) -> Result<T, Error> {
    Err(ErrorKind::Unimplemented(msg).into())
}
