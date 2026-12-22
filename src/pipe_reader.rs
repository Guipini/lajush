//! Reads of an output pipe that another thread can interrupt, so that what is in the
//! pipe when its command ends is delivered first (see [`crate::exec_core::run_one`]).

use std::io::{self, PipeReader, Read};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// Interrupts the reads of the one thread that made it.
pub(crate) struct Waker {
    /// Set by [`Waker::wake`] until the thread has seen it.
    woken: AtomicBool,
    /// A byte in this pipe ends the thread's wait.
    #[cfg(unix)]
    bell: Mutex<(PipeReader, io::PipeWriter)>,
    #[cfg(unix)]
    bell_fd: std::os::fd::RawFd,
    /// Whether the thread is in a read, and in nothing else that a
    /// cancellation could end.
    #[cfg(windows)]
    reading: Mutex<bool>,
    #[cfg(windows)]
    thread: std::os::windows::io::OwnedHandle,
}

#[cfg(unix)]
impl Waker {
    /// A waker for the calling thread.
    pub(crate) fn new() -> io::Result<Self> {
        let bell = io::pipe()?;
        let bell_fd = std::os::fd::AsRawFd::as_raw_fd(&bell.0);
        Ok(Self { woken: AtomicBool::new(false), bell: Mutex::new(bell), bell_fd })
    }

    /// Ends the thread's read, or its next one if it is in none.
    pub(crate) fn wake(&self) {
        if !self.woken.swap(true, Ordering::SeqCst) {
            let mut bell = self.bell.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = io::Write::write_all(&mut bell.1, &[0]);
        }
    }

    /// Reads from `pipe` as `read` does, or gives `None` when woken instead.
    /// @param pipe: the pipe. @param buf: where the bytes go.
    pub(crate) fn read(&self, pipe: &mut PipeReader, buf: &mut [u8]) -> io::Result<Option<usize>> {
        // @param fd: the descriptor.
        let wait = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let mut fds = [wait(std::os::fd::AsRawFd::as_raw_fd(pipe)), wait(self.bell_fd)];
        // SAFETY: two valid entries, whose descriptors stay open for the call.
        while unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } == -1 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        if fds[1].revents != 0 {
            let mut bell = self.bell.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            bell.0.read_exact(&mut [0])?;
            self.woken.store(false, Ordering::SeqCst);
            return Ok(None);
        }
        pipe.read(buf).map(Some)
    }
}

/// How many bytes `pipe` holds now.
/// @param pipe: the pipe.
#[cfg(unix)]
pub(crate) fn available(pipe: &PipeReader) -> usize {
    let mut bytes: libc::c_int = 0;
    // SAFETY: an open descriptor, and a valid place for the answer.
    let rc = unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(pipe), libc::FIONREAD, &raw mut bytes) };
    if rc == 0 { usize::try_from(bytes).unwrap_or(0) } else { 0 }
}

#[cfg(windows)]
impl Waker {
    /// A waker for the calling thread.
    pub(crate) fn new() -> io::Result<Self> {
        use windows_sys::Win32::System::Threading::{GetCurrentThreadId, OpenThread, THREAD_TERMINATE};
        // SAFETY: plain arguments; CancelSynchronousIo needs THREAD_TERMINATE.
        let thread = unsafe { OpenThread(THREAD_TERMINATE, 0, GetCurrentThreadId()) };
        if thread.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new handle nothing else owns.
        let thread = unsafe { std::os::windows::io::FromRawHandle::from_raw_handle(thread) };
        Ok(Self { woken: AtomicBool::new(false), reading: Mutex::new(false), thread })
    }

    /// Ends the thread's read, or its next one if it is in none. A read about
    /// to start can miss this: call it again until the thread answers.
    pub(crate) fn wake(&self) {
        let reading = self.reading.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.woken.store(true, Ordering::SeqCst);
        if *reading {
            // SAFETY: an open thread handle, whose thread does nothing but read while the lock is held.
            unsafe { windows_sys::Win32::System::IO::CancelSynchronousIo(std::os::windows::io::AsRawHandle::as_raw_handle(&self.thread)) };
        }
    }

    /// Reads from `pipe` as `read` does, or gives `None` when woken instead.
    /// @param pipe: the pipe. @param buf: where the bytes go.
    pub(crate) fn read(&self, pipe: &mut PipeReader, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let lock = || self.reading.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let mut reading = lock();
            if self.woken.swap(false, Ordering::SeqCst) {
                return Ok(None);
            }
            *reading = true;
        }
        let got = pipe.read(buf);
        *lock() = false;
        match got {
            Err(e) if e.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED.cast_signed()) => {
                self.woken.store(false, Ordering::SeqCst);
                Ok(None)
            }
            got => got.map(Some),
        }
    }
}

/// How many bytes `pipe` holds now.
/// @param pipe: the pipe.
#[cfg(windows)]
pub(crate) fn available(pipe: &PipeReader) -> usize {
    use std::ptr::null_mut;
    let mut bytes = 0;
    let handle = std::os::windows::io::AsRawHandle::as_raw_handle(pipe);
    // SAFETY: an open pipe handle, and a valid place for the answer.
    let ok = unsafe { windows_sys::Win32::System::Pipes::PeekNamedPipe(handle, null_mut(), 0, null_mut(), &raw mut bytes, null_mut()) };
    if ok == 0 { 0 } else { bytes as usize }
}

#[cfg(test)]
mod tests {
    use super::{Waker, available};
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn a_read_waiting_for_data_ends_when_woken_and_goes_on_after() {
        let (mut reader, mut writer) = std::io::pipe().unwrap();
        let (told, heard) = channel();
        let thread = std::thread::spawn(move || {
            let waker = Arc::new(Waker::new().unwrap());
            told.send(waker.clone()).unwrap();
            let (mut woken, mut data) = (0, Vec::new());
            let mut buf = [0; 16];
            loop {
                match waker.read(&mut reader, &mut buf).unwrap() {
                    None => woken += 1,
                    Some(0) => return (woken, data, available(&reader)),
                    Some(n) => data.extend_from_slice(&buf[..n]),
                }
            }
        });
        let waker = heard.recv().unwrap();
        for _ in 0..20 {
            waker.wake();
            std::thread::sleep(Duration::from_millis(5));
        }
        writer.write_all(b"now").unwrap();
        drop(writer);
        let (woken, data, held) = thread.join().unwrap();
        assert!((1..=20).contains(&woken), "{woken}");
        assert_eq!((data.as_slice(), held), (&b"now"[..], 0));
    }

    #[test]
    fn a_pipe_tells_how_much_it_holds() {
        let (mut reader, mut writer) = std::io::pipe().unwrap();
        assert_eq!(available(&reader), 0);
        writer.write_all(b"12345").unwrap();
        assert_eq!(available(&reader), 5);
        std::io::Read::read_exact(&mut reader, &mut [0; 2]).unwrap();
        assert_eq!(available(&reader), 3);
    }
}
