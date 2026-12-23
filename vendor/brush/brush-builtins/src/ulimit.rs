use std::io::{self, Write};

use brush_core::{ExecutionResult, builtins, limits::Limit, scripts};
use nix::sys::resource::Resource;

use crate::numeric;

/// What a limit that `ulimit` knows is on.
#[derive(Clone, Copy)]
enum Subject {
    /// A resource of the system's.
    Resource(Resource),
    /// How much is written to a pipe in one piece. It can't be changed.
    Pipe,
}

/// A limit that `ulimit` knows.
struct Known {
    option: char,
    subject: Subject,
    description: &'static str,
    /// The unit it's given in, if it isn't a number of things.
    unit: Option<&'static str>,
    /// How many of the system's units that is.
    factor: Factor,
}

/// How many of the system's units one of `ulimit`'s is.
#[derive(Clone, Copy)]
enum Factor {
    Of(u64),
    /// 1024 bytes, or 512 in POSIX mode.
    Block,
}

/// The limits this platform has, in the order in which `ulimit -a` lists them.
#[rustfmt::skip]
const KNOWN: &[Known] = &[
    #[cfg(target_os = "linux")]
    known('R', Resource::RLIMIT_RTTIME, "real-time non-blocking time", Some("microseconds"), Factor::Of(1)),
    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    known('b', Resource::RLIMIT_SBSIZE, "socket buffer size", Some("bytes"), Factor::Of(1)),
    known('c', Resource::RLIMIT_CORE, "core file size", Some("blocks"), Factor::Block),
    known('d', Resource::RLIMIT_DATA, "data seg size", Some("kbytes"), Factor::Of(1024)),
    #[cfg(any(target_os = "linux", target_os = "android"))]
    known('e', Resource::RLIMIT_NICE, "scheduling priority", None, Factor::Of(1)),
    known('f', Resource::RLIMIT_FSIZE, "file size", Some("blocks"), Factor::Block),
    #[cfg(any(target_os = "linux", target_os = "android"))]
    known('i', Resource::RLIMIT_SIGPENDING, "pending signals", None, Factor::Of(1)),
    #[cfg(target_os = "freebsd")]
    known('k', Resource::RLIMIT_KQUEUES, "max kqueues", None, Factor::Of(1)),
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
    known('l', Resource::RLIMIT_MEMLOCK, "max locked memory", Some("kbytes"), Factor::Of(1024)),
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
    known('m', Resource::RLIMIT_RSS, "max memory size", Some("kbytes"), Factor::Of(1024)),
    known('n', Resource::RLIMIT_NOFILE, "open files", None, Factor::Of(1)),
    Known { option: 'p', subject: Subject::Pipe, description: "pipe size", unit: Some("512 bytes"), factor: Factor::Of(512) },
    #[cfg(any(target_os = "linux", target_os = "android"))]
    known('q', Resource::RLIMIT_MSGQUEUE, "POSIX message queues", Some("bytes"), Factor::Of(1)),
    #[cfg(any(target_os = "linux", target_os = "android"))]
    known('r', Resource::RLIMIT_RTPRIO, "real-time priority", None, Factor::Of(1)),
    known('s', Resource::RLIMIT_STACK, "stack size", Some("kbytes"), Factor::Of(1024)),
    known('t', Resource::RLIMIT_CPU, "cpu time", Some("seconds"), Factor::Of(1)),
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
    known('u', Resource::RLIMIT_NPROC, "max user processes", None, Factor::Of(1)),
    #[cfg(not(any(target_os = "netbsd", target_os = "openbsd")))]
    known('v', Resource::RLIMIT_AS, "virtual memory", Some("kbytes"), Factor::Of(1024)),
    #[cfg(any(target_os = "linux", target_os = "android"))]
    known('x', Resource::RLIMIT_LOCKS, "file locks", None, Factor::Of(1)),
    #[cfg(target_os = "freebsd")]
    known('P', Resource::RLIMIT_NPTS, "number of pseudoterminals", None, Factor::Of(1)),
];

const fn known(
    option: char,
    resource: Resource,
    description: &'static str,
    unit: Option<&'static str>,
    factor: Factor,
) -> Known {
    Known {
        option,
        subject: Subject::Resource(resource),
        description,
        unit,
        factor,
    }
}

/// Modify shell resource limits.
///
/// Provides control over the resources available to the processes the shell
/// creates, on systems that allow such control.
///
/// LIMIT is a number, or one of `soft`, `hard` and `unlimited`: the current
/// soft limit, the current hard limit, and no limit. Without one, the soft
/// limit is printed, or with -H the hard one. A new limit is set for both,
/// unless -H or -S is given. Without an option, -f is meant.
///
/// Values are in units of 1024 bytes, except for -t, which is in seconds; -p,
/// in units of 512 bytes; -R, in microseconds; -b, -q, in bytes; and -e, -i,
/// -k, -n, -r, -u, -x, -P, which are plain numbers. In POSIX mode, -c and -f
/// are in units of 512 bytes.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct ULimitCommand {
    /// use the `soft` resource limit
    #[arg(short = 'S')]
    is_soft: bool,
    /// use the `hard` resource limit
    #[arg(short = 'H')]
    is_hard: bool,
    /// all current limits are reported
    #[arg(short = 'a')]
    is_all: bool,
    /// the letters of the resources (b, c, d, e, f, i, k, l, m, n, p, q, r, s, t, u, v, x, P
    /// or R, as far as the system has them), each with its limit
    #[arg(skip)]
    asked: Vec<(char, Option<String>)>,
    /// the new limit
    #[arg(positional)]
    limit: Option<String>,
}

brush_winnow_args_adapter::impl_parse_args!(ULimitCommand, parse = parse);

/// Parses the arguments. A resource's option may have a value, in the same word or the next.
fn parse(invocation: builtins::Invocation<'_>) -> Result<ULimitCommand, builtins::UsageError> {
    let name = invocation.name().to_owned();
    let mut command = ULimitCommand {
        is_soft: false,
        is_hard: false,
        is_all: false,
        asked: vec![],
        limit: None,
    };
    let words = invocation.into_args().into_iter().map(String::from);
    let mut words = words.peekable();
    while let Some(word) = words.next() {
        let options = match word.strip_prefix('-') {
            Some("-") => {
                command.limit = words.next();
                break;
            }
            Some("-help") => return Err(help(&name)),
            Some(options) if !options.is_empty() => options,
            _ => {
                command.limit = Some(word);
                break;
            }
        };
        let mut options = options.chars();
        while let Some(option) = options.next() {
            match option {
                'S' => command.is_soft = true,
                'H' => command.is_hard = true,
                'a' => command.is_all = true,
                _ if KNOWN.iter().any(|known| known.option == option) => {
                    let rest = options.as_str();
                    let value = if rest.is_empty() {
                        words.next_if(|next| !next.starts_with('-') || next == "-")
                    } else {
                        Some(rest.to_owned())
                    };
                    command.asked.push((option, value));
                    break;
                }
                _ => return Err(invalid_option(&name, option)),
            }
        }
    }
    Ok(command)
}

/// The answer to `--help`.
fn help(name: &str) -> builtins::UsageError {
    let text = <ULimitCommand as builtins::ParseArgs>::content(
        name,
        builtins::ContentType::DetailedHelp,
        &builtins::ContentOptions::default(),
    );
    builtins::UsageError::help(text.unwrap_or_default())
}

/// The answer to an option there isn't.
fn invalid_option(name: &str, option: char) -> builtins::UsageError {
    let options: String = KNOWN.iter().map(|known| known.option).collect();
    builtins::UsageError::new(format!(
        "{name}: -{option}: invalid option\n{name}: usage: {name} [-SHa{options}] [limit]"
    ))
}

impl Known {
    /// How many of the system's units the limit is given in.
    const fn factor(&self, is_posix: bool) -> u64 {
        match self.factor {
            Factor::Of(factor) => factor,
            Factor::Block if is_posix => 512,
            Factor::Block => 1024,
        }
    }

    fn limit<SE: brush_core::ShellExtensions>(
        &self,
        shell: &brush_core::Shell<SE>,
    ) -> io::Result<Limit> {
        match self.subject {
            Subject::Resource(resource) => shell.limits().resource(resource as i32),
            Subject::Pipe => {
                let size = nix::unistd::pathconf("/", nix::unistd::PathconfVar::PIPE_BUF)?
                    .and_then(|bytes| u64::try_from(bytes).ok())
                    .unwrap_or(Limit::UNLIMITED);
                Ok(Limit {
                    soft: size,
                    hard: size,
                })
            }
        }
    }
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for ULimitCommand {
    type Error = brush_core::Error;

    async fn execute(
        mut self,
        mut context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        if self.is_all {
            for known in KNOWN {
                self.print(&context, known, true)?;
            }
            return Ok(ExecutionResult::success());
        }

        match self.asked.as_mut_slice() {
            [] => self.asked.push(('f', self.limit.take())),
            [(_, value @ None)] => *value = self.limit.take(),
            _ => {}
        }
        let has_several = self.asked.len() > 1;
        for (option, value) in &self.asked {
            let Some(known) = KNOWN.iter().find(|known| known.option == *option) else {
                continue;
            };
            let is_done = match value {
                Some(value) => self.set(&mut context, known, value)?,
                None => self.print(&context, known, has_several)?,
            };
            if !is_done {
                return Ok(ExecutionResult::general_error());
            }
        }
        Ok(ExecutionResult::success())
    }
}

impl ULimitCommand {
    /// Prints a limit, and returns whether there's one to print.
    fn print(
        &self,
        context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        known: &Known,
        is_labelled: bool,
    ) -> Result<bool, brush_core::Error> {
        let limit = match known.limit(context.shell) {
            Ok(limit) => limit,
            Err(error) => {
                let command = &context.command_name;
                let why = scripts::system_text(&error);
                writeln!(
                    context.stderr(),
                    "{command}: {}: cannot get limit: {why}",
                    known.description
                )?;
                return Ok(false);
            }
        };
        let limit = if self.is_hard && !self.is_soft {
            limit.hard
        } else {
            limit.soft
        };
        let limit = if limit == Limit::UNLIMITED {
            "unlimited".to_owned()
        } else {
            (limit / known.factor(context.shell.options().posix_mode)).to_string()
        };
        if is_labelled {
            let unit = match known.unit {
                Some(unit) => format!("({unit}, -{}) ", known.option),
                None => format!("(-{}) ", known.option),
            };
            writeln!(
                context.stdout(),
                "{:<20} {unit:>20}{limit}",
                known.description
            )?;
        } else {
            writeln!(context.stdout(), "{limit}")?;
        }
        Ok(true)
    }

    /// Sets a limit, and returns whether that was possible.
    fn set(
        &self,
        context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        known: &Known,
        value: &str,
    ) -> Result<bool, brush_core::Error> {
        let is_posix = context.shell.options().posix_mode;
        let changed = known.limit(context.shell).map(|mut limit| {
            let value = match value {
                "unlimited" => Limit::UNLIMITED,
                "soft" => limit.soft,
                "hard" => limit.hard,
                _ if value.bytes().all(|byte| byte.is_ascii_digit()) => {
                    let number = if value.is_empty() {
                        Some(0)
                    } else {
                        value.parse::<u64>().ok()
                    };
                    let scaled =
                        number.and_then(|number| number.checked_mul(known.factor(is_posix)));
                    return scaled
                        .ok_or("limit out of range")
                        .map(|value| self.changed(&mut limit, value));
                }
                _ => return Err(numeric::problem(value)),
            };
            Ok(self.changed(&mut limit, value))
        });
        let refused = match changed {
            Ok(Err(message)) => {
                let command = &context.command_name;
                writeln!(context.stderr(), "{command}: {value}: {message}")?;
                return Ok(false);
            }
            Ok(Ok(limit)) => match known.subject {
                Subject::Resource(resource) => context
                    .shell
                    .limits_mut()
                    .set_resource(resource as i32, limit),
                Subject::Pipe => Err(nix::errno::Errno::EINVAL.into()),
            },
            Err(error) => Err(error),
        };
        if let Err(error) = refused {
            let command = &context.command_name;
            let why = scripts::system_text(&error);
            writeln!(
                context.stderr(),
                "{command}: {}: cannot modify limit: {why}",
                known.description
            )?;
            return Ok(false);
        }
        Ok(true)
    }

    /// The limit with what the options ask for set to `value`.
    const fn changed(&self, limit: &mut Limit, value: u64) -> Limit {
        if self.is_soft || !self.is_hard {
            limit.soft = value;
        }
        if self.is_hard || !self.is_soft {
            limit.hard = value;
        }
        *limit
    }
}
