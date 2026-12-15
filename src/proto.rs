//! Messages between the CLI and a worker (`run_batch`, fallback `run`), carried in
//! [`crate::frame`] frames.
//!
//! The encoding is binary so output bytes pass through untouched: one tag
//! byte, then fixed little-endian fields, then the variable part.

/// Server to worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Run `command` in a fresh shell, in `cwd` when given.
    Run { id: u64, cwd: Option<String>, command: String },
}

/// Worker to server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    /// The worker has built its shell and waits for requests.
    Ready,
    /// Bytes the command wrote to standard output.
    Stdout { id: u64, bytes: Vec<u8> },
    /// Bytes the command wrote to standard error.
    Stderr { id: u64, bytes: Vec<u8> },
    /// The command ended. `pipes_closed` is false when something it
    /// started still held its output open after the drain wait; output
    /// for `id` may then still follow. `background` counts the in-process
    /// tasks still running in the worker when the command ended: background
    /// jobs of this or an earlier request, including ones started inside a
    /// subshell. It is a snapshot; a job that was just finishing may be
    /// counted. Processes started outside the shell's jobs are not counted.
    Done { id: u64, exit: u8, pipes_closed: bool, background: u32 },
}

/// Bytes in front of a chunk's output: tag and id.
pub const CHUNK_HEADER: usize = 1 + 8;

/// The most output bytes one chunk may carry under `frame_limit`.
pub fn chunk_capacity(frame_limit: u32) -> usize {
    (frame_limit as usize).saturating_sub(CHUNK_HEADER)
}

/// A message that could not be decoded.
#[derive(Debug, PartialEq, Eq)]
pub struct DecodeError(pub &'static str);

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bad message: {}", self.0)
    }
}

impl std::error::Error for DecodeError {}

impl Request {
    /// An empty `cwd` is sent as no `cwd`.
    pub fn encode(&self) -> Vec<u8> {
        let Self::Run { id, cwd, command } = self;
        let cwd = cwd.as_deref().unwrap_or("");
        let mut out = Vec::with_capacity(1 + 8 + 4 + cwd.len() + command.len());
        out.push(b'R');
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&(cwd.len() as u32).to_le_bytes());
        out.extend_from_slice(cwd.as_bytes());
        out.extend_from_slice(command.as_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut c = Cursor(bytes);
        match c.byte()? {
            b'R' => {
                let id = c.u64()?;
                let cwd_len = c.u32()? as usize;
                let cwd = c.text(cwd_len)?;
                let command = c.text(c.0.len())?;
                Ok(Self::Run { id, cwd: (!cwd.is_empty()).then_some(cwd), command })
            }
            _ => Err(DecodeError("unknown request tag")),
        }
    }
}

impl Reply {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Ready => vec![b'Y'],
            Self::Stdout { id, bytes } | Self::Stderr { id, bytes } => {
                let tag = if matches!(self, Self::Stdout { .. }) { b'O' } else { b'E' };
                let mut out = Vec::with_capacity(CHUNK_HEADER + bytes.len());
                out.push(tag);
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(bytes);
                out
            }
            Self::Done { id, exit, pipes_closed, background } => {
                let mut out = vec![b'D'];
                out.extend_from_slice(&id.to_le_bytes());
                out.push(*exit);
                out.push(u8::from(*pipes_closed));
                out.extend_from_slice(&background.to_le_bytes());
                out
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut c = Cursor(bytes);
        let reply = match c.byte()? {
            b'Y' => Self::Ready,
            b'O' => Self::Stdout { id: c.u64()?, bytes: c.rest() },
            b'E' => Self::Stderr { id: c.u64()?, bytes: c.rest() },
            b'D' => {
                let id = c.u64()?;
                let exit = c.byte()?;
                let pipes_closed = match c.byte()? {
                    0 => false,
                    1 => true,
                    _ => return Err(DecodeError("bad pipes_closed flag")),
                };
                Self::Done { id, exit, pipes_closed, background: c.u32()? }
            }
            _ => return Err(DecodeError("unknown reply tag")),
        };
        if c.0.is_empty() { Ok(reply) } else { Err(DecodeError("trailing bytes")) }
    }
}

/// Reads fields off the front of a message.
struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], DecodeError> {
        if self.0.len() < n {
            return Err(DecodeError("message too short"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8 bytes")))
    }

    fn text(&mut self, n: usize) -> Result<String, DecodeError> {
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| DecodeError("text is not UTF-8"))
    }

    fn rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.0).to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MIN_FRAME_LIMIT;

    #[test]
    fn requests_round_trip() {
        for r in [
            Request::Run { id: 0, cwd: None, command: String::new() },
            Request::Run { id: u64::MAX, cwd: Some("D:\\tmp ü".into()), command: "echo 'é' | cat\n".into() },
        ] {
            assert_eq!(Request::decode(&r.encode()), Ok(r));
        }
    }

    #[test]
    fn replies_round_trip() {
        for r in [
            Reply::Ready,
            Reply::Stdout { id: 7, bytes: vec![0, 0xff, b'\n'] },
            Reply::Stderr { id: 8, bytes: Vec::new() },
            Reply::Done { id: 9, exit: 255, pipes_closed: true, background: 0 },
            Reply::Done { id: 10, exit: 0, pipes_closed: false, background: u32::MAX },
        ] {
            assert_eq!(Reply::decode(&r.encode()), Ok(r));
        }
    }

    #[test]
    fn a_full_chunk_fits_the_smallest_frame() {
        let cap = chunk_capacity(MIN_FRAME_LIMIT);
        let chunk = Reply::Stdout { id: u64::MAX, bytes: vec![1; cap] }.encode();
        assert_eq!(chunk.len(), MIN_FRAME_LIMIT as usize);
        crate::frame::write_frame(&mut Vec::new(), &chunk, MIN_FRAME_LIMIT).unwrap();
    }

    #[test]
    fn malformed_messages_are_errors() {
        let run = Request::Run { id: 1, cwd: Some("c".into()), command: "x".into() }.encode();
        for cut in 0..run.len() - 1 {
            assert!(Request::decode(&run[..cut]).is_err(), "request cut at {cut}");
        }
        let done = Reply::Done { id: 1, exit: 0, pipes_closed: true, background: 2 }.encode();
        for cut in 0..done.len() {
            assert!(Reply::decode(&done[..cut]).is_err(), "done cut at {cut}");
        }
        assert!(Reply::decode(&[&done[..], &[0]].concat()).is_err(), "trailing byte");
        assert!(Reply::decode(b"Q").is_err());
        assert!(Request::decode(b"Q").is_err());
        let mut bad_utf8 = Request::Run { id: 1, cwd: None, command: "ab".into() }.encode();
        let n = bad_utf8.len();
        bad_utf8[n - 1] = 0xff;
        assert!(Request::decode(&bad_utf8).is_err());
    }
}
