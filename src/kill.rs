//! `kill`, as bash's: signals processes, process groups and jobs, and names signals. See `docs/file-tools.md`.

use std::io::{self, Write};

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ProcessLauncher;
use brush_core::signals::Signals;
use brush_core::traps::TrapSignal;

use crate::engine::{Extensions, Shell};

/// The signals' names, by number from 1.
const SIGNALS: &[&str] = &[
    "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2", "PIPE", "ALRM", "TERM", "STKFLT", "CHLD",
    "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG", "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
];
/// The first and the last real-time signal, which only Linux has, and how many are named after the first.
const REAL_TIME: [i32; 2] = [34, 64];
const NAMED_AFTER_FIRST: i32 = 15;

const SYNOPSIS: &str = "kill [-s sigspec | -n signum | -sigspec] pid | jobspec ... or kill -l [sigspec]";
const TERM: i32 = 15;
/// Signals that the system must act on itself, whatever the shell has a `trap` for: `KILL`, and `STOP`, `TSTP`, `TTIN` and `TTOU`.
const NOT_ENDING: [i32; 5] = [9, 19, 20, 21, 22];

/// The `kill` builtin.
pub struct Kill {
    args: Vec<CommandArg>,
}

impl ParseArgs for Kill {
    /// @param name: the command. @param content_type: what is asked for. @param _options: unused.
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - signal processes and jobs\n"),
            _ => String::new(),
        })
    }

    /// @param invocation: the command line.
    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

impl Builtin<Extensions> for Kill {
    type Error = brush_core::Error;

    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, Extensions>) -> Result<ExecutionResult, Self::Error> {
        let texts = crate::builtin_io::arg_texts(&self.args);
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let mut err = context.stderr();
        let (signal, targets) = match Asked::of(&texts) {
            Asked::Usage => {
                let _ = writeln!(err, "kill: usage: {SYNOPSIS}");
                return Ok(ExecutionResult::new(2));
            }
            Asked::Wrong(message) => {
                let _ = writeln!(err, "kill: {message}");
                return Ok(ExecutionResult::new(1));
            }
            Asked::List(specs) => {
                let mut out = context.stdout();
                let known = list(&specs, &mut out, &mut err);
                return Ok(ExecutionResult::new(u8::from(!known)));
            }
            Asked::Send(signal, targets) => (signal, targets),
        };
        let mut sent = false;
        for target in targets {
            match send(context.shell, target, signal) {
                Ok(()) => sent = true,
                Err(why) => {
                    let _ = writeln!(err, "kill: {why}");
                }
            }
        }
        Ok(ExecutionResult::new(u8::from(!sent)))
    }
}

/// What a command line asks for.
#[derive(Debug, PartialEq)]
enum Asked<'a> {
    Usage,
    /// Something is wrong: the message.
    Wrong(String),
    /// Names for these numbers and numbers for these names, or all of them.
    List(Vec<&'a str>),
    /// This signal, to these.
    Send(i32, Vec<&'a str>),
}

impl<'a> Asked<'a> {
    /// Reads a command line as bash does: only the first `-SIGNAL` is one, for `-9` may also name a process group.
    /// @param args: the arguments.
    fn of(args: &[&'a str]) -> Self {
        let mut rest = args;
        let mut spec = None;
        let mut listing = false;
        while let [first, after @ ..] = rest {
            let attached = first.strip_prefix("-s").filter(|v| v.starts_with(|c: char| c.is_ascii_alphabetic()));
            let attached = attached.or_else(|| first.strip_prefix("-n").filter(|v| v.starts_with(|c: char| c.is_ascii_digit())));
            match *first {
                "-l" | "-L" => listing = true,
                "-?" | "--help" => return Self::Usage,
                "-s" | "-n" => {
                    let [value, after @ ..] = after else { return Self::Wrong(format!("{first}: option requires an argument")) };
                    spec = Some(*value);
                    rest = after;
                    continue;
                }
                "--" => {
                    rest = after;
                    break;
                }
                _ if attached.is_some() => spec = attached,
                _ if spec.is_none() && first.starts_with('-') => spec = Some(&first[1..]),
                _ => break,
            }
            rest = after;
        }
        if listing {
            return Self::List(rest.to_vec());
        }
        let Some(signal) = spec.map_or(Some(TERM), number) else {
            return Self::Wrong(format!("{}: invalid signal specification", spec.unwrap_or_default()));
        };
        if rest.is_empty() { Self::Usage } else { Self::Send(signal, rest.to_vec()) }
    }
}

/// The number of a signal given as `9`, `KILL` or `SIGKILL`, in any case. @param spec: the signal.
pub(crate) fn number(spec: &str) -> Option<i32> {
    if spec.starts_with(|c: char| c.is_ascii_digit()) {
        return spec.parse().ok().filter(|&n| n == 0 || name(n).is_some());
    }
    let upper = spec.to_ascii_uppercase();
    let wanted = upper.strip_prefix("SIG").unwrap_or(&upper);
    if wanted == "EXIT" {
        return Some(0);
    }
    (1..=REAL_TIME[1]).find(|&n| name(n).is_some_and(|name| name == wanted))
}

/// The name of a signal, without `SIG`. @param signal: its number.
fn name(signal: i32) -> Option<String> {
    let [first, last] = REAL_TIME;
    if let Some(name) = usize::try_from(signal - 1).ok().and_then(|at| SIGNALS.get(at)) {
        return Some((*name).to_owned());
    }
    if cfg!(windows) || !(first..=last).contains(&signal) {
        return None;
    }
    Some(match (signal - first, last - signal) {
        (0, _) => "RTMIN".to_owned(),
        (_, 0) => "RTMAX".to_owned(),
        (after, _) if after <= NAMED_AFTER_FIRST => format!("RTMIN+{after}"),
        (_, before) => format!("RTMAX-{before}"),
    })
}

/// Lists all signals, or names some; returns whether it knew them all.
/// @param specs: numbers, statuses above 128 and names. @param out: gets the answers. @param err: gets what it does not know.
fn list(specs: &[&str], out: &mut impl Write, err: &mut impl Write) -> bool {
    if specs.is_empty() {
        let known: Vec<_> = (1..=REAL_TIME[1]).filter_map(|n| Some((n, name(n)?))).collect();
        let mut text = String::new();
        for (at, (n, name)) in known.iter().enumerate() {
            let ends_line = at % 5 == 4 || at + 1 == known.len();
            text.push_str(&format!("{n:>2}) SIG{name}{}", if ends_line { '\n' } else { '\t' }));
        }
        let _ = out.write_all(text.as_bytes());
    }
    let mut all = true;
    for spec in specs {
        let answer = match spec.parse::<i32>() {
            Ok(0) => Some("EXIT".to_owned()),
            Ok(n) => name(if n > 128 { n - 128 } else { n }),
            Err(_) => number(spec).map(|n| n.to_string()),
        };
        let _ = match answer {
            Some(answer) => writeln!(out, "{answer}"),
            None => {
                all = false;
                writeln!(err, "kill: {spec}: invalid signal specification")
            }
        };
    }
    all
}

/// Sends a signal; `Err` is why not. @param shell: the shell. @param target: a process, a group as `-ID`, or a job as `%N`.
/// @param signal: the signal; 0 only asks whether it could be sent.
fn send(shell: &mut Shell, target: &str, signal: i32) -> Result<(), String> {
    if target.starts_with('%') {
        let (place, work) = crate::jobs::target(shell, target)?;
        let done = if let Some(work) = work.as_ref().filter(|work| !(work.is_over() && work.is_new())) {
            work.signal(signal, deliver).is_ok()
        } else if work.is_some() {
            true
        } else {
            let job = &mut shell.jobs_mut().jobs[place];
            match TrapSignal::try_from(signal) {
                Ok(TrapSignal::Exit) => job.check_signalable().is_ok(),
                Ok(signal) => job.kill(signal).is_ok(),
                Err(_) => false,
            }
        };
        return if done { Ok(()) } else { Err(format!("{target}: no such job")) };
    }
    let digits = target.strip_prefix('-').unwrap_or(target);
    if digits.is_empty() {
        return Err(format!("`{target}': not a pid or valid job spec"));
    }
    let Ok(id) = target.parse::<i64>() else { return Err(format!("{target}: arguments must be process or job IDs")) };
    let done = if let Some(work) = crate::background::named(id) {
        work.signal(signal, deliver)
    } else if let Some(subshell) = crate::background::subshell(id) {
        tell(&subshell, signal);
        Ok(())
    } else if signal != 0 && is_this_shell(shell, id, signal) {
        if id != i64::from(std::process::id()) {
            crate::background::signal_all(shell.signals().root(), signal);
            shell.process_launcher().signal(signal);
        }
        tell(shell.signals().root(), signal);
        Ok(())
    } else {
        deliver(id, signal)
    };
    done.map_err(|e| match e.kind() {
        io::ErrorKind::InvalidInput => format!("{target}: arguments must be process or job IDs"),
        io::ErrorKind::PermissionDenied => format!("({id}) - Operation not permitted"),
        _ => format!("({id}) - No such process"),
    })
}

/// Whether a signal to a process or a group is for the shell itself, and not left to the system. This process does more than run the shell, unless `exec` may replace it: a signal ends the shell alone then, with the programs it started where its group is meant. Where the shell is the whole process, it is told of what it has a `trap` for, or had, of `INT` and `QUIT`, which do not always end it, and of `PIPE`, which this process ignores; the system does the rest.
/// @param shell: any subshell of it. @param id: a process, 0 for this group, or a group as a negative number. @param signal: the signal.
fn is_this_shell(shell: &Shell, id: i64, signal: i32) -> bool {
    let is_whole = shell.process_launcher().replaces_process();
    let own = i64::from(std::process::id());
    if is_whole {
        let root = shell.signals().root();
        let has_trap = TrapSignal::try_from(signal).is_ok_and(|signal| root.handles(signal));
        #[cfg(unix)]
        let has_trap = has_trap || crate::os_signals::takes(signal) || [libc::SIGPIPE, libc::SIGINT, libc::SIGQUIT].contains(&signal);
        return id == own && (has_trap || !NOT_ENDING.contains(&signal) && root.handles(TrapSignal::Exit));
    }
    #[cfg(unix)]
    // SAFETY: takes nothing.
    let group = -i64::from(unsafe { libc::getpgrp() });
    #[cfg(windows)]
    let group = -own;
    id == own || id == 0 || id == group || id == -own
}

/// Sends a signal to a shell of this process. @param signals: the shell's. @param signal: the signal.
fn tell(signals: &Signals, signal: i32) {
    if let Some(signal) = TrapSignal::try_from(signal).ok().filter(|_| signal != 0) {
        signals.send(signal);
    }
}

/// @param id: a process, or a group as a negative number. @param signal: the signal.
#[cfg(unix)]
pub(crate) fn deliver(id: i64, signal: i32) -> io::Result<()> {
    let id = libc::pid_t::try_from(id).map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: plain numbers.
    if unsafe { libc::kill(id, signal) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Ends a process with 128 plus the signal as its status, for Windows has no signals. @param id: the process. @param signal: the signal.
#[cfg(windows)]
pub(crate) fn deliver(id: i64, signal: i32) -> io::Result<()> {
    let pid = u32::try_from(id).map_err(|_| io::ErrorKind::NotFound)?;
    if !crate::job::process_alive(pid) {
        return Err(io::ErrorKind::NotFound.into());
    }
    if signal == 0 {
        return Ok(());
    }
    crate::job::terminate_process(pid, u32::try_from(128 + signal).unwrap_or(143))
}

#[cfg(test)]
mod tests {
    use super::{Asked, name, number};

    #[test]
    fn signals_by_number_and_name() {
        assert_eq!(["9", "KILL", "sigterm", "0", "exit"].map(number), [Some(9), Some(9), Some(15), Some(0), Some(0)]);
        assert_eq!(["NOPE", "SIG", "32", "65", ""].map(number), [None; 5]);
        assert!((1..=64).filter_map(name).all(|name| number(&name).is_some()));
    }

    #[test]
    fn only_the_first_option_is_a_signal() {
        assert_eq!(Asked::of(&["-9", "-12"]), Asked::Send(9, vec!["-12"]));
        assert_eq!(Asked::of(&["-s", "HUP", "--", "7", "8"]), Asked::Send(1, vec!["7", "8"]));
        assert_eq!(Asked::of(&["7"]), Asked::Send(15, vec!["7"]));
        assert_eq!(Asked::of(&["-l", "9"]), Asked::List(vec!["9"]));
    }
}
