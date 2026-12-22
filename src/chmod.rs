//! `chmod` and `chown` for Windows, whose files have a read-only attribute but no Unix modes or owners.
//! The operands, `-R`, `-f` and the messages are GNU's; see `docs/file-tools.md`.

use std::io::Write;
use std::path::Path;

use crate::tool::{Io, tool, unknown_option};

tool!(Chmod, "chmod", "change file modes (read-only on Windows)", run_chmod);
tool!(Chown, "chown", "change file owners (nothing to change on Windows)", run_chown);

/// What a mode does to the owner's write permission.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Owner {
    Give,
    Take,
    Keep,
}

/// Reads `mode` as chmod does; `None` if it is not a mode.
/// @param mode: the mode operand.
fn mode_effect(mode: &str) -> Option<Owner> {
    if !mode.is_empty() && mode.len() <= 4 && mode.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        let bits = u32::from_str_radix(mode, 8).ok()?;
        return Some(if bits & 0o200 != 0 { Owner::Give } else { Owner::Take });
    }
    let mut effect = Owner::Keep;
    for clause in mode.split(',') {
        let who_end = clause.find(['+', '-', '=']).unwrap_or(clause.len());
        let (who, rest) = clause.split_at(who_end);
        if !who.chars().all(|c| "ugoa".contains(c)) || rest.is_empty() {
            return None;
        }
        let owner = who.is_empty() || who.contains(['u', 'a']);
        let mut rest = rest;
        while let Some(op) = rest.chars().next() {
            if !"+-=".contains(op) {
                return None;
            }
            let perms_end = rest[1..].find(['+', '-', '=']).map_or(rest.len(), |p| p + 1);
            let perms = &rest[1..perms_end];
            if !perms.chars().all(|c| "rwxXstugo".contains(c)) {
                return None;
            }
            if owner {
                let w = perms.contains('w');
                effect = match (op, w) {
                    ('+', true) | ('=', true) => Owner::Give,
                    ('-', true) | ('=', false) => Owner::Take,
                    _ => effect,
                };
            }
            rest = &rest[perms_end..];
        }
    }
    Some(effect)
}

/// Sets or clears the read-only attribute as `effect` says.
/// @param path: the file. @param effect: what the mode does to the owner's write bit.
fn set_writable(path: &Path, effect: Owner) -> std::io::Result<()> {
    if effect == Owner::Keep {
        return Ok(());
    }
    let mut perms = std::fs::metadata(path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(effect == Owner::Take);
    std::fs::set_permissions(path, perms)
}

/// `path` and, with `recursive`, everything under it, in order.
/// @param path: where to begin. @param recursive: whether to enter folders. @param f: called with each.
fn each(path: &Path, recursive: bool, f: &mut dyn FnMut(&Path) -> Result<(), ()>) -> Result<(), ()> {
    let mut result = f(path);
    if recursive && path.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(path).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        entries.sort();
        for entry in entries {
            if each(&entry, recursive, f).is_err() {
                result = Err(());
            }
        }
    }
    result
}

/// The options and operands of chmod/chown: (recursive, quiet, operands).
/// @param args: the command line.
fn split(args: &[&str]) -> Result<(bool, bool, Vec<String>), String> {
    let (mut recursive, mut quiet, mut operands, mut options) = (false, false, Vec::new(), true);
    for &a in args {
        match a {
            "--" if options => options = false,
            "-R" | "--recursive" if options => recursive = true,
            "-f" | "--silent" | "--quiet" if options => quiet = true,
            "-v" | "-c" | "--verbose" | "--changes" if options => {}
            _ if options && a.len() > 1 && a.strip_prefix('-').is_some_and(|m| m.chars().all(|c| "rwxXst".contains(c))) => {
                operands.push(a.to_owned());
            }
            _ if options && a.starts_with('-') && a.len() > 1 => return Err(unknown_option(a, "Rfvc")),
            _ => operands.push(a.to_owned()),
        }
    }
    Ok((recursive, quiet, operands))
}

/// Reports a usage error; returns its status.
/// @param io: the command's streams. @param tool: the name it runs by. @param message: what is wrong.
fn usage(io: &mut Io, tool: &str, message: &str) -> u8 {
    io.complain(tool, message);
    let _ = writeln!(io.err, "Try '{tool} --help' for more information.");
    1
}

/// Runs chmod or chown; returns the status.
/// @param io: the command's streams. @param args: the command line. @param tool: the name it runs by.
fn run(io: &mut Io, args: &[&str], tool: &str) -> u8 {
    let (recursive, quiet, operands) = match split(args) {
        Ok(s) => s,
        Err(message) => return usage(io, tool, &message),
    };
    let Some((first, files)) = operands.split_first() else {
        return usage(io, tool, "missing operand");
    };
    if files.is_empty() {
        return usage(io, tool, &format!("missing operand after '{first}'"));
    }
    let effect = if tool == "chmod" {
        match mode_effect(first) {
            Some(e) => e,
            None => return usage(io, tool, &format!("invalid mode: '{first}'")),
        }
    } else {
        Owner::Keep
    };
    let mut status = 0;
    for name in files {
        let path = io.path(name);
        if std::fs::symlink_metadata(&path).is_err() {
            if !quiet {
                io.complain(tool, &format!("cannot access '{name}': No such file or directory"));
            }
            status = 1;
            continue;
        }
        let mut errors = Vec::new();
        let done = each(&path, recursive, &mut |p| {
            // @param e: why it failed.
            let why = |e: std::io::Error| format!("changing permissions of '{}': {}", p.display(), crate::builtin_io::os_error_text(&e));
            set_writable(p, effect).map_err(|e| errors.push(why(e)))
        });
        if done.is_err() {
            status = 1;
            if !quiet {
                for e in errors {
                    io.complain(tool, &e);
                }
            }
        }
    }
    status
}

/// Runs `chmod`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run_chmod(io: &mut Io, args: &[&str]) -> u8 {
    run(io, args, "chmod")
}

/// Runs `chown`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run_chown(io: &mut Io, args: &[&str]) -> u8 {
    run(io, args, "chown")
}

#[cfg(test)]
mod tests {
    use super::{Owner, mode_effect};

    #[test]
    fn modes_read_as_chmod_reads_them() {
        for (mode, want) in [
            ("644", Owner::Give),
            ("444", Owner::Take),
            ("0755", Owner::Give),
            ("+x", Owner::Keep),
            ("a-w", Owner::Take),
            ("u+w", Owner::Give),
            ("go-w", Owner::Keep),
            ("u=rx", Owner::Take),
            ("u+x,g-w", Owner::Keep),
            ("-w", Owner::Take),
        ] {
            assert_eq!(mode_effect(mode), Some(want), "{mode}");
        }
        for bad in ["", "8", "z+x", "u", "u+q", "12345"] {
            assert_eq!(mode_effect(bad), None, "{bad}");
        }
    }
}
