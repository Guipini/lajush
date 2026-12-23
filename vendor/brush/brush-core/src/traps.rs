//! Facilities for configuring trap handlers.

use std::str::FromStr;
use std::sync::Arc;
use std::{collections::HashMap, fmt::Display};

use itertools::Itertools as _;

use crate::{error, options::RuntimeOptions, signals::Signals, sys};

/// Type of signal that can be trapped in the shell.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TrapSignal {
    /// A system signal.
    Signal(sys::signal::Signal),
    /// The `DEBUG` trap.
    Debug,
    /// The `ERR` trap.
    Err,
    /// The `EXIT` trap.
    Exit,
    /// The `RETURN` trp.
    Return,
}

#[cfg(feature = "serde")]
impl serde::Serialize for TrapSignal {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for TrapSignal {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::try_from(s.as_str()).map_err(serde::de::Error::custom)
    }
}

impl Display for TrapSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TrapSignal {
    /// Returns all possible values of [`TrapSignal`].
    pub fn iterator() -> impl Iterator<Item = Self> {
        const SIGNALS: &[TrapSignal] = &[
            TrapSignal::Debug,
            TrapSignal::Err,
            TrapSignal::Exit,
            TrapSignal::Return,
        ];

        let iter = itertools::chain!(
            SIGNALS.iter().copied(),
            sys::signal::Signal::iterator().map(TrapSignal::Signal)
        );

        iter
    }

    /// Returns the number bash orders the signal by where it lists traps: that of a system
    /// signal, 0 for `EXIT`, and those above every signal for the others.
    pub(crate) const fn number(self) -> i32 {
        match self {
            Self::Exit => 0,
            Self::Signal(signal) => signal as i32,
            Self::Debug => 65,
            Self::Err => 66,
            Self::Return => 67,
        }
    }

    /// Returns whether functions and subshells run the shell's handler for the signal: that
    /// for `ERR` with `set -E`, those for `DEBUG` and `RETURN` with `set -T`.
    const fn is_inherited(self, options: &RuntimeOptions) -> bool {
        match self {
            Self::Err => options.shell_functions_inherit_err_trap,
            Self::Debug | Self::Return => options.shell_functions_inherit_debug_and_return_traps,
            Self::Exit | Self::Signal(_) => false,
        }
    }

    /// Converts [`TrapSignal`] into its corresponding signal name as a [`&'static str`](str)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Signal(s) => s.as_str(),
            Self::Debug => "DEBUG",
            Self::Err => "ERR",
            Self::Exit => "EXIT",
            Self::Return => "RETURN",
        }
    }
}

/// Formats [`Iterator<Item = TrapSignal>`](TrapSignal)  to the provided writer, as bash's `kill -l`
/// lists the system's signals: five in a line, with their numbers.
///
/// # Arguments
///
/// * `f` - Any type that implements [`std::io::Write`].
/// * `it` - An iterator over the signals that will be formatted into the `f`.
pub fn format_signals(
    mut f: impl std::io::Write,
    it: impl Iterator<Item = TrapSignal>,
) -> Result<(), error::Error> {
    let signals: Vec<_> = it
        .filter_map(|s| i32::try_from(s).ok().map(|n| (n, s)))
        .filter(|(number, _)| *number > 0)
        .sorted_by_key(|(number, _)| *number)
        .collect();
    for (index, (number, signal)) in signals.iter().enumerate() {
        let ends_line = index % 5 == 4 || index + 1 == signals.len();
        let end = if ends_line { '\n' } else { '\t' };
        write!(f, "{number:>2}) {signal}{end}")?;
    }
    Ok(())
}

// implement s.parse::<TrapSignal>()
impl FromStr for TrapSignal {
    type Err = error::Error;
    fn from_str(s: &str) -> Result<Self, <Self as FromStr>::Err> {
        if let Ok(n) = s.parse::<i32>() {
            Self::try_from(n)
        } else {
            Self::try_from(s)
        }
    }
}

// from a signal number
impl TryFrom<i32> for TrapSignal {
    type Error = error::Error;
    fn try_from(value: i32) -> Result<Self, Self::Error> {
        // NOTE: DEBUG and ERR are real-time signals, defined based on NSIG or SIGRTMAX (is not
        // available on bsd-like systems),
        // and don't have persistent numbers across platforms, so we skip them here.
        Ok(match value {
            0 => Self::Exit,
            value => Self::Signal(
                sys::signal::Signal::try_from(value)
                    .map_err(|_| error::ErrorKind::InvalidSignal(value.to_string()))?,
            ),
        })
    }
}

// from a signal name
impl TryFrom<&str> for TrapSignal {
    type Error = error::Error;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        #[allow(unused_mut, reason = "only mutated on some platforms")]
        let mut s = value.to_ascii_uppercase();

        Ok(match s.as_str() {
            "DEBUG" => Self::Debug,
            "ERR" => Self::Err,
            "EXIT" => Self::Exit,
            "RETURN" => Self::Return,
            _ => {
                // Bash compatibility:
                // support for signal names without the `SIG` prefix, for example `HUP` -> `SIGHUP`
                if !s.starts_with("SIG") {
                    s.insert_str(0, "SIG");
                }
                sys::signal::Signal::from_str(s.as_str())
                    .map(TrapSignal::Signal)
                    .map_err(|_| error::ErrorKind::InvalidSignal(value.into()))?
            }
        })
    }
}

/// Error type used when failing to convert a `TrapSignal` to a number.
#[derive(Debug, Clone, Copy)]
pub struct TrapSignalNumberError;

impl TryFrom<TrapSignal> for i32 {
    type Error = TrapSignalNumberError;
    fn try_from(value: TrapSignal) -> Result<Self, Self::Error> {
        Ok(match value {
            TrapSignal::Signal(s) => s as Self,
            TrapSignal::Exit => 0,
            _ => return Err(TrapSignalNumberError),
        })
    }
}

/// The signals a background job ignores, unless job control is on.
const INTERRUPTS: [TrapSignal; 2] = [
    TrapSignal::Signal(sys::signal::Signal::SIGINT),
    TrapSignal::Signal(sys::signal::Signal::SIGQUIT),
];

/// A handler for a trap signal.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TrapHandler {
    /// The source text of the command to invoke; none ignores the signal.
    pub command: String,
    /// Source information for where the trap handler was defined.
    pub source_info: crate::SourceInfo,
    /// Whether it's the parent shell's. A subshell lists such a handler, but doesn't run it.
    listed_only: bool,
    /// Whether it's there because the shell is a background job, which ignores `INT` and
    /// `QUIT`; what the job runs in turn doesn't.
    for_job: bool,
    /// Whether the signal was ignored when the shell started: it stays so, whatever `trap` says.
    is_fixed: bool,
}

/// Configuration for trap handlers in the shell.
#[derive(Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TrapHandlerConfig {
    /// Registered handlers for traps; maps signal type to command.
    handlers: HashMap<TrapSignal, TrapHandler>,
    /// The signals sent to the shell, which are told what it handles.
    #[cfg_attr(feature = "serde", serde(skip))]
    signals: Arc<Signals>,
}

impl TrapHandlerConfig {
    /// Returns the configuration a subshell starts with. It has the ignored signals, and the
    /// `ERR`, or `DEBUG` and `RETURN` handlers if they're inherited. As in bash, it lists
    /// its parent's other handlers until it sets a trap of its own, but doesn't run them.
    ///
    /// # Arguments
    ///
    /// * `options` - The shell's options.
    pub(crate) fn for_subshell(&self, options: &RuntimeOptions) -> Self {
        let subshell = Self {
            handlers: self
                .handlers
                .iter()
                .filter(|(_, handler)| !handler.for_job)
                .map(|(signal, handler)| {
                    let mut handler = handler.clone();
                    handler.listed_only |=
                        !handler.command.is_empty() && !signal.is_inherited(options);
                    (*signal, handler)
                })
                .collect(),
            signals: self.signals.for_subshell(),
        };
        for (signal, handler) in &subshell.handlers {
            if !handler.listed_only {
                subshell
                    .signals
                    .set_handler(*signal, Some(&handler.command));
            }
        }
        subshell
    }

    /// Returns the configuration of a main shell with the same handlers.
    pub(crate) fn for_main_shell(&self) -> Self {
        let shell = Self {
            handlers: self.handlers.clone(),
            signals: Arc::default(),
        };
        for (signal, handler) in &shell.handlers {
            shell.signals.set_handler(*signal, Some(&handler.command));
        }
        shell
    }

    /// Returns the signals sent to the shell.
    pub const fn signals(&self) -> &Arc<Signals> {
        &self.signals
    }

    /// Returns whether there's no handler at all.
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    /// Iterates over the handlers the shell lists, in bash's order; see
    /// [`Self::listed_handler`].
    pub fn iter_handlers(&self) -> impl Iterator<Item = (TrapSignal, &TrapHandler)> {
        self.handlers
            .iter()
            .filter(|(signal, handler)| !handler.for_job || **signal == INTERRUPTS[0])
            .map(|(signal, handler)| (*signal, handler))
            .sorted_by_key(|(signal, _)| signal.number())
    }

    /// Tries to find the handler the shell lists for the given signal: one it runs, or one
    /// its parent has.
    ///
    /// # Arguments
    ///
    /// * `signal_type` - The type of signal to get the handler for.
    pub fn listed_handler(&self, signal_type: TrapSignal) -> Option<&TrapHandler> {
        self.handlers.get(&signal_type)
    }

    /// Tries to find the handler the shell runs for the given signal.
    ///
    /// # Arguments
    ///
    /// * `signal_type` - The type of signal to get the handler for.
    pub fn get_handler(&self, signal_type: TrapSignal) -> Option<&TrapHandler> {
        self.listed_handler(signal_type)
            .filter(|handler| !handler.listed_only)
    }

    /// Returns whether the shell runs a handler for the given signal, or ignores it.
    pub fn handles(&self, signal_type: TrapSignal) -> bool {
        self.get_handler(signal_type).is_some()
    }

    /// Has the shell, a background job, ignore `INT` and `QUIT` until it sets a trap for them.
    pub(crate) fn ignore_interrupts(&mut self) {
        for signal in INTERRUPTS {
            if !self.handles(signal) {
                let handler = TrapHandler {
                    for_job: true,
                    ..TrapHandler::default()
                };
                self.signals.set_handler(signal, Some(&handler.command));
                self.handlers.insert(signal, handler);
            }
        }
    }

    /// Has the shell ignore signals for good, as those that its process was started to ignore. The
    /// programs it starts ignore them too.
    ///
    /// # Arguments
    ///
    /// * `signals` - The signals' numbers. What isn't a signal's is passed over.
    pub fn ignore_for_good(&mut self, signals: impl IntoIterator<Item = i32>) {
        for signal in signals {
            let Ok(signal) = TrapSignal::try_from(signal) else {
                continue;
            };
            let handler = TrapHandler {
                is_fixed: true,
                ..TrapHandler::default()
            };
            self.signals.set_handler(signal, Some(&handler.command));
            self.handlers.insert(signal, handler);
        }
    }

    /// Returns whether a signal is ignored for good; see [`Self::ignore_for_good`].
    fn is_fixed(&self, signal: TrapSignal) -> bool {
        self.handlers
            .get(&signal)
            .is_some_and(|handler| handler.is_fixed)
    }

    /// Undoes [`Self::ignore_interrupts`] for `INT`, as bash does for a job that calls a function
    /// or builtin.
    pub(crate) fn heed_interrupts(&mut self) {
        const INT: TrapSignal = TrapSignal::Signal(sys::signal::Signal::SIGINT);
        if self.handlers.get(&INT).is_some_and(|h| h.for_job) {
            self.handlers.remove(&INT);
            self.signals.set_handler(INT, None);
        }
    }

    /// Returns the numbers of the system signals the shell ignores, as the programs it
    /// starts do.
    ///
    /// # Arguments
    ///
    /// * `is_job` - Whether the program is what a background job consists of, and ignores the
    ///   signals that the job does as one.
    pub fn ignored_signals(&self, is_job: bool) -> Vec<i32> {
        self.handlers
            .iter()
            .filter(|(_, handler)| handler.command.is_empty() && (is_job || !handler.for_job))
            .filter_map(|(signal, _)| match signal {
                TrapSignal::Signal(signal) => Some(*signal as i32),
                _ => None,
            })
            .collect()
    }

    /// Registers a handler for a trap signal.
    ///
    /// # Arguments
    ///
    /// * `signal_type` - The type of signal to register a handler for.
    /// * `command` - The command to execute when the signal is trapped.
    /// * `source_info` - The source info for where the trap handler was defined.
    pub fn register_handler(
        &mut self,
        signal_type: TrapSignal,
        command: String,
        source_info: crate::SourceInfo,
    ) {
        self.forget_parents();
        if self.is_fixed(signal_type) {
            return;
        }
        self.signals.set_handler(signal_type, Some(&command));
        let _ = self.handlers.insert(
            signal_type,
            TrapHandler {
                command,
                source_info,
                listed_only: false,
                for_job: false,
                is_fixed: false,
            },
        );
    }

    /// Removes handlers for a trap signal.
    ///
    /// # Arguments
    ///
    /// * `signal_type` - The type of signal to remove handlers for.
    pub fn remove_handlers(&mut self, signal_type: TrapSignal) {
        self.forget_parents();
        if self.is_fixed(signal_type) {
            return;
        }
        self.handlers.remove(&signal_type);
        self.signals.set_handler(signal_type, None);
    }

    /// Lists the parent shell's handlers no longer, now that this one changes a trap.
    fn forget_parents(&mut self) {
        self.handlers.retain(|_, handler| !handler.listed_only);
    }

    /// Takes away, for as long as a function or sourced script runs, the handlers it doesn't
    /// inherit; [`Self::restore`] puts them back.
    ///
    /// # Arguments
    ///
    /// * `signals` - The handlers to consider.
    /// * `options` - The shell's options.
    pub(crate) fn suspend(
        &mut self,
        signals: &[TrapSignal],
        options: &RuntimeOptions,
    ) -> Vec<(TrapSignal, TrapHandler)> {
        if self.handlers.is_empty() {
            return vec![];
        }
        let mut suspended = vec![];
        for signal in signals {
            if self.handles(*signal)
                && !signal.is_inherited(options)
                && let Some(handler) = self.handlers.remove(signal)
            {
                suspended.push((*signal, handler));
            }
        }
        suspended
    }

    /// Puts back handlers that were taken away, unless others have been set meanwhile.
    ///
    /// # Arguments
    ///
    /// * `suspended` - The handlers, from [`Self::suspend`].
    pub(crate) fn restore(&mut self, suspended: Vec<(TrapSignal, TrapHandler)>) {
        for (signal, handler) in suspended {
            self.handlers.entry(signal).or_insert(handler);
        }
    }
}
