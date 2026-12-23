//! Async pipe reading utilities for Unix.

use std::io;
use std::os::unix::io::OwnedFd;

use tokio::net::unix::pipe;

pub(crate) struct AsyncPipeReader(pipe::Receiver);

impl AsyncPipeReader {
    pub(crate) fn new(reader: std::io::PipeReader) -> io::Result<Self> {
        Ok(Self(pipe::Receiver::from_file(std::fs::File::from(
            OwnedFd::from(reader),
        ))?))
    }

    /// Reads until all writers have closed the pipe; bytes that are not UTF-8
    /// become stand-ins ([`crate::rawbytes::decode`]).
    pub(crate) async fn read_to_string(&mut self) -> io::Result<String> {
        use tokio::io::AsyncReadExt;
        let mut bytes = vec![];
        self.0.read_to_end(&mut bytes).await?;
        Ok(crate::rawbytes::decode(&bytes))
    }
}
