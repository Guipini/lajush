//! Internal I/O utilities.

use crate::openfiles;

/// What a shell reads from and writes to in place of a file descriptor that isn't open.
#[derive(Clone)]
pub(crate) struct ClosedDescriptor;

/// The error that using a closed file descriptor gives.
fn is_closed() -> std::io::Error {
    std::io::Error::other("Bad file descriptor")
}

impl openfiles::Stream for ClosedDescriptor {
    fn clone_box(&self) -> Box<dyn openfiles::Stream> {
        Box::new(self.clone())
    }

    #[cfg(unix)] // ast-grep-ignore: platform-cfg-outside-sys
    fn try_clone_to_owned(&self) -> Result<std::os::fd::OwnedFd, crate::error::Error> {
        Err(crate::error::ErrorKind::CannotConvertToNativeFd.into())
    }

    #[cfg(unix)] // ast-grep-ignore: platform-cfg-outside-sys
    fn try_borrow_as_fd(&self) -> Result<std::os::fd::BorrowedFd<'_>, crate::error::Error> {
        Err(crate::error::ErrorKind::CannotConvertToNativeFd.into())
    }
}

impl std::io::Read for ClosedDescriptor {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(is_closed())
    }
}

impl std::io::Write for ClosedDescriptor {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(is_closed())
    }

    /// Nothing was written, so that nothing is lost.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl From<ClosedDescriptor> for openfiles::OpenFile {
    fn from(closed: ClosedDescriptor) -> Self {
        Self::Stream(Box::new(closed))
    }
}
