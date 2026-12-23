//! Settings that vary per machine or client, read once at startup.
//!
//! Every value has a default and can be overridden by an environment
//! variable; a value that does not parse or is out of range is an error that
//! names the variable, never a silent fallback.

use std::path::PathBuf;
use std::time::Duration;

use crate::output::{OutputFiles, Room};

/// Validated runtime settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Largest command frame, in bytes (`LAJUSH_FRAME_LIMIT`).
    pub frame_limit: u32,
    /// Time a command may run before it is stopped (`LAJUSH_TIMEOUT_MS`).
    pub timeout: CallTimeout,
    /// Most bytes of an output stream (stdout, stderr) a reply shows whole
    /// (`LAJUSH_OUTPUT_CAP`); of a longer one it shows [`crate::output::CUT`].
    pub output_cap: usize,
    /// Where cut output is kept whole (`LAJUSH_OUTPUT_DIR`), and the most
    /// bytes one such file holds (`LAJUSH_OUTPUT_FILE_CAP`).
    pub output_files: OutputFiles,
    /// Least output, in bytes, that a note stands for when the same command
    /// in the same folder gave it last time (`LAJUSH_SAME_MIN`, `off` for
    /// never).
    pub same_min: Option<usize>,
    /// Whether answers to read-only built-in commands are kept and used
    /// again while the files they name are unchanged (`LAJUSH_CACHE`, `on`
    /// or `off`).
    pub cache: bool,
    /// Whether a changed output of the same command in the same folder is
    /// sent as the lines that changed (`LAJUSH_DELTA`, `on` or `off`); it
    /// needs `same_min`.
    pub delta: bool,
    /// Whether runs of routine lines in an output past 4,096 bytes (a test that passed) are counted instead of shown (`LAJUSH_FOLD`, `on` or `off`).
    pub fold: bool,
    /// Whether secret-shaped output is redacted before it is returned or
    /// kept (`LAJUSH_REDACT_SECRETS`, `on` by default or `off`).
    pub redact_secrets: bool,
    /// Whether `lajush mcp` relays to a core shared by the clients started
    /// the same way (`LAJUSH_SHARED`, `on` or `off`).
    pub shared: bool,
    /// Whether `lajush mcp` relays to a core of its own, which it moves to a
    /// later program once an update leaves one beside it (`LAJUSH_RELAY`,
    /// `on`, the default, or `off`). `LAJUSH_SHARED=on` comes first.
    pub relay: bool,
    /// The shared core's pipe (`LAJUSH_PIPE`: `\\.\pipe\...` on Windows, a
    /// socket's absolute path on Unix); by default one
    /// named for this program, the user and the environment.
    pub pipe: Option<String>,
    /// How long a shared core with no client waits before it ends
    /// (`LAJUSH_CORE_IDLE_MS`).
    pub core_idle: Duration,
    /// How long to wait for output pipes to close after a command ends
    /// (`LAJUSH_DRAIN_MS`); a background process holding them past this is
    /// reported, not waited for.
    pub drain: Duration,
    /// How long a new shell may take to say it is ready, and a relay's new
    /// core to answer `initialize`,
    /// (`LAJUSH_READY_MS`) before it is given up on.
    pub ready: Duration,
    /// Most commands the MCP server runs at once (`LAJUSH_MAX_CALLS`);
    /// by default one per logical processor.
    pub max_calls: usize,
    /// Most shell tasks (background jobs, pipeline stages, substitutions)
    /// admitted at once in one shell (`LAJUSH_MAX_SHELL_TASKS`); a task
    /// past this is rejected, not queued. See [`crate::spawner`].
    pub max_shell_tasks: usize,
}

/// Settings a worker uses; the caller validates the whole config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkerSettings {
    /// Largest frame, in bytes (`LAJUSH_FRAME_LIMIT`).
    pub frame_limit: u32,
    /// Pipe drain wait after a command ends (`LAJUSH_DRAIN_MS`).
    pub drain: Duration,
    /// Shell tasks admitted at once (`LAJUSH_MAX_SHELL_TASKS`).
    pub max_shell_tasks: usize,
}

/// A timeout for one call: from 1 ms to [`MAX_TIMEOUT`], so a zero or
/// overflowing deadline cannot be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallTimeout(Duration);

impl CallTimeout {
    /// The longest timeout, [`MAX_TIMEOUT`].
    pub const MAX: Self = Self(MAX_TIMEOUT);

    /// Checks `ms`, read from the setting or parameter `name`, against the
    /// accepted range.
    pub fn from_millis(name: &str, ms: u64) -> Result<Self, ConfigError> {
        let max = MAX_TIMEOUT.as_millis() as u64;
        if (1..=max).contains(&ms) {
            Ok(Self(Duration::from_millis(ms)))
        } else {
            Err(ConfigError(format!("{name}={ms} is out of range; it must be 1 to {max}")))
        }
    }

    pub fn get(self) -> Duration {
        self.0
    }
}

/// A setting that could not be used.
#[derive(Debug, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

/// Longest accepted command timeout: one day.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// What every pipe name starts with: Windows' pipe folder, or on Unix the
/// root of the absolute path of a socket.
#[cfg(windows)]
const PIPE_PREFIX: &str = r"\\.\pipe\";
#[cfg(unix)]
const PIPE_PREFIX: &str = "/";

/// Whether `name` names a pipe: `\\.\pipe\` and more (Windows), or an
/// absolute path (Unix: a socket's).
fn is_pipe_name(name: &str) -> bool {
    name.len() > PIPE_PREFIX.len() && name.get(..PIPE_PREFIX.len()).is_some_and(|s| s.eq_ignore_ascii_case(PIPE_PREFIX))
}

/// Longest accepted output drain wait: one minute.
pub const MAX_DRAIN: Duration = Duration::from_secs(60);

/// Output drain wait when `LAJUSH_DRAIN_MS` is unset.
pub const DEFAULT_DRAIN: Duration = Duration::from_millis(200);

/// Longest accepted shell start wait: ten minutes.
pub const MAX_READY: Duration = Duration::from_secs(10 * 60);

/// Smallest accepted frame limit: one output chunk must fit with room to spare.
pub const MIN_FRAME_LIMIT: u32 = 64 * 1024;

/// Most accepted commands at once.
pub const MAX_CALLS: usize = 1024;

/// Most blocking-pool threads a shell runtime may grow to: the shell tasks, which run there (see [`crate::spawner`]), and the headroom.
/// A thread is started when a task needs one and ends once it has been idle for a while.
pub const MAX_BLOCKING_THREADS: usize = MAX_SHELL_TASKS + BLOCKING_HEADROOM;

/// Blocking-pool threads kept free of shell tasks for other blocking work (process-substitution draining, file I/O).
/// The pool itself is not partitioned, so this is headroom, not a reservation.
pub const BLOCKING_HEADROOM: usize = 16;

/// Most shell tasks admitted at once, and the largest accepted `LAJUSH_MAX_SHELL_TASKS`: far more than scripts start, and few enough that one that starts them without end is stopped, as a system's limit of processes stops it.
pub const MAX_SHELL_TASKS: usize = 1024;

/// Shell tasks admitted at once when `LAJUSH_MAX_SHELL_TASKS` is unset.
pub const DEFAULT_SHELL_TASKS: usize = MAX_SHELL_TASKS;

/// The frame limit when `LAJUSH_FRAME_LIMIT` is unset.
pub const DEFAULT_FRAME_LIMIT: u32 = 16 * 1024 * 1024;

impl Default for Config {
    fn default() -> Self {
        Self {
            frame_limit: DEFAULT_FRAME_LIMIT,
            timeout: CallTimeout(Duration::from_secs(120)),
            output_cap: 30_000,
            output_files: OutputFiles {
                dir: std::env::temp_dir().join("lajush-output"),
                file_cap: 16 * 1024 * 1024,
                total_cap: 256 * 1024 * 1024,
            },
            same_min: Some(4096),
            cache: true,
            delta: true,
            fold: true,
            redact_secrets: true,
            shared: false,
            relay: true,
            pipe: None,
            core_idle: Duration::from_secs(10 * 60),
            drain: DEFAULT_DRAIN,
            ready: Duration::from_secs(10),
            max_calls: std::thread::available_parallelism().map_or(1, usize::from).min(MAX_CALLS),
            max_shell_tasks: DEFAULT_SHELL_TASKS,
        }
    }
}

impl Config {
    /// How much of one output stream a reply shows.
    pub fn room(&self) -> Room {
        Room { fold: self.fold, ..Room::new(self.output_cap) }
    }

    /// Reads the settings from the process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// The frame limit from the environment alone (`LAJUSH_FRAME_LIMIT`),
    /// for a caller that needs it before the whole config is read: `lajush
    /// run` forks its worker first, and the frame limit is the one setting
    /// the spawn needs. Same validation as [`Config::from_env`].
    pub fn frame_limit_from_env() -> Result<u32, ConfigError> {
        Self::frame_limit_from_lookup(|name| std::env::var(name).ok())
    }

    /// [`Config::frame_limit_from_env`] through `lookup`, for tests.
    /// The shell task cap from the environment alone
    /// (`LAJUSH_MAX_SHELL_TASKS`), for a caller that builds a shell
    /// without the whole config: `lajush bash` and the standalone engine.
    /// Same validation as [`Config::from_env`].
    pub fn max_shell_tasks_from_env() -> Result<usize, ConfigError> {
        Self::max_shell_tasks_from_lookup(|name| std::env::var(name).ok())
    }

    /// [`Config::max_shell_tasks_from_env`] through `lookup`, for tests.
    pub fn max_shell_tasks_from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<usize, ConfigError> {
        Ok(number(&lookup, "LAJUSH_MAX_SHELL_TASKS", DEFAULT_SHELL_TASKS as u64, 1, MAX_SHELL_TASKS as u64)? as usize)
    }

    /// Worker settings from the environment alone; same validation as [`Config::from_env`].
    pub fn worker_from_env() -> Result<WorkerSettings, ConfigError> {
        Self::worker_from_lookup(env_var)
    }

    /// Worker settings through `lookup`, for tests.
    /// @param lookup: returns a variable's value.
    pub fn worker_from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<WorkerSettings, ConfigError> {
        Ok(WorkerSettings {
            frame_limit: Self::frame_limit_from_lookup(&lookup)?,
            drain: Self::drain_from_lookup(&lookup)?,
            max_shell_tasks: Self::max_shell_tasks_from_lookup(&lookup)?,
        })
    }

    /// Drain wait through `lookup`, for tests.
    /// @param lookup: returns a variable's value.
    pub fn drain_from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Duration, ConfigError> {
        let ms = number(&lookup, "LAJUSH_DRAIN_MS", DEFAULT_DRAIN.as_millis() as u64, 0, MAX_DRAIN.as_millis() as u64)?;
        Ok(Duration::from_millis(ms))
    }

    /// Frame limit through `lookup`, for tests.
    /// @param lookup: returns a variable's value.
    pub fn frame_limit_from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<u32, ConfigError> {
        let frame_limit = number(&lookup, "LAJUSH_FRAME_LIMIT", u64::from(DEFAULT_FRAME_LIMIT), u64::from(MIN_FRAME_LIMIT), u64::MAX)?;
        u32::try_from(frame_limit)
            .map_err(|_| ConfigError(format!("LAJUSH_FRAME_LIMIT={frame_limit} is too large; the most is {}", u32::MAX)))
    }

    /// @param lookup: returns a variable's value.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let d = Self::default();
        let frame_limit = Self::frame_limit_from_lookup(&lookup)?;
        let ms = |d: Duration| d.as_millis() as u64;
        Ok(Self {
            frame_limit,
            timeout: CallTimeout::from_millis(
                "LAJUSH_TIMEOUT_MS",
                number(&lookup, "LAJUSH_TIMEOUT_MS", ms(d.timeout.get()), 0, u64::MAX)?,
            )?,
            output_cap: number(&lookup, "LAJUSH_OUTPUT_CAP", d.output_cap as u64, 1, usize::MAX as u64)? as usize,
            output_files: OutputFiles {
                dir: folder(&lookup, "LAJUSH_OUTPUT_DIR", d.output_files.dir)?,
                file_cap: number(&lookup, "LAJUSH_OUTPUT_FILE_CAP", d.output_files.file_cap, 1, u64::MAX)?,
                total_cap: number(&lookup, "LAJUSH_OUTPUT_TOTAL_CAP", d.output_files.total_cap, 1, u64::MAX)?,
            },
            same_min: match lookup("LAJUSH_SAME_MIN") {
                Some(raw) if raw.trim() == "off" => None,
                _ => Some(number(&lookup, "LAJUSH_SAME_MIN", d.same_min.unwrap_or(4096) as u64, 1, usize::MAX as u64)? as usize),
            },
            cache: on_off(&lookup, "LAJUSH_CACHE", d.cache)?,
            delta: on_off(&lookup, "LAJUSH_DELTA", d.delta)?,
            fold: on_off(&lookup, "LAJUSH_FOLD", d.fold)?,
            redact_secrets: on_off(&lookup, "LAJUSH_REDACT_SECRETS", d.redact_secrets)?,
            shared: on_off(&lookup, "LAJUSH_SHARED", d.shared)?,
            relay: on_off(&lookup, "LAJUSH_RELAY", d.relay)?,
            pipe: match lookup("LAJUSH_PIPE") {
                None => None,
                Some(p) if is_pipe_name(&p) => Some(p),
                Some(other) => return Err(ConfigError(format!("LAJUSH_PIPE={other} must name a pipe, as {PIPE_PREFIX}name"))),
            },
            core_idle: Duration::from_millis(number(&lookup, "LAJUSH_CORE_IDLE_MS", ms(d.core_idle), 1, ms(MAX_TIMEOUT))?),
            drain: Self::drain_from_lookup(&lookup)?,
            ready: Duration::from_millis(number(&lookup, "LAJUSH_READY_MS", ms(d.ready), 1, ms(MAX_READY))?),
            max_calls: number(&lookup, "LAJUSH_MAX_CALLS", d.max_calls as u64, 1, MAX_CALLS as u64)? as usize,
            max_shell_tasks: Self::max_shell_tasks_from_lookup(&lookup)?,
        })
    }
}

/// Environment variable `name`, when set and Unicode.
/// @param name: variable name.
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// @param lookup: variable reader; @param name: variable; @param default: value when unset.
fn on_off(lookup: &impl Fn(&str) -> Option<String>, name: &str, default: bool) -> Result<bool, ConfigError> {
    match lookup(name).as_deref().map(str::trim) {
        None => Ok(default),
        Some("on") => Ok(true),
        Some("off") => Ok(false),
        Some(other) => Err(ConfigError(format!("{name}={other} must be on or off"))),
    }
}

/// The whole number in `name`, `default` when unset; from `min` to `max`.
fn number(lookup: &impl Fn(&str) -> Option<String>, name: &str, default: u64, min: u64, max: u64) -> Result<u64, ConfigError> {
    let Some(raw) = lookup(name) else { return Ok(default) };
    match raw.trim().parse::<u64>() {
        Ok(n) if n < min => Err(ConfigError(format!("{name}={raw} is too small; the least is {min}"))),
        Ok(n) if n > max => Err(ConfigError(format!("{name}={raw} is too large; the most is {max}"))),
        Ok(n) => Ok(n),
        Err(_) => Err(ConfigError(format!("{name}={raw} is not a whole number"))),
    }
}

/// The folder in `name`, `default` when unset: not empty, and not a file.
/// A relative one is made absolute, so a path built from it names the same
/// place from any working directory.
fn folder(lookup: &impl Fn(&str) -> Option<String>, name: &str, default: PathBuf) -> Result<PathBuf, ConfigError> {
    let Some(raw) = lookup(name) else { return Ok(default) };
    if raw.trim().is_empty() {
        return Err(ConfigError(format!("{name} is set but empty")));
    }
    let path = std::path::absolute(&raw).map_err(|e| ConfigError(format!("{name}={raw} cannot be used: {e}")))?;
    if path.exists() && !path.is_dir() {
        return Err(ConfigError(format!("{name}={raw} is a file, not a folder")));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pipe name this system takes.
    #[cfg(windows)]
    const GOOD_PIPE: &str = r"\\.\pipe\x";
    #[cfg(unix)]
    const GOOD_PIPE: &str = "/tmp/x.sock";

    /// An absolute folder path, not made yet.
    #[cfg(windows)]
    const GOOD_DIR: &str = r"Z:\not\made\yet";
    #[cfg(unix)]
    const GOOD_DIR: &str = "/not/made/yet";

    fn with(vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
        Config::from_lookup(|name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string()))
    }

    #[test]
    fn defaults_when_nothing_is_set() {
        assert_eq!(with(&[]), Ok(Config::default()));
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        assert_eq!(Config::default().max_calls, cores.min(MAX_CALLS));
    }

    #[test]
    fn frame_limit_reads_alone_with_the_same_validation() {
        let with_limit = |vars: &[(&str, &str)]| {
            Config::frame_limit_from_lookup(|name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string()))
        };
        assert_eq!(with_limit(&[]), Ok(DEFAULT_FRAME_LIMIT));
        assert_eq!(with_limit(&[("LAJUSH_FRAME_LIMIT", "1048576")]), Ok(1_048_576));
        for bad in ["1024", "99999999999", "lots", ""] {
            assert!(with_limit(&[("LAJUSH_FRAME_LIMIT", bad)]).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_value_can_be_overridden() {
        let c = with(&[
            ("LAJUSH_FRAME_LIMIT", "1048576"),
            ("LAJUSH_TIMEOUT_MS", "2500"),
            ("LAJUSH_OUTPUT_CAP", "4096"),
            ("LAJUSH_DRAIN_MS", "0"),
            ("LAJUSH_READY_MS", "1"),
            ("LAJUSH_MAX_CALLS", "3"),
            ("LAJUSH_OUTPUT_DIR", GOOD_DIR),
            ("LAJUSH_OUTPUT_FILE_CAP", "1"),
            ("LAJUSH_OUTPUT_TOTAL_CAP", "2"),
            ("LAJUSH_SAME_MIN", "1"),
            ("LAJUSH_CACHE", "off"),
            ("LAJUSH_DELTA", "off"),
            ("LAJUSH_FOLD", "off"),
            ("LAJUSH_REDACT_SECRETS", "off"),
            ("LAJUSH_SHARED", "on"),
            ("LAJUSH_RELAY", "on"),
            ("LAJUSH_PIPE", GOOD_PIPE),
            ("LAJUSH_CORE_IDLE_MS", "5"),
            ("LAJUSH_MAX_SHELL_TASKS", "4"),
        ])
        .unwrap();
        assert_eq!(
            c,
            Config {
                frame_limit: 1_048_576,
                timeout: CallTimeout(Duration::from_millis(2500)),
                output_cap: 4096,
                output_files: OutputFiles { dir: GOOD_DIR.into(), file_cap: 1, total_cap: 2 },
                same_min: Some(1),
                cache: false,
                delta: false,
                fold: false,
                redact_secrets: false,
                shared: true,
                relay: true,
                pipe: Some(GOOD_PIPE.into()),
                core_idle: Duration::from_millis(5),
                drain: Duration::ZERO,
                ready: Duration::from_millis(1),
                max_calls: 3,
                max_shell_tasks: 4,
            }
        );
    }

    #[test]
    fn the_shell_task_cap_reads_alone_with_the_same_validation() {
        let with_cap = |vars: &[(&str, &str)]| {
            Config::max_shell_tasks_from_lookup(|name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string()))
        };
        assert_eq!(with_cap(&[]), Ok(DEFAULT_SHELL_TASKS));
        assert_eq!(with_cap(&[("LAJUSH_MAX_SHELL_TASKS", "1")]), Ok(1));
        assert_eq!(with_cap(&[("LAJUSH_MAX_SHELL_TASKS", "1024")]), Ok(1024));
        for bad in ["0", "1025", "lots", ""] {
            assert!(with_cap(&[("LAJUSH_MAX_SHELL_TASKS", bad)]).is_err(), "{bad}");
        }
        assert_eq!(MAX_SHELL_TASKS + BLOCKING_HEADROOM, MAX_BLOCKING_THREADS);
    }

    #[test]
    fn same_output_notes_can_be_turned_off() {
        assert_eq!(with(&[("LAJUSH_SAME_MIN", "off")]).map(|c| c.same_min), Ok(None));
        assert_eq!(Config::default().same_min, Some(4096));
        assert!(Config::default().delta);
    }

    /// A server moves to an update without a restart unless told not to.
    #[test]
    fn the_relay_is_on_by_default_and_off_when_asked() {
        assert!(Config::default().relay);
        assert!(!with(&[("LAJUSH_RELAY", "off")]).unwrap().relay);
    }

    #[test]
    fn output_is_capped_at_4_kib_a_stream_by_default() {
        assert_eq!(Config::default().output_cap, 30_000);
    }

    #[test]
    fn the_largest_values_are_accepted() {
        let c = with(&[
            ("LAJUSH_TIMEOUT_MS", "86400000"),
            ("LAJUSH_DRAIN_MS", "60000"),
            ("LAJUSH_READY_MS", "600000"),
            ("LAJUSH_MAX_CALLS", "1024"),
            ("LAJUSH_MAX_SHELL_TASKS", "1024"),
        ])
        .unwrap();
        assert_eq!((c.timeout.get(), c.drain, c.ready, c.max_calls), (MAX_TIMEOUT, MAX_DRAIN, MAX_READY, MAX_CALLS));
        assert_eq!(c.max_shell_tasks, MAX_SHELL_TASKS);
        assert!(std::time::Instant::now().checked_add(MAX_TIMEOUT).is_some());
    }

    #[test]
    fn call_timeouts_are_bounded() {
        assert_eq!(CallTimeout::from_millis("timeout_ms", 1).map(CallTimeout::get), Ok(Duration::from_millis(1)));
        assert_eq!(CallTimeout::from_millis("timeout_ms", 86_400_000).map(CallTimeout::get), Ok(MAX_TIMEOUT));
        for bad in [0, 86_400_001, u64::MAX] {
            let err = CallTimeout::from_millis("timeout_ms", bad).unwrap_err();
            assert!(err.0.contains("timeout_ms") && err.0.contains(&bad.to_string()), "{err}");
        }
    }

    #[test]
    fn bad_values_name_the_variable() {
        for (var, value) in [
            ("LAJUSH_TIMEOUT_MS", "soon"),
            ("LAJUSH_TIMEOUT_MS", "0"),
            ("LAJUSH_OUTPUT_CAP", "-1"),
            ("LAJUSH_OUTPUT_CAP", "0"),
            ("LAJUSH_FRAME_LIMIT", "1024"),
            ("LAJUSH_FRAME_LIMIT", "99999999999"),
            ("LAJUSH_DRAIN_MS", ""),
            ("LAJUSH_TIMEOUT_MS", "86400001"),
            ("LAJUSH_TIMEOUT_MS", "18446744073709551615"),
            ("LAJUSH_DRAIN_MS", "60001"),
            ("LAJUSH_READY_MS", "0"),
            ("LAJUSH_READY_MS", "600001"),
            ("LAJUSH_MAX_CALLS", "0"),
            ("LAJUSH_MAX_CALLS", "1025"),
            ("LAJUSH_MAX_CALLS", "many"),
            ("LAJUSH_OUTPUT_FILE_CAP", "0"),
            ("LAJUSH_OUTPUT_FILE_CAP", "lots"),
            ("LAJUSH_OUTPUT_TOTAL_CAP", "0"),
            ("LAJUSH_OUTPUT_DIR", ""),
            ("LAJUSH_OUTPUT_DIR", " "),
            ("LAJUSH_OUTPUT_DIR", file!()),
            ("LAJUSH_SAME_MIN", "0"),
            ("LAJUSH_SAME_MIN", "lots"),
            ("LAJUSH_SAME_MIN", ""),
            ("LAJUSH_CACHE", "maybe"),
            ("LAJUSH_DELTA", "maybe"),
            ("LAJUSH_FOLD", "maybe"),
            ("LAJUSH_REDACT_SECRETS", "maybe"),
            ("LAJUSH_SHARED", "maybe"),
            ("LAJUSH_RELAY", "maybe"),
            ("LAJUSH_PIPE", "pipe"),
            ("LAJUSH_PIPE", PIPE_PREFIX),
            ("LAJUSH_CORE_IDLE_MS", "0"),
            ("LAJUSH_MAX_SHELL_TASKS", "0"),
            ("LAJUSH_MAX_SHELL_TASKS", "1025"),
            ("LAJUSH_MAX_SHELL_TASKS", "many"),
            ("LAJUSH_MAX_SHELL_TASKS", ""),
        ] {
            let err = with(&[(var, value)]).unwrap_err();
            assert!(err.0.contains(var) && err.0.contains(value), "{var}={value}: {err}");
        }
    }
}
