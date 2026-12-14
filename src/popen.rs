//! Commands run as GNU's `popen` and `system` run them through `/bin/sh`:
//! for `sed`'s `e` command and `awk`'s pipes and `system()`.

use std::io::{Read, Write};
use std::path::PathBuf;

use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::{ShellValue, ShellVariable, rawbytes};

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

/// Runs `command` in a new shell as [`run_command`] does, reading `stdin`
/// (nothing when `None`) and writing to `stdout`, or, when that is `None`,
/// into the returned bytes. Returns its status and those bytes.
pub(crate) fn run<SE: ShellExtensions>(
    shell: &brush_core::Shell<SE>,
    command: &str,
    stdin: Option<Vec<u8>>,
    stdout: Option<OpenFile>,
    stderr: Option<OpenFile>,
) -> Result<(u8, Vec<u8>), String> {
    let vars: Vec<(String, String)> = shell
        .env()
        .iter_exported()
        .filter_map(|(name, var)| match var.resolve_value(shell) {
            ShellValue::String(value) => Some((name.clone(), value)),
            _ => None,
        })
        .collect();
    let cwd = shell.working_dir().to_path_buf();
    // As written: `/bin/sh` would see no Windows path rewriting either.
    let command = command.to_string();
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .max_blocking_threads(crate::config::MAX_BLOCKING_THREADS)
                    .build()
                    .map_err(|e| e.to_string())?;
                let result = runtime.block_on(run_in_new_shell(vars, cwd, Streams { stdin, stdout, stderr }, command));
                crate::spawner::shutdown_runtime(runtime);
                result
            })
            .join()
            .unwrap_or_else(|_| Err("the command's thread stopped".into()))
    })
}

/// What the new shell reads and writes.
struct Streams {
    stdin: Option<Vec<u8>>,
    stdout: Option<OpenFile>,
    stderr: Option<OpenFile>,
}

/// The body of [`run`], on its own thread and runtime.
async fn run_in_new_shell(vars: Vec<(String, String)>, cwd: PathBuf, streams: Streams, command: String) -> Result<(u8, Vec<u8>), String> {
    let mut shell = crate::engine::new_shell().await.map_err(|e| e.to_string())?;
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
        None => (brush_core::openfiles::null().map_err(|e| e.to_string())?, None),
        Some(bytes) => {
            let (reader, mut writer) = std::io::pipe().map_err(|e| e.to_string())?;
            // A command that stops reading early ends the write; that is fine.
            let feeder = std::thread::spawn(move || {
                let _ = writer.write_all(&bytes);
            });
            (OpenFile::from(reader), Some(feeder))
        }
    };
    let (stdout, collector) = match streams.stdout {
        Some(out) => (out, None),
        None => {
            let (mut reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
            let collector = std::thread::spawn(move || {
                let mut out = Vec::new();
                reader.read_to_end(&mut out).map(|_| out)
            });
            (OpenFile::from(writer), Some(collector))
        }
    };
    let mut files = vec![(OpenFiles::STDIN_FD, stdin), (OpenFiles::STDOUT_FD, stdout)];
    files.extend(streams.stderr.map(|e| (OpenFiles::STDERR_FD, e)));
    shell.replace_open_files(files.into_iter());
    let params = shell.default_exec_params();
    let status = match shell.run_string(&command, &brush_core::SourceInfo::default(), &params).await {
        Ok(result) => result.exit_code.into(),
        Err(_) => 127,
    };
    // The pipes' last copies go with the shell, so the reader sees the end
    // and the writer stops.
    drop(params);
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
