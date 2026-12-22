//! `pgrep`, `pkill`, `killall`: processes found by name, as procps and
//! psmisc find them. A Windows program's name is matched without its
//! `.exe`, ignoring case (`ping` finds `PING.EXE`); this process and its
//! parent are never listed. Windows has no signals: `pkill`/`killall` end
//! each process with status 128 + the signal (default TERM, 15), as `kill`.
//!
//! pgrep/pkill: `PATTERN` is an extended regular expression found anywhere
//! in the name (`-x`: the whole name); `-l` lists names too, `-c` counts,
//! `-d SEP` joins, `-n`/`-o` newest/oldest only (by process id), `-v`
//! inverts, `-i` is accepted, `-f` matches the program's full path,
//! `-P PPID` keeps children of a parent, `-SIGNAL`/`--signal` for pkill.
//! killall: each operand is a whole name; `-q` quiet, `-s`/`-SIGNAL`.
//! Status: 0 when something matched, 1 when nothing did, 2 for a bad
//! command line.

use std::io::Write;

use regex_automata::meta::Regex;

use crate::kill::number;
use crate::tool::{Io, tool, unknown_option};

tool!(Pgrep, "pgrep", "list processes by name", run_pgrep);
tool!(Pkill, "pkill", "end processes by name", run_pkill);
tool!(Killall, "killall", "end processes by exact name", run_killall);

#[derive(Default)]
struct Options {
    list_name: bool,
    count: bool,
    delimiter: Option<String>,
    newest: bool,
    oldest: bool,
    invert: bool,
    exact: bool,
    full: bool,
    quiet: bool,
    parents: Vec<u32>,
    signal: Option<i32>,
    patterns: Vec<String>,
}

/// The name a process is matched by: its program's name without `.exe`.
fn short_name(name: &str) -> &str {
    let cut = name.len().saturating_sub(4);
    match (name.get(..cut), name.get(cut..)) {
        (Some(stem), Some(end)) if !stem.is_empty() && end.eq_ignore_ascii_case(".exe") => stem,
        _ => name,
    }
}

/// Reads the options; `Err` says what is wrong with them.
/// @param args: the command line. @param killall: whether it is `killall`.
fn parse(args: &[&str], killall: bool) -> Result<Options, String> {
    let mut o = Options::default();
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        i += 1;
        let mut value = || -> Result<String, String> {
            i += 1;
            let missing = || format!("option requires an argument -- '{}'", a.trim_start_matches('-'));
            args.get(i - 1).map(|s| (*s).to_owned()).ok_or_else(missing)
        };
        match a {
            "-l" | "--list-name" if !killall => o.list_name = true,
            "-c" | "--count" if !killall => o.count = true,
            "-d" | "--delimiter" if !killall => o.delimiter = Some(value()?),
            "-n" | "--newest" if !killall => o.newest = true,
            "-o" | "--oldest" if !killall => o.oldest = true,
            "-v" | "--inverse" if !killall => o.invert = true,
            "-x" | "--exact" => o.exact = true,
            "-f" | "--full" if !killall => o.full = true,
            "-i" | "--ignore-case" => {}
            "-q" | "--quiet" if killall => o.quiet = true,
            "-P" | "--parent" if !killall => {
                for p in value()?.split(',') {
                    o.parents.push(p.parse().map_err(|_| format!("invalid process id: {p}"))?);
                }
            }
            "-s" | "--signal" => {
                let v = value()?;
                o.signal = Some(number(&v).ok_or_else(|| format!("unknown signal name {v}"))?);
            }
            "--" => {
                o.patterns.extend(args[i..].iter().map(|s| (*s).to_owned()));
                break;
            }
            _ if a.starts_with('-') && a.len() > 1 => match number(&a[1..]) {
                Some(n) if killall || a[1..].chars().next().is_some_and(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) => {
                    o.signal = Some(n);
                }
                _ => return Err(unknown_option(a, "")),
            },
            _ => o.patterns.push(a.to_owned()),
        }
    }
    if killall {
        o.exact = true;
    }
    Ok(o)
}

/// The processes `o` picks: (pid, name), by process id.
fn matching(o: &Options) -> Result<Vec<(u32, String)>, String> {
    let regex = if o.exact {
        None
    } else {
        let joined = o.patterns.join("|");
        let syntax = regex_automata::util::syntax::Config::new().case_insensitive(true);
        Some(Regex::builder().syntax(syntax).build(&joined).map_err(|e| format!("cannot compile regular expression '{joined}': {e}"))?)
    };
    let me = std::process::id();
    let all = crate::job::processes().map_err(|e| format!("cannot list processes: {e}"))?;
    let parent = all.iter().find(|p| p.pid == me).map(|p| p.parent);
    let mut found: Vec<(u32, String)> = all
        .into_iter()
        .filter(|p| p.pid != me && Some(p.pid) != parent && p.pid != 0)
        .filter(|p| o.parents.is_empty() || o.parents.contains(&p.parent))
        .filter(|p| {
            let name = short_name(&p.name);
            let subject = if o.full { p.image.as_deref().unwrap_or(&p.name) } else { name };
            let hit = match &regex {
                Some(r) => r.is_match(subject),
                None => o.patterns.iter().any(|want| name.eq_ignore_ascii_case(short_name(want))),
            };
            hit != o.invert
        })
        .map(|p| (p.pid, short_name(&p.name).to_owned()))
        .collect();
    found.sort_by_key(|(pid, _)| *pid);
    if o.newest {
        found = found.pop().into_iter().collect();
    } else if o.oldest {
        found.truncate(1);
    }
    Ok(found)
}

fn usage(io: &mut Io, tool: &str, message: &str) -> u8 {
    io.complain(tool, message);
    let operand = if tool == "killall" { "NAME..." } else { "PATTERN" };
    let _ = writeln!(io.err, "Usage: {tool} [options] {operand}");
    2
}

fn run_pgrep(io: &mut Io, args: &[&str]) -> u8 {
    run(io, args, "pgrep")
}

fn run_pkill(io: &mut Io, args: &[&str]) -> u8 {
    run(io, args, "pkill")
}

fn run_killall(io: &mut Io, args: &[&str]) -> u8 {
    run(io, args, "killall")
}

/// Lists processes or signals them; returns the status. @param io: what is written to. @param args: the arguments. @param tool: which command it is.
fn run(io: &mut Io, args: &[&str], tool: &str) -> u8 {
    let killall = tool == "killall";
    let o = match parse(args, killall) {
        Ok(o) => o,
        Err(message) => return usage(io, tool, &message),
    };
    if o.patterns.is_empty() && o.parents.is_empty() {
        return usage(io, tool, if killall { "no process name given" } else { "no matching criteria specified" });
    }
    if !killall && o.patterns.len() > 1 {
        return usage(io, tool, "only one pattern can be provided");
    }
    let found = match matching(&o) {
        Ok(f) => f,
        Err(message) => {
            io.complain(tool, &message);
            return 2;
        }
    };
    if tool == "pgrep" {
        let sep = o.delimiter.clone().unwrap_or_else(|| "\n".to_owned());
        let text = if o.count {
            format!("{}\n", found.len())
        } else if found.is_empty() {
            String::new()
        } else {
            let item = |(pid, name): &(u32, String)| if o.list_name { format!("{pid} {name}") } else { pid.to_string() };
            let items: Vec<String> = found.iter().map(item).collect();
            format!("{}\n", items.join(&sep))
        };
        let _ = io.out.write_all(text.as_bytes());
        return u8::from(found.is_empty());
    }
    let signal = o.signal.unwrap_or(15);
    let code = u32::try_from(128 + signal).unwrap_or(143);
    let mut ended = 0;
    for (pid, name) in &found {
        let done = if signal == 0 { Ok(()) } else { crate::job::terminate_process(*pid, code) };
        match done {
            Ok(()) => ended += 1,
            Err(e) => io.complain(tool, &format!("killing pid {pid} ({name}) failed: {}", crate::builtin_io::os_error_text(&e))),
        }
    }
    if killall && found.is_empty() && !o.quiet {
        for name in &o.patterns {
            let _ = writeln!(io.err, "{name}: no process found");
        }
    }
    if o.count {
        let _ = writeln!(io.out, "{ended}");
    }
    u8::from(ended == 0)
}

#[cfg(test)]
mod tests {
    use super::{parse, short_name};

    #[test]
    fn names_lose_their_exe() {
        assert_eq!((short_name("PING.EXE"), short_name("cmd.exe"), short_name("sh")), ("PING", "cmd", "sh"));
        assert_eq!((short_name("日本語"), short_name(".exe"), short_name("é.exe")), ("日本語", ".exe", "é"));
    }

    #[test]
    fn signals_and_options() {
        let o = parse(&["-KILL", "-x", "ping"], false).unwrap();
        assert_eq!((o.signal, o.exact, o.patterns), (Some(9), true, vec!["ping".to_owned()]));
        let o = parse(&["-9", "-q", "a", "b"], true).unwrap();
        assert_eq!((o.signal, o.quiet, o.exact, o.patterns.len()), (Some(9), true, true, 2));
        assert!(parse(&["-z"], false).is_err());
    }
}
