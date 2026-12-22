//! Where the results of `rg` come together: several threads search, and what they find is written in the order of the files.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::mem::take;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use termcolor::{Ansi, ColorSpec, WriteColor};

/// So much is put together before it is written, unless [`SOON`] is over.
const PIECE: usize = 1 << 15;
/// How long results wait for more.
const SOON: Duration = Duration::from_millis(20);
/// A thread with this much from one file waits for the file's turn.
const LARGE: usize = 1 << 22;
/// Threads wait while the results of files whose turn has not come take up this much.
const HELD: usize = 1 << 26;

/// What came of one file.
#[derive(Default)]
pub(super) struct Sheet {
    pub(super) bytes: Vec<u8>,
    pub(super) message: Option<String>,
}

struct State {
    out: Box<dyn Write + Send>,
    err: Box<dyn Write + Send>,
    pending: Vec<u8>,
    written: Instant,
    /// The number of the file whose turn it is, and what waits for a later one.
    turn: usize,
    ready: BTreeMap<usize, Sheet>,
    held: usize,
    /// Whether anything was printed, and whether that was of the file whose turn it is.
    printed: bool,
    begun: bool,
    over: bool,
    failed: Option<io::Error>,
}

/// See the module.
pub(super) struct Desk {
    state: Mutex<State>,
    moved: Condvar,
    /// What stands between the results of two files.
    between: Option<Vec<u8>>,
    at_once: bool,
}

impl Desk {
    /// @param out: where results go. @param err: where messages go. @param between: what stands between the results of two files.
    /// @param at_once: whether nothing waits for more.
    pub(super) fn new(out: impl Write + Send + 'static, err: impl Write + Send + 'static, between: Option<Vec<u8>>, at_once: bool) -> Self {
        let state = State {
            out: Box::new(out),
            err: Box::new(err),
            pending: Vec::new(),
            written: Instant::now(),
            turn: 0,
            ready: BTreeMap::new(),
            held: 0,
            printed: false,
            begun: false,
            over: false,
            failed: None,
        };
        Self { state: Mutex::new(state), moved: Condvar::new(), between, at_once }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether nobody wants more results.
    pub(super) fn is_over(&self) -> bool {
        self.state().over
    }

    /// Lets every thread stop.
    pub(super) fn end(&self) {
        self.state().over = true;
        self.moved.notify_all();
    }

    /// Waits until there is room for the results of one more file. @param number: that of the file.
    pub(super) fn wait_for_room(&self, number: usize) {
        let mut state = self.state();
        while state.held > HELD && state.turn != number && !state.over {
            state = self.moved.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Writes the first part of a file's results, or waits for its turn if they are many. @param number: that of the file. @param bytes: the results so far.
    fn hand_in_part(&self, number: usize, bytes: &mut Vec<u8>) -> io::Result<()> {
        let mut state = self.state();
        while bytes.len() >= LARGE && state.turn != number && !state.over {
            state = self.moved.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        if state.over {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if state.turn == number {
            self.write(&mut state, bytes);
            bytes.clear();
        }
        Ok(())
    }

    /// Hands in what came of a file. @param number: that of the file. @param sheet: its results.
    pub(super) fn hand_in(&self, number: usize, sheet: Sheet) {
        let mut state = self.state();
        if state.turn != number {
            state.held += sheet.bytes.len();
            state.ready.insert(number, sheet);
            return;
        }
        let mut next = Some(sheet);
        while let Some(sheet) = next {
            self.write(&mut state, &sheet.bytes);
            if let Some(message) = sheet.message {
                self.flush(&mut state);
                let _ = writeln!(state.err, "rg: {message}");
            }
            state.turn += 1;
            state.begun = false;
            let turn = state.turn;
            next = state.ready.remove(&turn);
            state.held -= next.as_ref().map_or(0, |sheet| sheet.bytes.len());
        }
        self.moved.notify_all();
    }

    /// @param state: the desk's. @param bytes: results of the file whose turn it is.
    fn write(&self, state: &mut State, bytes: &[u8]) {
        if bytes.is_empty() || state.over {
            return;
        }
        if let Some(between) = &self.between
            && state.printed
            && !state.begun
        {
            state.pending.extend_from_slice(between);
            state.pending.push(b'\n');
        }
        (state.printed, state.begun) = (true, true);
        state.pending.extend_from_slice(bytes);
        if state.pending.len() >= PIECE || self.at_once || state.written.elapsed() >= SOON {
            self.flush(state);
        }
    }

    /// @param state: the desk's.
    fn flush(&self, state: &mut State) {
        let bytes = take(&mut state.pending);
        if !bytes.is_empty()
            && !state.over
            && let Err(e) = state.out.write_all(&bytes)
        {
            state.failed = Some(e);
            state.over = true;
        }
        state.pending = bytes;
        state.pending.clear();
        state.written = Instant::now();
    }

    /// Writes what is left. @returns why nothing more could be written, if so.
    pub(super) fn close(&self) -> Option<io::Error> {
        let mut state = self.state();
        self.flush(&mut state);
        state.failed.take()
    }
}

/// The results of the file a thread searches.
pub(super) struct Page<'a> {
    pub(super) desk: &'a Desk,
    pub(super) number: usize,
    pub(super) bytes: Vec<u8>,
    pub(super) color: bool,
}

impl Write for Page<'_> {
    /// @param buf: more results.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        if self.bytes.len() >= PIECE && self.bytes.len() / PIECE != (self.bytes.len() - buf.len()) / PIECE {
            self.desk.hand_in_part(self.number, &mut self.bytes)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl WriteColor for Page<'_> {
    fn supports_color(&self) -> bool {
        self.color
    }

    fn supports_hyperlinks(&self) -> bool {
        self.color
    }

    /// @param spec: the color.
    fn set_color(&mut self, spec: &ColorSpec) -> io::Result<()> {
        if self.color { Ansi::new(&mut self.bytes).set_color(spec) } else { Ok(()) }
    }

    /// @param link: where to.
    fn set_hyperlink(&mut self, link: &termcolor::HyperlinkSpec) -> io::Result<()> {
        if self.color { Ansi::new(&mut self.bytes).set_hyperlink(link) } else { Ok(()) }
    }

    fn reset(&mut self) -> io::Result<()> {
        if self.color { Ansi::new(&mut self.bytes).reset() } else { Ok(()) }
    }

    fn is_synchronous(&self) -> bool {
        false
    }
}
