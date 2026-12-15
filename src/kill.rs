//! `kill`: ends Windows processes by id, as bash's `kill` ends Unix ones.
//! Windows has no signals: any signal but 0 ends the process (exit status
//! 128 plus the signal's number, as a shell reports a process a signal
//! ended); signal 0 only asks whether it runs. `-l` lists the signal names,
//! and `-l N` names one.

use std::io::Write;

use crate::tool::{Io, tool};

tool!(Kill, "kill", "end processes", run);

/// The signal names bash lists, by number.
const SIGNALS: &[&str] = &[
    "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2", "PIPE", "ALRM", "TERM", "STKFLT", "CHLD",
    "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG", "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
];

/// The number of a signal given as `9`, `KILL` or `SIGKILL` (any case).
pub(crate) fn signal_number(text: &str) -> Option<usize> {
    if let Ok(n) = text.parse::<usize>() {
        return (n <= SIGNALS.len()).then_some(n);
    }
    let upper = text.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);
    SIGNALS.iter().position(|s| *s == name).map(|i| i + 1)
}

fn usage(io: &mut Io) -> u8 {
    let _ = writeln!(io.err, "kill: usage: kill [-s sigspec | -n signum | -sigspec] pid ... or kill -l [sigspec]");
    2
}

fn run(io: &mut Io, args: &[&str]) -> u8 {
    let mut signal = 15;
    let mut i = 0;
    if args.first() == Some(&"-l") || args.first() == Some(&"-L") {
        if args.len() == 1 {
            let mut text = String::new();
            for (n, name) in SIGNALS.iter().enumerate() {
                text.push_str(&format!("{:>2}) SIG{name:<10}", n + 1));
                text.push(if (n + 1) % 5 == 0 { '\n' } else { '\t' });
            }
            if !text.ends_with('\n') {
                text.push('\n');
            }
            let _ = io.out.write_all(text.as_bytes());
            return 0;
        }
        let mut status = 0;
        for a in &args[1..] {
            match a.parse::<usize>() {
                // `kill -l 137` names the signal that ended a process with status 137.
                Ok(n) => match SIGNALS.get(if n > 128 { n - 129 } else { n.wrapping_sub(1) }) {
                    Some(name) => {
                        let _ = writeln!(io.out, "{name}");
                    }
                    None => {
                        io.complain("kill", &format!("{a}: invalid signal specification"));
                        status = 1;
                    }
                },
                Err(_) => match signal_number(a) {
                    Some(n) => {
                        let _ = writeln!(io.out, "{n}");
                    }
                    None => {
                        io.complain("kill", &format!("{a}: invalid signal specification"));
                        status = 1;
                    }
                },
            }
        }
        return status;
    }
    while i < args.len() {
        let a = args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a == "-s" || a == "-n" {
            let Some(spec) = args.get(i + 1) else { return usage(io) };
            match signal_number(spec) {
                Some(n) => signal = n,
                None => {
                    io.complain("kill", &format!("{spec}: invalid signal specification"));
                    return 1;
                }
            }
            i += 2;
            continue;
        }
        match a.strip_prefix('-') {
            Some(spec) if !spec.is_empty() => match signal_number(spec) {
                Some(n) => {
                    signal = n;
                    i += 1;
                }
                None => {
                    io.complain("kill", &format!("{spec}: invalid signal specification"));
                    return 1;
                }
            },
            _ => break,
        }
    }
    let targets = &args[i..];
    if targets.is_empty() {
        return usage(io);
    }
    let mut status = 0;
    for target in targets {
        if target.starts_with('%') {
            io.complain("kill", &format!("{target}: no such job"));
            status = 1;
            continue;
        }
        let Ok(pid) = target.parse::<u32>() else {
            io.complain("kill", &format!("{target}: arguments must be process or job IDs"));
            status = 1;
            continue;
        };
        if !crate::job::process_alive(pid) {
            io.complain("kill", &format!("({pid}) - No such process"));
            status = 1;
            continue;
        }
        if signal == 0 {
            continue;
        }
        // In a single-process `lajush run` (#26 C2) the shell is this
        // process: ending it here would end lajush with no status
        // mapping, no flushed output and no tree cleanup. Unwind to the
        // execution boundary instead, which reports the worker-died
        // status (137) the worker's parent reported for the same kill.
        if crate::single_process::note_self_kill(pid) {
            std::panic::panic_any(crate::single_process::SelfKill);
        }
        let code = u32::try_from(128 + signal).unwrap_or(143);
        if let Err(e) = crate::job::terminate_process(pid, code) {
            let reason =
                if e.kind() == std::io::ErrorKind::PermissionDenied { "Operation not permitted".to_owned() } else { e.to_string() };
            io.complain("kill", &format!("({pid}) - {reason}"));
            status = 1;
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::signal_number;

    #[test]
    fn signals_by_number_and_name() {
        assert_eq!(signal_number("9"), Some(9));
        assert_eq!(signal_number("KILL"), Some(9));
        assert_eq!(signal_number("sigterm"), Some(15));
        assert_eq!(signal_number("0"), Some(0));
        assert_eq!(signal_number("NOPE"), None);
    }
}
