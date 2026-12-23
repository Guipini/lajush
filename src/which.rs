//! `which`: shows where each command comes from. A program found on `PATH`
//! is printed as `type -P` prints it; a command lajush runs in-process with
//! no program on `PATH` prints `NAME: shell built-in command` (as zsh's
//! `which` does), so `which grep && …` holds wherever `grep` works. `-a`
//! prints every match. A name found nowhere gives GNU which's message and
//! status 1.

use std::io::Write;

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::sys::fs::shell_path;

use crate::builtin_io::BROKEN_PIPE_STATUS;

/// The `which` builtin.
pub struct Which {
    args: Vec<CommandArg>,
}

impl ParseArgs for Which {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - show where commands come from\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

impl<SE: ShellExtensions> Builtin<SE> for Which {
    type Error = brush_core::Error;

    /// Runs `which`.
    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let args = crate::builtin_io::arg_texts(&self.args);
        let mut all = false;
        let mut names = Vec::new();
        for a in &args {
            match a.as_str() {
                "-a" | "--all" => all = true,
                "--skip-alias" | "--skip-functions" | "--skip-dot" | "--skip-tilde" | "--read-alias" | "--read-functions" => {}
                s if s.starts_with('-') && s.len() > 1 => {
                    if let Some(program) = crate::system::program(&context) {
                        return crate::system::run(context, program, self.args).await;
                    }
                    let _ = writeln!(context.stderr(), "which: invalid option -- '{}'", s.trim_start_matches('-'));
                    return Ok(ExecutionResult::new(2));
                }
                s => names.push(s.to_owned()),
            }
        }
        if names.is_empty() {
            let _ = writeln!(context.stderr(), "Usage: which [-a] COMMAND...");
            return Ok(ExecutionResult::new(1));
        }
        let mut out = context.stdout();
        let mut status = 0;
        for name in names {
            let mut found: Vec<String> = if name.contains(['/', '\\']) {
                let path = context.shell.absolute_path(&name);
                if path.is_file() { vec![shell_path(path).display().to_string()] } else { Vec::new() }
            } else {
                let paths = context.shell.find_executables_in_path(&name).map(|p| shell_path(p).display().to_string());
                if all { paths.collect() } else { paths.take(1).collect() }
            };
            let builtin = !name.contains(['/', '\\']) && context.shell.builtins().get(&name).is_some_and(|r| r.is_enabled());
            if builtin && (found.is_empty() || all) {
                found.insert(0, format!("{name}: shell built-in command"));
            }
            if found.is_empty() {
                let path = context.shell.env_str("PATH").map(|p| p.to_string()).unwrap_or_default();
                let _ = writeln!(context.stderr(), "which: no {name} in ({path})");
                status = 1;
                continue;
            }
            for line in found {
                if let Err(e) = writeln!(out, "{line}") {
                    let code = if e.kind() == std::io::ErrorKind::BrokenPipe { BROKEN_PIPE_STATUS } else { 1 };
                    return Ok(ExecutionResult::new(code));
                }
            }
        }
        Ok(ExecutionResult::new(status))
    }
}
