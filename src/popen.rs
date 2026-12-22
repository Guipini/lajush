//! Commands run as GNU's `popen` and `system` run them through `/bin/sh`:
//! for `sed`'s `e` command and `awk`'s pipes and `system()`.

use std::io::{Read, Write};
use std::path::PathBuf;

use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::{ShellValue, ShellVariable, rawbytes};

use crate::stop::Here;

/// Why a command has no status: its thread is gone, or it was told to stop.
const STOPPED: &str = "the command's thread stopped";

/// Runs `command`, as GNU's `popen` runs it through `/bin/sh`: in a new
/// shell (here a lajush shell on a thread of its own) that gets only
/// `shell`'s exported variables and working directory, reads nothing, and
/// writes its errors to `stderr`. Returns what it wrote to its standard
/// output, not its status (GNU `sed` does not look at it).
pub(crate) fn run_command<SE: ShellExtensions>(
    shell: &brush_core::Shell<SE>,
    stderr: Option<OpenFile>,
    command: &[u8],
) -> Result<Vec<u8>, String> {
    run(shell, &rawbytes::decode(command), None, None, stderr).map(|(_, out)| out)
}

/// Runs a command as [`run_command`] does; returns its status, and its output when `stdout` is `None`. @param shell: whose variables and folder it gets;
/// @param command: the command; @param stdin: its input; @param stdout: where its output goes; @param stderr: where its errors go.
pub(crate) fn run<SE: ShellExtensions>(
    shell: &brush_core::Shell<SE>,
    command: &str,
    stdin: Option<Vec<u8>>,
    stdout: Option<OpenFile>,
    stderr: Option<OpenFile>,
) -> Result<(u8, Vec<u8>), String> {
    let (vars, cwd) = snapshot(shell);
    // As written: `/bin/sh` would see no Windows path rewriting either.
    let command = command.to_string();
    let stdin = match stdin {
        None => Stdin::Null,
        Some(bytes) => Stdin::Bytes(bytes),
    };
    let stdout = match stdout {
        Some(out) => Stdout::File(out),
        None => Stdout::Capture,
    };
    let here = Here::now();
    let done = std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .max_blocking_threads(crate::config::MAX_BLOCKING_THREADS)
                    .build()
                    .map_err(|e| e.to_string())?;
                let spawner = crate::spawner::ShellTaskSpawner::within(&here);
                let streams = Streams { stdin, stdout, stderr };
                let whole = run_in_new_shell(vars, cwd, streams, command, spawner.clone());
                let result = here.run(whole, |whole| runtime.block_on(whole)).unwrap_or_else(|| Err(STOPPED.into()));
                crate::spawner::finish_in_background(runtime, spawner);
                result
            })
            .join()
            .unwrap_or_else(|_| Err(STOPPED.into()))
    });
    crate::stop::check();
    done
}

/// A command started by [`spawn`], still running: what awk writes to
/// it, and the thread to join for its status once that writer is
/// dropped (its EOF). Dropping the handle without joining leaves the
/// thread to finish on its own; callers that owe the command a wait
/// join it exactly once.
pub(crate) struct PipeChild {
    pub(crate) writer: std::io::PipeWriter,
    pub(crate) join: std::thread::JoinHandle<Result<u8, String>>,
}

/// Starts a command as [`run`] does and returns the write end of its input at once; its own failures are its status, read from the join. @param shell: whose
/// variables and folder it gets; @param command: the command; @param stdout: where its output goes, discarded when `None`; @param stderr: where its errors go.
pub(crate) fn spawn<SE: ShellExtensions>(
    shell: &brush_core::Shell<SE>,
    command: &str,
    stdout: Option<OpenFile>,
    stderr: Option<OpenFile>,
) -> Result<PipeChild, String> {
    let (vars, cwd) = snapshot(shell);
    let command = command.to_string();
    let (reader, writer) = std::io::pipe().map_err(|e| crate::builtin_io::os_error_text(&e))?;
    let stdout = match stdout {
        Some(out) => Stdout::File(out),
        None => Stdout::Discard,
    };
    let here = Here::now();
    let join = std::thread::Builder::new()
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(crate::config::MAX_BLOCKING_THREADS)
                .build()
                .map_err(|e| e.to_string())?;
            let streams = Streams { stdin: Stdin::Pipe(reader), stdout, stderr };
            let spawner = crate::spawner::ShellTaskSpawner::within(&here);
            let whole = run_in_new_shell(vars, cwd, streams, command, spawner.clone());
            let result = here.run(whole, |whole| runtime.block_on(whole)).unwrap_or_else(|| Err(STOPPED.into())).map(|(status, _)| status);
            crate::spawner::finish_in_background(runtime, spawner);
            result
        })
        .map_err(|e| crate::builtin_io::os_error_text(&e))?;
    Ok(PipeChild { writer, join })
}

/// The exported variables and working directory a new shell starts
/// with: only `shell`'s exported variables, as `/bin/sh` would get.
fn snapshot<SE: ShellExtensions>(shell: &brush_core::Shell<SE>) -> (Vec<(String, String)>, PathBuf) {
    let vars: Vec<(String, String)> = shell
        .env()
        .iter_exported()
        .filter_map(|(name, var)| match var.resolve_value(shell) {
            ShellValue::String(value) => Some((name.clone(), value)),
            _ => None,
        })
        .collect();
    (vars, shell.working_dir().to_path_buf())
}

/// What the new shell reads.
enum Stdin {
    /// Nothing: the null device.
    Null,
    /// Bytes gathered before it started, fed from a thread.
    Bytes(Vec<u8>),
    /// The read end of a pipe whose write end the caller holds.
    Pipe(std::io::PipeReader),
}

/// Where the new shell's standard output goes.
enum Stdout {
    /// Straight to this descriptor, as the caller's own output.
    File(OpenFile),
    /// Into the returned bytes, drained as it is written.
    Capture,
    /// Nowhere anyone can read: drained in bounded pieces and
    /// dropped, so the command never blocks on a full pipe and
    /// nothing gathers.
    Discard,
}

/// What the new shell reads and writes.
struct Streams {
    stdin: Stdin,
    stdout: Stdout,
    stderr: Option<OpenFile>,
}

/// The body of [`run`] and [`spawn`], on its own thread and runtime; returns the status and the captured output.
/// @param vars: its whole environment; @param cwd: working directory; @param streams: its standard streams; @param command: what `sh -c` would run; @param spawner: admits its tasks.
async fn run_in_new_shell(
    vars: Vec<(String, String)>,
    cwd: PathBuf,
    streams: Streams,
    command: String,
    spawner: crate::spawner::ShellTaskSpawner,
) -> Result<(u8, Vec<u8>), String> {
    let mut shell = crate::engine::new_shell_with_spawner(spawner).await.map_err(|e| e.to_string())?;
    let inherited: Vec<String> = shell.env().iter_exported().map(|(name, _)| name.clone()).collect();
    for name in inherited {
        shell.env_mut().unset(&name).map_err(|e| e.to_string())?;
    }
    for (name, value) in vars {
        let mut var = ShellVariable::new(value);
        var.export();
        shell.set_env_global(&name, var).map_err(|e| e.to_string())?;
    }
    shell.set_working_dir(&cwd).map_err(|e| e.to_string())?;
    let (stdin, feeder) = match streams.stdin {
        Stdin::Null => (brush_core::openfiles::null().map_err(|e| e.to_string())?, None),
        Stdin::Bytes(bytes) => {
            let (reader, mut writer) = std::io::pipe().map_err(|e| e.to_string())?;
            // A command that stops reading early ends the write; that is fine.
            let feeder = std::thread::spawn(move || {
                let _ = writer.write_all(&bytes);
            });
            (OpenFile::from(reader), Some(feeder))
        }
        Stdin::Pipe(reader) => (OpenFile::from(reader), None),
    };
    let (stdout, collector) = match streams.stdout {
        Stdout::File(out) => (out, None),
        Stdout::Capture => {
            let (mut reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
            let collector = std::thread::spawn(move || {
                let mut out = Vec::new();
                reader.read_to_end(&mut out).map(|_| out)
            });
            (OpenFile::from(writer), Some(collector))
        }
        Stdout::Discard => {
            let (mut reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
            let collector = std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                Ok(Vec::new())
            });
            (OpenFile::from(writer), Some(collector))
        }
    };
    let mut files = vec![(OpenFiles::STDIN_FD, stdin), (OpenFiles::STDOUT_FD, stdout)];
    files.extend(streams.stderr.map(|e| (OpenFiles::STDERR_FD, e)));
    shell.replace_open_files(files.into_iter());
    let status = match shell.run_dash_c_command(&command).await {
        Ok(result) => result.exit_code.into(),
        Err(_) => 127,
    };
    // The pipes' last copies go with the shell, so the reader sees the end
    // and the writer stops.
    drop(shell);
    if let Some(feeder) = feeder {
        let _ = feeder.join();
    }
    let out = match collector {
        Some(c) => c.join().map_err(|_| "the reader stopped".to_string())?.map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    Ok((status, out))
}
