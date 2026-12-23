//! In-process `timeout`, after GNU coreutils 9.12: runs a command and ends
//! it if it is still running after a time.
//!
//! Options follow GNU `timeout`: `-f`/`--foreground`, `-k`/`--kill-after`,
//! `-p`/`--preserve-status`, `-s`/`--signal`, `-v`/`--verbose`, long forms by
//! any unambiguous prefix. Options end at the first operand (the duration),
//! so the command's own options are its own. A duration is a floating-point
//! number as C's `strtod` reads it (hex and `inf` too) with an optional `s`,
//! `m`, `h` or `d`; `0` means no limit.
//!
//! The command runs in a new lajush process (`lajush timeout-run`), as GNU
//! runs it in a process of its own: it gets the exported variables, the
//! working directory and the standard streams, not the shell's functions or
//! other variables. That process first joins a Windows job made for it, so
//! everything it starts is in the job too. When the time is up, `timeout`
//! ends that process and then every process in the job: nothing the command
//! started outlives it. With `--foreground` only the command's own process is
//! ended, as GNU leaves its children alone then.
//!
//! On Unix that process starts a session of its own instead (its job, see
//! [`crate::job`]), and the signal itself is sent, to the process and then
//! (without `--foreground`) to every process of its session and process
//! group, as GNU sends it to its group: the command may catch or ignore it,
//! and `-k` sends `KILL` later.
//!
//! Windows has no signals. Ending a process stands for every signal whose
//! default action on Linux ends one, and the command cannot catch or ignore
//! it; the signals that by default do not end a process (`0`, `CHLD`, `CONT`,
//! `STOP`, `TSTP`, `TTIN`, `TTOU`, `URG`, `WINCH`) leave it running (`STOP`
//! would stop it on Linux). An ended command's status is 128 plus the
//! signal's Linux number, as for a Linux process a signal ended.
//!
//! The exit status is GNU's: the command's own, or 124 when it timed out
//! (without `--preserve-status`), 125 when `timeout` itself fails, 126 when
//! the command cannot be run (a directory), 127 when it is not found, and
//! 137 when it was ended for `KILL`. A command is found as a program: a name
//! with a slash or backslash is a path, any other a lajush built-in that
//! stands for a program (`cat`, `echo`, `sleep`, ...) or a program on `PATH`.
//! Shell built-ins that are not programs (`cd`, `read`, ...) are not found,
//! as GNU's `execvp` does not find them.

use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{self, CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::processes::ProcessWaitResult;
use brush_core::{ExecutionResult, ExecutionSpawnResult};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::builtin_io::gnu_quote;
use crate::getopt::{Item, Spec, scan_to_operand};
use crate::job::Job;
#[cfg(windows)]
use crate::job::terminate_process;
use crate::program::findable;

/// The internal subcommand a timed command runs in: `lajush timeout-run
/// <job name> <command line>`.
pub const SUBCOMMAND: &str = "timeout-run";

const TIMED_OUT: u8 = 124;
const FAILED: u8 = 125;
const KILL: u32 = 9;
const TERM: u32 = 15;
/// Linux's `SIGRTMIN` and `SIGRTMAX` as glibc gives them.
const RTMIN: u32 = 34;
const RTMAX: u32 = 64;

const SPEC: Spec = Spec {
    flags: "fpv",
    valued: "ks",
    long: &[
        ("foreground", false),
        ("help", false),
        ("kill-after", true),
        ("preserve-status", false),
        ("signal", true),
        ("verbose", false),
        ("version", false),
    ],
    optional: &[],
};

const USAGE: &str = "\
Usage: timeout [OPTION]... DURATION COMMAND [ARG]...
Start COMMAND, and kill it if still running after DURATION.

Mandatory arguments to long options are mandatory for short options too.
  -f, --foreground
         when not running timeout directly from a shell prompt,
         allow COMMAND to read from the TTY and get TTY signals;
         in this mode, children of COMMAND will not be timed out
  -k, --kill-after=DURATION
         also send a KILL signal if COMMAND is still running
         this long after the initial signal was sent
  -p, --preserve-status
         exit with the same status as COMMAND,
         even when the command times out
  -s, --signal=SIGNAL
         specify the signal to be sent on timeout;
         SIGNAL may be a name like 'HUP' or a number;
         see 'kill -l' for a list of signals
  -v, --verbose
         diagnose to standard error any signal sent upon timeout
      --help        display this help and exit
      --version     output version information and exit

DURATION is a floating point number with an optional suffix:
's' for seconds (the default), 'm' for minutes, 'h' for hours or 'd' for days.
A duration of 0 disables the associated timeout.

Upon timeout, send the TERM signal to COMMAND, if no other SIGNAL specified.
The TERM signal kills any process that does not block or catch that signal.
It may be necessary to use the KILL signal, since this signal can't be caught.

Exit status:
  124  if COMMAND times out, and --preserve-status is not specified
  125  if the timeout command itself fails
  126  if COMMAND is found but cannot be invoked
  127  if COMMAND cannot be found
  137  if COMMAND (or timeout itself) is sent the KILL (9) signal (128+9)
  -    the exit status of COMMAND otherwise
";

/// Linux's signal names and numbers, in gnulib's `sig2str` order: a number's
/// first name here is the one `--verbose` shows.
const SIGNALS: &[(&str, u32)] = &[
    ("HUP", 1),
    ("INT", 2),
    ("QUIT", 3),
    ("ILL", 4),
    ("TRAP", 5),
    ("ABRT", 6),
    ("FPE", 8),
    ("KILL", 9),
    ("SEGV", 11),
    ("PIPE", 13),
    ("ALRM", 14),
    ("TERM", 15),
    ("USR1", 10),
    ("USR2", 12),
    ("CHLD", 17),
    ("URG", 23),
    ("STOP", 19),
    ("TSTP", 20),
    ("CONT", 18),
    ("TTIN", 21),
    ("TTOU", 22),
    ("SYS", 31),
    ("POLL", 29),
    ("VTALRM", 26),
    ("PROF", 27),
    ("XCPU", 24),
    ("XFSZ", 25),
    ("IOT", 6),
    ("BUS", 7),
    ("CLD", 17),
    ("IO", 29),
    ("PWR", 30),
    ("STKFLT", 16),
    ("WINCH", 28),
    ("EXIT", 0),
];

/// Signals whose default action on Linux does not end a process.
#[cfg(windows)]
const NOT_ENDING: &[u32] = &[0, 17, 18, 19, 20, 21, 22, 23, 28];

/// What to do, from the arguments.
#[derive(Debug, PartialEq)]
struct Plan {
    /// `None`: no limit.
    duration: Option<Duration>,
    kill_after: Option<Duration>,
    signal: u32,
    foreground: bool,
    preserve_status: bool,
    verbose: bool,
    /// The command and its arguments.
    command: Vec<String>,
}

#[derive(Debug, PartialEq)]
enum Parsed {
    Run(Plan),
    Help,
    Version,
    /// A usage error: its message (none when operands are missing), then
    /// GNU's "Try" line.
    Usage(Option<String>),
}

fn parse(args: &[String]) -> Parsed {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (items, first) = scan_to_operand(&refs, &SPEC);
    let mut plan = Plan {
        duration: None,
        kill_after: None,
        signal: TERM,
        foreground: false,
        preserve_status: false,
        verbose: false,
        command: Vec::new(),
    };
    for item in items {
        match item {
            Err(message) => return Parsed::Usage(Some(message)),
            Ok(Item::Short('f', _) | Item::Long("foreground", _)) => plan.foreground = true,
            Ok(Item::Short('p', _) | Item::Long("preserve-status", _)) => plan.preserve_status = true,
            Ok(Item::Short('v', _) | Item::Long("verbose", _)) => plan.verbose = true,
            Ok(Item::Short('k', Some(v)) | Item::Long("kill-after", Some(v))) => match duration(&v) {
                Ok(d) => plan.kill_after = d,
                Err(message) => return Parsed::Usage(Some(message)),
            },
            Ok(Item::Short('s', Some(v)) | Item::Long("signal", Some(v))) => match signal(&v) {
                Some(n) => plan.signal = n,
                None => return Parsed::Usage(Some(format!("{}: invalid signal", gnu_quote(v.as_bytes())))),
            },
            Ok(Item::Long("help", _)) => return Parsed::Help,
            Ok(Item::Long("version", _)) => return Parsed::Version,
            Ok(_) => {}
        }
    }
    let rest = &args[first..];
    if rest.len() < 2 {
        return Parsed::Usage(None);
    }
    match duration(&rest[0]) {
        Ok(d) => plan.duration = d,
        Err(message) => return Parsed::Usage(Some(message)),
    }
    plan.command = rest[1..].to_vec();
    Parsed::Run(plan)
}

/// GNU's `parse_duration`: `None` for no limit.
fn duration(text: &str) -> Result<Option<Duration>, String> {
    let invalid = || format!("invalid time interval {}", gnu_quote(text.as_bytes()));
    let (value, end) = strtod(text).ok_or_else(invalid)?;
    let scale = match &text[end..] {
        "" | "s" => 1.0,
        "m" => 60.0,
        "h" => 3600.0,
        "d" => 86400.0,
        _ => return Err(invalid()),
    };
    if value.is_nan() || value < 0.0 {
        return Err(invalid());
    }
    let seconds = value * scale;
    if seconds == 0.0 {
        return Ok(None);
    }
    // Past what a Duration holds (or infinite): never, in practice.
    Ok(Duration::try_from_secs_f64(seconds).ok().map(|d| d.max(Duration::from_nanos(1))))
}

/// C's `strtod` in the C locale: the value of the longest number at the
/// start of `text` (after white space), and where it ends; `None` when there
/// is none.
fn strtod(text: &str) -> Option<(f64, usize)> {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let negative = b.get(i) == Some(&b'-');
    if matches!(b.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let sign = if negative { -1.0 } else { 1.0 };
    let lower = text[i..].to_ascii_lowercase();
    if lower.starts_with("inf") {
        let len = if lower.starts_with("infinity") { 8 } else { 3 };
        return Some((sign * f64::INFINITY, i + len));
    }
    if lower.starts_with("nan") {
        let mut end = i + 3;
        if b.get(end) == Some(&b'(') {
            let close = b[end + 1..].iter().position(|&c| !c.is_ascii_alphanumeric() && c != b'_');
            if let Some(n) = close
                && b[end + 1 + n] == b')'
            {
                end += n + 2;
            }
        }
        return Some((f64::NAN, end));
    }
    if lower.starts_with("0x")
        && let Some((value, end)) = hex_float(b, i + 2)
    {
        return Some((sign * value, end));
    }
    let start = i;
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let whole = digits(i);
    i += whole;
    let mut fraction = 0;
    if b.get(i) == Some(&b'.') {
        fraction = digits(i + 1);
        if whole + fraction > 0 {
            i += 1 + fraction;
        }
    }
    if whole + fraction == 0 {
        return None;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let n = digits(j);
        if n > 0 {
            i = j + n;
        }
    }
    let mut number = text[start..i].to_string();
    if number.ends_with('.') {
        number.push('0');
    }
    if number.starts_with('.') {
        number.insert(0, '0');
    }
    number.parse::<f64>().ok().map(|v| (sign * v, i))
}

/// The value and end of a hex float's digits from `at` (after `0x`):
/// `h[.h][p[+-]d]`, or `None` without a hex digit.
fn hex_float(b: &[u8], at: usize) -> Option<(f64, usize)> {
    let mut i = at;
    let mut value = 0.0f64;
    let mut seen = false;
    while let Some(d) = b.get(i).and_then(|c| (*c as char).to_digit(16)) {
        value = value * 16.0 + f64::from(d);
        seen = true;
        i += 1;
    }
    if b.get(i) == Some(&b'.') {
        let mut scale = 1.0 / 16.0;
        let mut j = i + 1;
        while let Some(d) = b.get(j).and_then(|c| (*c as char).to_digit(16)) {
            value += f64::from(d) * scale;
            scale /= 16.0;
            seen = true;
            j += 1;
        }
        if seen {
            i = j;
        }
    }
    if !seen {
        return None;
    }
    if matches!(b.get(i), Some(b'p' | b'P')) {
        let mut j = i + 1;
        let negative = b.get(j) == Some(&b'-');
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let n = b[j..].iter().take_while(|c| c.is_ascii_digit()).count();
        if n > 0 {
            let exp: i32 = std::str::from_utf8(&b[j..j + n]).ok()?.parse().unwrap_or(i32::MAX);
            value *= 2f64.powi(if negative { -exp } else { exp });
            i = j + n;
        }
    }
    Some((value, i))
}

/// coreutils' `operand2sig`: a signal number or name (any case, `SIG`
/// optional) as a Linux signal number.
fn signal(operand: &str) -> Option<u32> {
    let n = if operand.starts_with(|c: char| c.is_ascii_digit()) {
        let n: i64 = operand.parse().ok().filter(|n| i32::try_from(*n).is_ok())?;
        n & if n >= 0xFF { 0xFF } else { 0x7F }
    } else {
        let upper = operand.to_ascii_uppercase();
        i64::from(str2sig(&upper).or_else(|| upper.strip_prefix("SIG").and_then(str2sig))?)
    };
    u32::try_from(n).ok().filter(|&n| n <= RTMAX)
}

/// gnulib's `str2sig` for Linux.
fn str2sig(name: &str) -> Option<u32> {
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        return name.parse::<u32>().ok().filter(|&n| n <= RTMAX);
    }
    if let Some(&(_, n)) = SIGNALS.iter().find(|(s, _)| *s == name) {
        return Some(n);
    }
    let span = i64::from(RTMAX - RTMIN);
    if let Some(rest) = name.strip_prefix("RTMIN") {
        let n = strtol_all(rest)?;
        return (0..=span).contains(&n).then(|| RTMIN + n as u32);
    }
    if let Some(rest) = name.strip_prefix("RTMAX") {
        let n = strtol_all(rest)?;
        return (-span..=0).contains(&n).then(|| RTMAX - (-n) as u32);
    }
    None
}

/// C's `strtol` that must use all of `text`; empty text is 0.
fn strtol_all(text: &str) -> Option<i64> {
    let t = text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    if t.is_empty() && text.is_empty() {
        return Some(0);
    }
    t.strip_prefix('+').unwrap_or(t).parse().ok()
}

/// gnulib's `sig2str` (a number when it has no name), as `--verbose` shows a
/// signal.
fn signal_name(n: u32) -> String {
    if n == 0 {
        return "0".to_string();
    }
    if let Some(&(name, _)) = SIGNALS.iter().find(|&&(_, m)| m == n) {
        return name.to_string();
    }
    if (RTMIN..=RTMAX).contains(&n) {
        return if n <= (RTMIN + RTMAX) / 2 {
            if n == RTMIN { "RTMIN".to_string() } else { format!("RTMIN+{}", n - RTMIN) }
        } else if n == RTMAX {
            "RTMAX".to_string()
        } else {
            format!("RTMAX-{}", RTMAX - n)
        };
    }
    n.to_string()
}

/// `args` as one bash command line that runs them as they are.
fn command_line(args: &[String]) -> String {
    let words: Vec<String> = args.iter().map(|a| format!("'{}'", a.replace('\'', "'\\''"))).collect();
    words.join(" ")
}

/// The `timeout` builtin.
pub struct Timeout {
    args: Vec<CommandArg>,
}

impl ParseArgs for Timeout {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - run a command with a time limit\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

impl<SE: ShellExtensions> Builtin<SE> for Timeout {
    type Error = brush_core::Error;

    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        // The command's own words keep the shell's stand-ins for bytes that
        // are not UTF-8; only `timeout`'s options are read as text.
        let raw: Vec<String> = self.args.iter().map(ToString::to_string).collect();
        let plan = match parse(&raw) {
            Parsed::Run(plan) => plan,
            Parsed::Help => {
                let _ = context.stdout().write_all(USAGE.as_bytes());
                return Ok(ExecutionResult::new(0));
            }
            Parsed::Version => {
                let _ = writeln!(context.stdout(), "timeout (lajush) {}", env!("CARGO_PKG_VERSION"));
                return Ok(ExecutionResult::new(0));
            }
            Parsed::Usage(message) => {
                let mut err = context.stderr();
                if let Some(message) = message {
                    let _ = writeln!(err, "timeout: {}", brush_core::rawbytes::into_lossy(message));
                }
                let _ = writeln!(err, "Try 'timeout --help' for more information.");
                return Ok(ExecutionResult::new(FAILED));
            }
        };
        if let Err((status, why)) = findable(context.shell, &plan.command[0]) {
            let _ = writeln!(
                context.stderr(),
                "timeout: failed to run command {}: {why}",
                gnu_quote(brush_core::rawbytes::into_lossy(plan.command[0].clone()).as_bytes())
            );
            return Ok(ExecutionResult::new(status));
        }
        Ok(ExecutionResult::new(run(context, &plan).await))
    }
}

/// A job name unique to this process and call.
fn job_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("Local\\lajush-timeout-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Runs the command in a new lajush process and watches it; returns `timeout`'s status.
/// @param context: the running command. @param plan: the command and its limits.
async fn run<SE: ShellExtensions>(context: ExecutionContext<'_, SE>, plan: &Plan) -> u8 {
    let mut stderr = context.stderr();
    let fail = |stderr: &mut dyn Write, what: String| {
        let _ = writeln!(stderr, "timeout: {what}");
        FAILED
    };
    let Ok(exe) = crate::self_exe::path() else {
        return fail(&mut stderr, "cannot find lajush's own executable".to_string());
    };
    let name = job_name();
    let job = match Job::named(&name) {
        Ok(job) => std::sync::Arc::new(job),
        Err(e) => return fail(&mut stderr, format!("cannot make a job: {e}")),
    };
    crate::background::timed(&job);
    // args[0] is dropped by the external-command path.
    let args = [String::new(), SUBCOMMAND.to_string(), name.clone(), command_line(&plan.command)].map(CommandArg::String);
    let mut cmd = commands::SimpleCommand::new(
        commands::ShellForCommand::ParentShell(context.shell),
        context.params,
        exe.to_string_lossy().into_owned(),
        args,
    );
    cmd.use_functions = false;
    let mut child = match cmd.execute().await {
        Ok(ExecutionSpawnResult::StartedProcess(child)) => child,
        Ok(other) => return exit_status(other.wait().await.ok().map(ExecutionResult::from)),
        Err(e) => return fail(&mut stderr, format!("cannot start lajush: {e}")),
    };
    let pid = child.pid().and_then(|p| u32::try_from(p).ok());
    #[cfg(unix)]
    if let Some(pid) = pid {
        let _ = job.adopt(pid);
    }
    let command = gnu_quote(brush_core::rawbytes::into_lossy(plan.command[0].clone()).as_bytes());
    let waiting = child.wait();
    tokio::pin!(waiting);
    let mut timed_out = false;
    let mut ended_by = None;
    let mut preserve = plan.preserve_status;
    let mut deadline = plan.duration;
    let mut signal = plan.signal;
    let mut kill_after = plan.kill_after;
    let result = loop {
        let expired = async {
            match deadline {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            result = &mut waiting => break result,
            () = expired => {}
        }
        timed_out = true;
        if plan.verbose {
            let _ = writeln!(stderr, "timeout: sending signal {} to command {command}", signal_name(signal));
        }
        #[cfg(windows)]
        if !NOT_ENDING.contains(&signal) {
            // The process first, so it starts nothing more; then its job.
            if let Some(pid) = pid {
                let _ = terminate_process(pid, 128 + signal);
            }
            if !plan.foreground {
                let _ = job.terminate(128 + signal);
            }
            ended_by = Some(signal);
        }
        // Unix sends the signal itself, as GNU does: the command may catch it,
        // and its status says how it ended. Only `KILL` is reported as such.
        // The job first: it finds the tree below the command while the
        // command still holds it together (ended first, its children would
        // move to init, out of reach).
        #[cfg(unix)]
        {
            if !plan.foreground {
                job.signal(signal);
            }
            if let Some(pid) = pid {
                let _ = crate::job::send_signal(pid, signal);
            }
            if signal == KILL {
                ended_by = Some(KILL);
            }
        }
        // Once ended, only the reaping is left; else `-k` sends KILL later.
        deadline = if ended_by.is_some() { None } else { kill_after.take() };
        signal = KILL;
    };
    let status = match result {
        Ok(ProcessWaitResult::Completed(result)) => exit_status(Some(result)),
        Ok(ProcessWaitResult::Stopped(_)) | Err(_) => exit_status(None),
    };
    let status = match ended_by {
        Some(sig) => {
            preserve |= sig == KILL;
            u8::try_from(128 + sig).unwrap_or(u8::MAX)
        }
        None => status,
    };
    if timed_out && !preserve { TIMED_OUT } else { status }
}

fn exit_status(result: Option<ExecutionResult>) -> u8 {
    result.map_or(FAILED, |r| r.exit_code.into())
}

/// `lajush timeout-run <job> <command line>`: joins the job, then runs the
/// command line; returns its status.
pub fn run_in_job(job: &str, command: &str) -> u8 {
    if let Err(e) = crate::job::join_named(job) {
        eprintln!("timeout: cannot join the command's job: {e}");
        return FAILED;
    }
    crate::engine::run(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    fn secs(s: f64) -> Option<Duration> {
        Some(Duration::from_secs_f64(s))
    }

    #[test]
    fn durations_read_as_gnu_reads_them() {
        assert_eq!(duration("1"), Ok(secs(1.0)));
        assert_eq!(duration("0.5m"), Ok(secs(30.0)));
        assert_eq!(duration("1h"), Ok(secs(3600.0)));
        assert_eq!(duration("2d"), Ok(secs(172_800.0)));
        assert_eq!(duration(" .5s"), Ok(secs(0.5)));
        assert_eq!(duration("1e1"), Ok(secs(10.0)));
        assert_eq!(duration("0x10"), Ok(secs(16.0)));
        assert_eq!(duration("0x1p-3"), Ok(secs(0.125)));
        assert_eq!(duration("0"), Ok(None));
        assert_eq!(duration("-0"), Ok(None));
        assert_eq!(duration("inf"), Ok(None));
        assert_eq!(duration("INFINITY"), Ok(None));
        assert_eq!(duration("1e-12"), Ok(Some(Duration::from_nanos(1))));
        for bad in ["", "x", "1x", "1ss", "1 ", "-1", "nan", ".", "e5", "1m1"] {
            assert_eq!(duration(bad), Err(format!("invalid time interval {}", gnu_quote(bad.as_bytes()))), "{bad:?}");
        }
    }

    #[test]
    fn signals_read_as_gnu_reads_them() {
        for (text, n) in [
            ("9", 9),
            ("KILL", 9),
            ("kill", 9),
            ("SigKill", 9),
            ("SIG9", 9),
            ("EXIT", 0),
            ("0", 0),
            ("300", 44),
            ("137", 9),
            ("IOT", 6),
            ("RTMIN", 34),
            ("RTMIN+2", 36),
            ("RTMIN3", 37),
            ("RTMAX", 64),
            ("RTMAX-1", 63),
        ] {
            assert_eq!(signal(text), Some(n), "{text}");
        }
        for bad in ["FOO", "65", "200", "", "1x", "-1", " 9", "RTMIN+31", "RTMAX1", "SIGFOO"] {
            assert_eq!(signal(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn signal_names_are_gnu_s() {
        for (n, name) in [(0, "0"), (6, "ABRT"), (9, "KILL"), (15, "TERM"), (17, "CHLD"), (29, "POLL")] {
            assert_eq!(signal_name(n), name);
        }
        for (n, name) in [(34, "RTMIN"), (35, "RTMIN+1"), (49, "RTMIN+15"), (50, "RTMAX-14"), (64, "RTMAX")] {
            assert_eq!(signal_name(n), name);
        }
    }

    #[test]
    fn options_end_at_the_duration() {
        let Parsed::Run(plan) = parse(&args(&["-v", "-s", "HUP", "--kill-after=1", "5", "ls", "-l", "--", "x"])) else {
            panic!("not a run");
        };
        assert_eq!(plan.signal, 1);
        assert!(plan.verbose);
        assert_eq!(plan.kill_after, secs(1.0));
        assert_eq!(plan.duration, secs(5.0));
        assert_eq!(plan.command, args(&["ls", "-l", "--", "x"]));
        assert_eq!(parse(&args(&["1"])), Parsed::Usage(None));
        assert_eq!(parse(&args(&[])), Parsed::Usage(None));
        assert_eq!(parse(&args(&["-x", "1", "a"])), Parsed::Usage(Some("invalid option -- 'x'".into())));
        assert_eq!(parse(&args(&["-s", "FOO", "1", "a"])), Parsed::Usage(Some("'FOO': invalid signal".into())));
        assert_eq!(parse(&args(&["--help", "-x"])), Parsed::Help);
    }

    #[test]
    fn the_subcommand_is_the_cli_s() {
        assert!(crate::SUBCOMMANDS.contains(&SUBCOMMAND));
    }

    #[test]
    fn the_command_line_keeps_every_word() {
        assert_eq!(command_line(&args(&["echo", "a b", "it's", ""])), "'echo' 'a b' 'it'\\''s' ''");
    }
}
