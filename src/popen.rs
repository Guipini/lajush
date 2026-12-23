//! Commands run as GNU's `popen` and `system` run them through `/bin/sh`:
//! for `sed`'s `e` command and `awk`'s pipes and `system()`.

use std::io::{Read, Write};
use std::path::PathBuf;

use brush_core::commands::ExecutionContext;
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::{ShellFd, ShellValue, ShellVariable, rawbytes};

use crate::stop::Here;

/// Why a command has no status: its thread is gone, or it was told to stop.
const STOPPED: &str = "the command's thread stopped";

/// Runs a command as GNU's `popen` runs it through `/bin/sh`: in a new shell, on a thread of its own, that has of the caller what a program has ([`Inherited`]) and reads nothing.
/// Returns what it wrote to its standard output, not its status, at which GNU `sed` does not look. @param context: the running built-in; @param command: the command.
pub(crate) fn run_command<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, command: &[u8]) -> Result<Vec<u8>, String> {
    run(context, &rawbytes::decode(command), None, None).map(|(_, out)| out)
}

/// Runs a command as [`run_command`] does; returns its status, and its output when `stdout` is `None`. @param context: the running built-in;
/// @param command: the command; @param stdin: its input; @param stdout: where its output goes.
pub(crate) fn run<SE: ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    command: &str,
    stdin: Option<Vec<u8>>,
    stdout: Option<OpenFile>,
) -> Result<(u8, Vec<u8>), String> {
    let inherited = Inherited::of(context);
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
                let whole = run_in_new_shell(inherited, stdin, stdout, command, spawner.clone());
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

/// Starts a command as [`run`] does and returns the write end of its input at once; its own failures are its status, read from the join. Its output goes where the built-in's does.
/// @param context: the running built-in; @param command: the command.
pub(crate) fn spawn<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, command: &str) -> Result<PipeChild, String> {
    let inherited = Inherited::of(context);
    let command = command.to_string();
    let (reader, writer) = std::io::pipe().map_err(|e| crate::builtin_io::os_error_text(&e))?;
    let stdout = context.try_fd(OpenFiles::STDOUT_FD).map_or(Stdout::Discard, Stdout::File);
    let here = Here::now();
    let join = std::thread::Builder::new()
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(crate::config::MAX_BLOCKING_THREADS)
                .build()
                .map_err(|e| e.to_string())?;
            let spawner = crate::spawner::ShellTaskSpawner::within(&here);
            let whole = run_in_new_shell(inherited, Stdin::Pipe(reader), stdout, command, spawner.clone());
            let result = here.run(whole, |whole| runtime.block_on(whole)).unwrap_or_else(|| Err(STOPPED.into())).map(|(status, _)| status);
            crate::spawner::finish_in_background(runtime, spawner);
            result
        })
        .map_err(|e| crate::builtin_io::os_error_text(&e))?;
    Ok(PipeChild { writer, join })
}

/// What `/bin/sh` has of the shell that starts it, as any program has: nothing else of that shell reaches it.
struct Inherited {
    /// The exported variables.
    vars: Vec<(String, String)>,
    cwd: PathBuf,
    /// The file mask, and what `ulimit` set.
    limits: brush_core::limits::Limits,
    /// The signals that are ignored, and stay so.
    ignored: Vec<i32>,
    /// The open files; standard input and output are the caller's to replace.
    files: Vec<(ShellFd, OpenFile)>,
}

impl Inherited {
    /// @param context: the running built-in.
    fn of<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>) -> Self {
        let shell = &*context.shell;
        let vars = shell.env().iter_exported().filter_map(|(name, var)| match var.resolve_value(shell) {
            ShellValue::String(value) => Some((name.clone(), value)),
            _ => None,
        });
        Self {
            vars: vars.collect(),
            cwd: shell.working_dir().to_path_buf(),
            limits: shell.limits().clone(),
            ignored: shell.traps().ignored_signals(false),
            files: context.iter_fds().collect(),
        }
    }

    /// A new shell that has all this, as `sh` runs. @param spawner: admits its tasks.
    async fn into_shell(self, spawner: crate::spawner::ShellTaskSpawner) -> Result<crate::engine::Shell, brush_core::Error> {
        let mut shell = crate::engine::new_named_shell_with_spawner(Some("sh".into()), Vec::new(), spawner).await?;
        let others: Vec<String> = shell.env().iter_exported().map(|(name, _)| name.clone()).collect();
        for name in others {
            shell.env_mut().unset(&name)?;
        }
        for (name, value) in self.vars {
            let mut var = ShellVariable::new(value);
            var.export();
            shell.set_env_global(&name, var)?;
        }
        shell.set_working_dir(&self.cwd)?;
        *shell.limits_mut() = self.limits;
        shell.traps_mut().ignore_for_good(self.ignored);
        shell.replace_open_files(self.files.into_iter());
        let options = shell.options_mut();
        options.reads_env_file = false;
        options.posix_mode = true;
        Ok(shell)
    }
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

/// The body of [`run`] and [`spawn`], on its own thread and runtime; returns the status and the captured output.
/// @param inherited: what the shell has of its caller; @param stdin: what it reads; @param stdout: where its output goes; @param command: what `sh -c` would run; @param spawner: admits its tasks.
async fn run_in_new_shell(
    inherited: Inherited,
    stdin: Stdin,
    stdout: Stdout,
    command: String,
    spawner: crate::spawner::ShellTaskSpawner,
) -> Result<(u8, Vec<u8>), String> {
    let (stdin, feeder) = match stdin {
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
    let (stdout, collector) = match stdout {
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
    let mut inherited = inherited;
    inherited.files.retain(|(fd, _)| *fd != OpenFiles::STDIN_FD && *fd != OpenFiles::STDOUT_FD);
    inherited.files.extend([(OpenFiles::STDIN_FD, stdin), (OpenFiles::STDOUT_FD, stdout)]);
    let mut shell = inherited.into_shell(spawner).await.map_err(|e| e.to_string())?;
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
