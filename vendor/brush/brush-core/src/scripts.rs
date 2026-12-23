//! Files that the shell runs as scripts, because the system doesn't run them itself.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use crate::extensions::{ProcessLauncher as _, ShellExtensions};
use crate::processes::LaunchRequest;
use crate::{Shell, error, sys};

/// How much of a file is looked at to tell what it is: as much as Linux reads of a `#!` line.
const SAMPLE: usize = 256;

/// Of a sample, how much must be free of NUL bytes for a file to be text, as in bash.
const TEXT_SAMPLE: usize = 80;

/// What runs a script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interpreter {
    /// The program.
    pub program: PathBuf,
    /// Its arguments before the script's path.
    pub args: Vec<String>,
}

/// Why a program can't be run.
#[derive(Debug)]
pub struct Refusal {
    /// The system's error, or the shell's own.
    pub error: std::io::Error,
    /// Whether the program, or something it needs, is missing (status 127), rather than
    /// there and not to be run (status 126).
    pub is_missing: bool,
}

impl Refusal {
    /// The program, or something it needs, is missing.
    fn missing(reason: &str) -> Self {
        Self {
            error: std::io::Error::new(std::io::ErrorKind::NotFound, reason),
            is_missing: true,
        }
    }

    /// The program is there and is not to be run.
    const fn not_to_be_run(error: std::io::Error) -> Self {
        Self {
            error,
            is_missing: false,
        }
    }
}

/// Changes a request that the system refused into one that runs the file as a script.
///
/// A text file with no `#!` line is a program for this shell, and where the system knows nothing
/// of such lines, the shell starts what they name. If that isn't what is wrong with the file,
/// returns why it can't be run.
///
/// # Arguments
///
/// * `shell` - The shell that runs the file.
/// * `path` - The file, as the system was given it.
/// * `error` - What the system said.
/// * `request` - The request, as it was before the system refused it.
pub fn run_as_script(
    shell: &mut Shell<impl ShellExtensions>,
    path: &Path,
    error: std::io::Error,
    mut request: LaunchRequest,
) -> Result<LaunchRequest, Refusal> {
    let interpreter = interpreter(shell, path, error)?;
    request.program = interpreter.program;
    request.argv0 = request.program.to_string_lossy().into_owned();
    let script = path.to_string_lossy().into_owned();
    request
        .args
        .splice(0..0, interpreter.args.into_iter().chain([script]));
    Ok(request)
}

/// Returns the file to read for a program that is given by its file: where a name alone isn't in
/// the current folder, one of that name in a folder of `PATH`.
///
/// # Arguments
///
/// * `shell` - The shell that is to run it.
/// * `path` - The file, as it was given.
pub(crate) fn to_run(
    shell: &Shell<impl ShellExtensions>,
    path: &Path,
) -> Result<PathBuf, error::Error> {
    let name = path.to_string_lossy().into_owned();
    let is_name = !name.is_empty() && !name.contains(std::path::is_separator);
    let mut path = path.to_owned();
    if is_name
        && !shell.absolute_path(&path).exists()
        && let Some(found) = shell.find_script_in_path(&name)
    {
        path = found;
    }

    let file = shell.absolute_path(&path);
    let cannot = |error| error::ErrorKind::FailedToExecuteCommand(name.clone(), error);
    if name.is_empty() || !file.exists() {
        let missing = system_text(&std::io::ErrorKind::NotFound.into());
        return Err(error::ErrorKind::ProgramNotFound(name, missing).into());
    }
    if file.is_dir() {
        return Err(cannot(std::io::ErrorKind::IsADirectory.into()).into());
    }
    // What a pipe gives is there once.
    if file.is_file() && is_binary(&sample(&file).map_err(cannot)?) {
        let refusal = std::io::Error::other("cannot execute binary file");
        return Err(cannot(refusal).into());
    }
    Ok(path)
}

/// Returns the start of a file.
fn sample(file: &Path) -> std::io::Result<Vec<u8>> {
    let mut sample = Vec::with_capacity(SAMPLE);
    std::fs::File::open(file)?
        .take(SAMPLE as u64)
        .read_to_end(&mut sample)?;
    Ok(sample)
}

/// Returns what runs the file `path`, which the system refused with `error`.
fn interpreter(
    shell: &mut Shell<impl ShellExtensions>,
    path: &Path,
    error: std::io::Error,
) -> Result<Interpreter, Refusal> {
    let file = shell.absolute_path(path);
    if error.kind() == std::io::ErrorKind::NotFound {
        // What is missing may be what the file names to run it.
        return Err(if file.exists() {
            Refusal::missing("cannot execute: required file not found")
        } else {
            Refusal::missing("No such file or directory")
        });
    }
    if file.is_dir() {
        let kind = std::io::ErrorKind::IsADirectory;
        let error = std::io::Error::new(kind, "Is a directory");
        return Err(Refusal::not_to_be_run(error));
    }
    if !sys::commands::is_no_program(&error) {
        return Err(Refusal::not_to_be_run(error));
    }

    let sample = sample(&file).map_err(Refusal::not_to_be_run)?;
    let named = if sys::commands::RUNS_INTERPRETER_LINES {
        None
    } else {
        interpreter_line(&sample)
    };
    if let Some((program, args)) = named {
        return named_interpreter(shell, &program, args);
    }
    if is_binary(&sample) {
        let reason = std::format!("cannot execute binary file: {}", system_text(&error));
        let error = std::io::Error::new(error.kind(), reason);
        return Err(Refusal::not_to_be_run(error));
    }
    shell
        .process_launcher()
        .script_shell()
        .ok_or_else(|| Refusal::not_to_be_run(error))
}

/// Returns what runs the scripts whose `#!` line names `program` and its `args`. A shell is
/// this one, and any other program is looked for by its name where commands are, since the
/// folders that such lines name are those of another system.
fn named_interpreter(
    shell: &mut Shell<impl ShellExtensions>,
    program: &str,
    args: Vec<String>,
) -> Result<Interpreter, Refusal> {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    if matches!(name, "sh" | "bash" | "dash" | "ash")
        && let Some(mut own) = shell.process_launcher().script_shell()
    {
        own.args.extend(args);
        return Ok(own);
    }
    let found = if shell.absolute_path(program).is_file() {
        Some(PathBuf::from(program))
    } else {
        shell.resolve_external_command(name)
    };
    found
        .map(|program| Interpreter { program, args })
        .ok_or_else(|| Refusal::missing("cannot execute: required file not found"))
}

/// Returns the program that a file's `#!` line names, and the arguments it gives it: what
/// `env` would run, if it names that.
fn interpreter_line(sample: &[u8]) -> Option<(String, Vec<String>)> {
    let line = sample.strip_prefix(b"#!")?.split(|b| *b == b'\n').next()?;
    let line = String::from_utf8_lossy(line);
    let line = line.trim();
    let (program, rest) = line
        .split_once([' ', '\t'])
        .map_or((line, ""), |(program, rest)| (program, rest.trim()));
    if program.is_empty() {
        return None;
    }
    if program.rsplit('/').next() == Some("env") && !rest.is_empty() {
        let (is_split, rest) = match rest.strip_prefix("-S") {
            Some(rest) => (true, rest.trim()),
            None => (false, rest),
        };
        if is_split {
            let mut words = rest.split_ascii_whitespace().map(str::to_owned);
            return Some((words.next()?, words.collect()));
        }
        return Some((rest.to_owned(), vec![]));
    }
    // The system hands over the rest of the line as a single argument.
    let args = if rest.is_empty() {
        vec![]
    } else {
        vec![rest.to_owned()]
    };
    Some((program.to_owned(), args))
}

/// Returns whether a file that starts with `sample` is no text, as bash tells: by a NUL byte
/// in its first line, or anywhere in the sample after a `#!`.
fn is_binary(sample: &[u8]) -> bool {
    let sample = &sample[..sample.len().min(TEXT_SAMPLE)];
    let end = if sample.starts_with(b"#!") {
        None
    } else {
        sample.iter().position(|b| *b == b'\n')
    };
    sample[..end.unwrap_or(sample.len())].contains(&0)
}

/// Returns an error of the system's as programs say it, without its number; the usual ones in
/// the same words everywhere.
///
/// # Arguments
///
/// * `error` - The error.
pub fn system_text(error: &std::io::Error) -> String {
    let usual = match error.kind() {
        std::io::ErrorKind::NotFound => "No such file or directory",
        std::io::ErrorKind::PermissionDenied => "Permission denied",
        std::io::ErrorKind::NotADirectory => "Not a directory",
        std::io::ErrorKind::IsADirectory => "Is a directory",
        _ => "",
    };
    // Unix has the same words for these, but for `EPERM`.
    let is_usual = cfg!(not(unix)) || error.raw_os_error().is_none();
    if is_usual && !usual.is_empty() {
        return usual.to_owned();
    }

    let text = error.to_string();
    match text.rsplit_once(" (os error ") {
        Some((words, _)) => words.to_owned(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_text_by_its_first_line() {
        for (sample, binary) in [
            (&b"echo hi\n\0\0"[..], false),
            (b"a\0b\n", true),
            (b"#!/bin/x\n\0", true),
            (b"", false),
            (b"echo hi", false),
        ] {
            assert_eq!(is_binary(sample), binary, "{sample:?}");
        }
    }

    #[test]
    fn an_interpreter_line_names_a_program() {
        for (line, program, args) in [
            ("#!/bin/sh\nx", "/bin/sh", &[][..]),
            ("#! /bin/sh -e\r\n", "/bin/sh", &["-e"]),
            ("#!/usr/bin/awk -f x\n", "/usr/bin/awk", &["-f x"]),
            ("#!/usr/bin/env python3\n", "python3", &[]),
            (
                "#!/usr/bin/env -S node --test  x\n",
                "node",
                &["--test", "x"],
            ),
            ("#!/usr/bin/env\n", "/usr/bin/env", &[]),
        ] {
            let (found, given) = interpreter_line(line.as_bytes()).unwrap();
            assert_eq!(
                (found.as_str(), given),
                (program, args.iter().map(|a| (*a).to_owned()).collect()),
                "{line}"
            );
        }
        assert_eq!(interpreter_line(b"echo\n"), None);
        assert_eq!(interpreter_line(b"#!\n"), None);
    }
}
