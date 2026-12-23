//! Waiting for input.

use std::os::windows::io::{AsRawHandle as _, RawHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_CHAR, FILE_TYPE_PIPE, GetFileType};
use windows_sys::Win32::System::Pipes::PeekNamedPipe;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use crate::openfiles::OpenFile;

/// How long to wait before looking into a pipe again, at first and at most.
const PAUSES: (Duration, Duration) = (Duration::from_millis(1), Duration::from_millis(10));

/// Returns the handle that a file is read through.
fn handle(file: &OpenFile) -> Option<RawHandle> {
    Some(match file {
        OpenFile::Stdin(stdin) => stdin.as_raw_handle(),
        OpenFile::File(file) => file.as_raw_handle(),
        OpenFile::PipeReader(reader) => reader.as_raw_handle(),
        _ => return None,
    })
}

/// Returns the type of what a handle stands for.
#[expect(unsafe_code)]
fn type_of(handle: RawHandle) -> u32 {
    // SAFETY: the file the handle is of is open.
    unsafe { GetFileType(handle) }
}

/// Returns how many bytes a pipe holds, or `None` where it has ended.
#[expect(unsafe_code)]
fn peek(pipe: RawHandle) -> Option<usize> {
    let mut count = 0;
    // SAFETY: the pipe is open, and the system writes nothing but the count.
    let result = unsafe {
        PeekNamedPipe(
            pipe,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &raw mut count,
            std::ptr::null_mut(),
        )
    };
    (result != 0).then(|| usize::try_from(count).unwrap_or(usize::MAX))
}

/// Returns whether reading from a file may have to wait for what's read.
///
/// # Arguments
///
/// * `file` - The file.
pub fn may_wait(file: &OpenFile) -> bool {
    handle(file).is_some_and(|handle| matches!(type_of(handle), FILE_TYPE_PIPE | FILE_TYPE_CHAR))
}

/// Returns how many bytes can be read from a file that [`may_wait`] at once, as far as the
/// system says.
///
/// # Arguments
///
/// * `file` - The file.
pub fn bytes_ready(file: &OpenFile) -> usize {
    handle(file)
        .filter(|handle| type_of(*handle) == FILE_TYPE_PIPE)
        .and_then(peek)
        .unwrap_or(0)
}

/// Waits until there's something to read from a file, be it its end. Returns whether that came
/// in time.
///
/// # Arguments
///
/// * `file` - The file.
/// * `timeout` - How long to wait at most; zero only looks.
///
/// # Errors
///
/// Returns an error for a file that can't be waited for.
#[expect(unsafe_code)]
pub fn poll_for_input(file: &OpenFile, timeout: Duration) -> std::io::Result<bool> {
    let Some(handle) = handle(file) else {
        return Err(std::io::ErrorKind::Unsupported.into());
    };
    match type_of(handle) {
        FILE_TYPE_PIPE => {
            let deadline = Instant::now() + timeout;
            let mut pause = PAUSES.0;
            loop {
                if peek(handle) != Some(0) {
                    return Ok(true);
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(false);
                }
                std::thread::sleep(pause.min(left));
                pause = (pause * 2).min(PAUSES.1);
            }
        }
        FILE_TYPE_CHAR => {
            let milliseconds = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
            // SAFETY: the file the handle is of is open.
            Ok(unsafe { WaitForSingleObject(handle, milliseconds) } == WAIT_OBJECT_0)
        }
        _ => Ok(true),
    }
}
