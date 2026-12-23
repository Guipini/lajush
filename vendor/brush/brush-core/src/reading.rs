//! Input that's read no further than it's asked for: whatever runs next may want the rest.

use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{openfiles::OpenFile, signals::Signals, sys};

/// How much of a file is read at once.
const BLOCK: usize = 4096;

/// How long to wait for input before looking around: whether a signal came, and whether whoever
/// runs the command has given it up.
const PATIENCE: Duration = Duration::from_millis(20);

/// What comes next in some input.
pub enum Next {
    /// A byte.
    Byte(u8),
    /// The end.
    End,
    /// Nothing came in time.
    TimedOut,
    /// A signal came that the shell hasn't acted on yet. Reading can go on after that.
    Signal,
}

/// Where the bytes come from.
enum Source {
    /// A file: what's read of it too much is given back by setting its position back.
    File(Arc<std::fs::File>),
    /// A pipe, a socket or a terminal, with how many bytes are known to be there.
    Waiting(usize),
    /// Anything else, which has its bytes at once or says that it hasn't.
    Ready,
}

/// Input that's read a byte at a time.
pub struct Input {
    file: OpenFile,
    source: Source,
    signals: Arc<Signals>,
    deadline: Option<Instant>,
    /// What has been read of the source and not been asked for yet.
    ahead: Vec<u8>,
    /// Where in `ahead` the next byte is.
    next: usize,
    /// How many bytes were read since anything else had a chance to run.
    busy: usize,
    takes_all: bool,
}

impl Input {
    /// Returns the input a file holds.
    ///
    /// # Arguments
    ///
    /// * `file` - The file.
    /// * `signals` - The signals of the shell that reads.
    /// * `timeout` - How long to wait for all of the input, if not for ever.
    pub fn new(file: OpenFile, signals: Arc<Signals>, timeout: Option<Duration>) -> Self {
        let source = match &file {
            OpenFile::File(inner) if is_seekable(inner) => Source::File(Arc::clone(inner)),
            file if sys::poll::may_wait(file) => Source::Waiting(0),
            _ => Source::Ready,
        };
        Self {
            file,
            source,
            signals,
            // A deadline too far off to represent is no deadline at all.
            deadline: timeout.and_then(|timeout| Instant::now().checked_add(timeout)),
            ahead: vec![],
            next: 0,
            busy: 0,
            takes_all: false,
        }
    }

    /// Has the input read in larger pieces, for whoever asks for all of it.
    #[must_use]
    pub const fn taking_all(mut self) -> Self {
        self.takes_all = true;
        self
    }

    /// Returns whether there's something to read at once, be it the end.
    pub fn is_ready(&self) -> bool {
        sys::poll::poll_for_input(&self.file, Duration::ZERO).unwrap_or(false)
    }

    /// Returns what comes next, once it has come.
    pub async fn next(&mut self) -> std::io::Result<Next> {
        loop {
            if let Some(byte) = self.ahead.get(self.next) {
                self.next += 1;
                return Ok(Next::Byte(*byte));
            }

            // Others get their turn now and then, and whoever runs this can end it there.
            if self.busy >= BLOCK {
                self.busy = 0;
                tokio::task::yield_now().await;
            }
            if self.signals.has_pending() {
                return Ok(Next::Signal);
            }
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Ok(Next::TimedOut);
            }

            let size = match &mut self.source {
                Source::File(_) => BLOCK,
                Source::Ready => 1,
                Source::Waiting(ready) => {
                    if *ready == 0 {
                        *ready = sys::poll::bytes_ready(&self.file);
                    }
                    if *ready == 0 {
                        let left = self.deadline.map_or(PATIENCE, |deadline| {
                            deadline.saturating_duration_since(Instant::now())
                        });
                        if !sys::poll::poll_for_input(&self.file, left.min(PATIENCE))? {
                            tokio::task::yield_now().await;
                            continue;
                        }
                        // It has more now, or has ended.
                        *ready = sys::poll::bytes_ready(&self.file).max(1);
                    }
                    let size = if self.takes_all {
                        (*ready).min(BLOCK)
                    } else {
                        1
                    };
                    *ready -= size;
                    size
                }
            };

            self.next = 0;
            self.ahead.resize(size, 0);
            let read = self.file.read(&mut self.ahead);
            self.ahead.truncate(*read.as_ref().unwrap_or(&0));
            match read {
                Ok(0) => return Ok(Next::End),
                Ok(count) => self.busy += count,
                Err(err) if err.kind() == ErrorKind::Interrupted => (),
                // There's nothing yet, but there may be: let whoever writes it run.
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    tokio::task::yield_now().await;
                }
                Err(err) => return Err(err),
            }
        }
    }
}

impl Drop for Input {
    /// Gives back what was read of a file and not asked for.
    fn drop(&mut self) {
        let left = i64::try_from(self.ahead.len() - self.next).unwrap_or(0);
        if left > 0
            && let Source::File(file) = &self.source
        {
            let _ = file.as_ref().seek(SeekFrom::Current(-left));
        }
    }
}

/// Returns whether the position of a file can be set.
fn is_seekable(file: &std::fs::File) -> bool {
    let mut file = file;
    file.metadata().is_ok_and(|metadata| metadata.is_file()) && file.stream_position().is_ok()
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
mod tests {
    use std::io::Write as _;

    use super::*;

    /// The bytes that come before anything else does.
    async fn bytes(input: &mut Input, most: usize) -> std::io::Result<Vec<u8>> {
        let mut bytes = vec![];
        while bytes.len() < most
            && let Next::Byte(byte) = input.next().await?
        {
            bytes.push(byte);
        }
        Ok(bytes)
    }

    #[tokio::test]
    async fn a_file_is_left_where_the_reading_ended() -> std::io::Result<()> {
        let mut file = tempfile::tempfile()?;
        file.write_all(b"one\ntwo\nthree\n")?;
        file.rewind()?;

        let mut input = Input::new(file.try_clone()?.into(), Arc::default(), None);
        assert_eq!(bytes(&mut input, 4).await?, b"one\n");
        drop(input);

        let mut rest = String::new();
        file.read_to_string(&mut rest)?;
        assert_eq!(rest, "two\nthree\n");
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn no_more_of_a_pipe_is_taken_than_asked_for() -> std::io::Result<()> {
        let (reader, mut writer) = std::io::pipe()?;
        writer.write_all(b"abcdef")?;
        drop(writer);

        let mut rest = reader.try_clone()?;
        let mut input = Input::new(reader.into(), Arc::default(), None);
        assert_eq!(bytes(&mut input, 2).await?, b"ab");
        drop(input);

        let mut text = String::new();
        rest.read_to_string(&mut text)?;
        assert_eq!(text, "cdef");
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn waiting_ends_in_time_and_for_a_signal() -> std::io::Result<()> {
        let (reader, writer) = std::io::pipe()?;
        let signals = Arc::<Signals>::default();
        let short = Some(Duration::from_millis(50));
        let mut input = Input::new(reader.try_clone()?.into(), Arc::clone(&signals), short);
        assert!(matches!(input.next().await?, Next::TimedOut));

        let mut input = Input::new(reader.into(), Arc::clone(&signals), None);
        signals.send(crate::traps::TrapSignal::Signal(
            sys::signal::Signal::SIGTERM,
        ));
        assert!(matches!(input.next().await?, Next::Signal));
        drop(writer);
        Ok(())
    }
}
