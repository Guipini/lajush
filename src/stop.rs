//! Where a command that is busy inside lajush ends: a time limit, a cancelled call or `kill %1` cannot end a thread from outside, so a command
//! looks for itself, each time it reads or writes and every so often in a loop that does neither.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::io::{self, Read, Write};
use std::panic::resume_unwind;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, Registration, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::signals::Within;
use brush_core::{BuiltinError, ErrorKind, ExecutionExitCode, ExecutionResult};

use crate::background::Work;
use crate::engine::Extensions;
use crate::spawner::StopGate;

/// How many turns of a loop go by between two looks.
const TURNS: u32 = 1 << 10;

thread_local! {
    /// What this thread does.
    static HERE: RefCell<Here> = RefCell::default();
    static TURN: Cell<u32> = const { Cell::new(0) };
}

/// What a thread does: the job it is part of, the shell that can be stopped, and the shells whose command this is part of.
#[derive(Clone, Default)]
pub(crate) struct Here {
    pub(crate) work: Option<Arc<Work>>,
    pub(crate) gate: Option<Arc<StopGate>>,
    pub(crate) within: Within,
}

impl Here {
    /// What this thread does.
    pub(crate) fn now() -> Self {
        let mut here = HERE.with_borrow(Clone::clone);
        here.within.extend(Within::now());
        here
    }

    /// Makes this what the thread does, until the answer is dropped.
    pub(crate) fn enter(self) -> Before {
        Before(HERE.replace(self))
    }

    /// Runs a future as what this thread does, until it is over or told to stop; that ends it wherever it waits, before the end of a killed program wakes it into its next command.
    /// @param future: the work. @param drive: runs a future on a runtime. @returns nothing where it was told.
    pub(crate) fn run<T>(
        self,
        future: impl Future<Output = T>,
        drive: impl FnOnce(Pin<Box<dyn Future<Output = Option<T>> + '_>>) -> Option<T>,
    ) -> Option<T> {
        let Here { work, gate, within } = self.clone();
        let _before = self.enter();
        let stopped = async {
            match gate {
                Some(gate) => gate.wait().await,
                None => std::future::pending().await,
            }
        };
        let cut = async {
            match work {
                Some(work) => work.cut().await,
                None => std::future::pending().await,
            }
        };
        let whole = async {
            tokio::select! {
                biased;
                () = stopped => None,
                () = cut => None,
                () = within.told() => None,
                output = future => Some(output),
            }
        };
        caught(|| drive(Box::pin(whole))).flatten()
    }

    /// Whether the thread was told to stop; for a thread that cannot leave by [`check`].
    pub(crate) fn is_told(&self) -> bool {
        self.gate.as_ref().is_some_and(|gate| gate.is_stopped()) || self.is_ended()
    }

    /// Whether a signal ended the job, or a shell this is part of.
    pub(crate) fn is_ended(&self) -> bool {
        self.work.as_ref().is_some_and(|work| work.is_cut()) || self.within.is_told()
    }
}

/// What a thread did before [`Here::enter`].
pub(crate) struct Before(Here);

impl Drop for Before {
    fn drop(&mut self) {
        HERE.set(std::mem::take(&mut self.0));
    }
}

/// What a thread unwinds with that was told to stop: no error, and nothing to report.
struct Told;

/// Leaves the command if it was told to stop. Does nothing while it is already leaving, for that would end the process.
pub(crate) fn check() {
    if (HERE.with_borrow(Here::is_told) || brush_core::signals::is_told_to_stop()) && !std::thread::panicking() {
        resume_unwind(Box::new(Told));
    }
}

/// [`check`] for each turn of a short loop: looks every [`TURNS`] of them.
#[inline]
pub(crate) fn turn() {
    let turn = TURN.get().wrapping_add(1);
    TURN.set(turn);
    if turn.is_multiple_of(TURNS) {
        check();
    }
}

/// Runs work that [`check`] may leave. @param work: the work. @returns nothing where it did.
pub(crate) fn caught<T>(work: impl FnOnce() -> T) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
        Ok(done) => Some(done),
        Err(told) if told.is::<Told>() => None,
        Err(panic) => resume_unwind(panic),
    }
}

/// A file that [`check`]s whenever it is read or written, and at its end: a pipe also ends because its writer was told to stop, and what was read is not whole then.
pub(crate) struct Watched<T>(pub(crate) T);

impl<T: Read> Read for Watched<T> {
    /// @param buf: gets the bytes.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        check();
        let read = self.0.read(buf);
        if matches!(read, Ok(0)) {
            check();
        }
        read
    }

    /// @param buf: gets the bytes, read straight into it.
    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        const STEP: usize = 1 << 20;
        let before = buf.len();
        loop {
            check();
            if (&mut self.0).take(STEP as u64).read_to_end(buf)? < STEP {
                check();
                return Ok(buf.len() - before);
            }
        }
    }
}

impl<T: Write> Write for Watched<T> {
    /// Writes nothing for a command that is leaving. @param buf: the bytes.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        check();
        if std::thread::panicking() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// All of a file, as [`std::fs::read`] has it. @param path: the file.
pub(crate) fn read(path: &Path) -> io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let size = file.metadata().map_or(0, |m| m.len());
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(usize::try_from(size).unwrap_or(0))?;
    Watched(file).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The name of a file that is not whole yet: it goes with a command that leaves before then.
pub(crate) struct Unfinished(pub(crate) PathBuf);

impl std::ops::Deref for Unfinished {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// The shell engine's own commands that loops are made of. It has no place to look in the loop itself.
const LOOPED: [&str; 9] = [":", "true", "false", "test", "[", "echo", "printf", "read", "let"];
static ENGINE_S: OnceLock<Vec<(&'static str, Registration<Extensions>)>> = OnceLock::new();

/// Puts a [`check`] before each of [`LOOPED`]. @param builtins: the shell's commands.
pub(crate) fn watch(builtins: &mut brush_core::builtins::Registry<Extensions>) {
    let engine_s = ENGINE_S.get_or_init(|| LOOPED.iter().filter_map(|name| Some((*name, builtins.get(name)?.clone()))).collect());
    for (name, own) in engine_s {
        let watched = Registration::of::<Looped>();
        builtins.register(*name, if own.is_special() { watched.special() } else { watched });
    }
}

/// The engine's command of a name. @param name: one of [`LOOPED`].
fn engine_s(name: &str) -> Result<&'static Registration<Extensions>, ErrorKind> {
    let known = ENGINE_S.get().into_iter().flatten().find(|(known, _)| *known == name);
    known.map(|(_, own)| own).ok_or_else(|| ErrorKind::CommandNotFound(name.to_owned()))
}

/// One of [`LOOPED`].
struct Looped {
    name: String,
    args: Vec<CommandArg>,
}

impl ParseArgs for Looped {
    /// @param name: the command. @param content_type: what is asked for. @param options: how.
    fn content(name: &str, content_type: ContentType, options: &ContentOptions) -> Result<String, brush_core::Error> {
        engine_s(name)?.content(name, content_type, options)
    }

    /// @param invocation: the command line.
    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let name = invocation.name().to_owned();
        let args = std::iter::once(CommandArg::String(name.clone())).chain(invocation.into_args()).collect();
        Ok(Self { name, args })
    }
}

impl Builtin<Extensions> for Looped {
    type Error = Own;

    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, Extensions>) -> Result<ExecutionResult, Self::Error> {
        check();
        engine_s(&self.name).map_err(|e| Own(e.into()))?.execute(context, self.args).await.map_err(Own)
    }
}

/// An error of the engine's command, without the command's name, which the shell puts before it.
#[derive(Debug)]
struct Own(brush_core::Error);

impl Own {
    fn inner(&self) -> &dyn BuiltinError {
        match self.0.kind() {
            ErrorKind::BuiltinError(inner, _) => &**inner,
            _ => &self.0,
        }
    }
}

impl fmt::Display for Own {
    /// @param f: where to.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.inner(), f)
    }
}

impl std::error::Error for Own {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.inner().source()
    }
}

impl From<&Own> for ExecutionExitCode {
    /// @param e: the error.
    fn from(e: &Own) -> Self {
        e.inner().as_exit_code()
    }
}

impl BuiltinError for Own {
    fn as_io_error(&self) -> Option<&io::Error> {
        self.inner().as_io_error()
    }
}
