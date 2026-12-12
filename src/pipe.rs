//! Named pipes between `lajush mcp` (a relay) and the core shared by every
//! client started the same way.
//!
//! Both ends are overlapped, so one thread can wait to read while another
//! writes. The pipe is the user's alone: its DACL grants only the user's SID,
//! an elevated core's pipe is labelled high integrity (a process that is not
//! elevated cannot write to it), remote clients are refused, and the first
//! instance is claimed with `FILE_FLAG_FIRST_PIPE_INSTANCE`, so nobody else
//! can own the name first and be taken for the core. A client checks that the
//! process serving the pipe runs this program, and lets it only identify,
//! not impersonate, the client.

use std::ffi::OsStr;
use std::hash::{Hash, Hasher};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, WaitForSingleObject,
};

/// Bytes the pipe buffers each way.
const BUFFER: u32 = 64 * 1024;

/// Most instances of one pipe name.
const INSTANCES: u32 = 255;

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain([0]).collect()
}

/// A handle closed when dropped.
struct Handle(HANDLE);

// SAFETY: a kernel handle may be used and closed from any thread.
unsafe impl Send for Handle {}
// SAFETY: as above; the operations used on a shared handle are thread-safe.
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is open and owned by this value.
        unsafe { CloseHandle(self.0) };
    }
}

/// A manual-reset event for one overlapped operation at a time.
fn event() -> io::Result<Handle> {
    // SAFETY: plain arguments.
    let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
    if handle.is_null() { Err(io::Error::last_os_error()) } else { Ok(Handle(handle)) }
}

/// Waits for an overlapped operation that `ok` says was started (or done)
/// on `handle`: the bytes it moved.
fn finish(handle: HANDLE, ok: i32, overlapped: &OVERLAPPED) -> io::Result<u32> {
    if ok == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(error);
        }
    }
    let mut moved = 0;
    // SAFETY: `overlapped` is the structure the operation was started with,
    // still alive; waiting makes sure it is no longer in use afterwards.
    if unsafe { GetOverlappedResult(handle, overlapped, &mut moved, 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(moved)
}

/// Whether `error` means the other end has gone.
fn gone(error: &io::Error) -> bool {
    [ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, ERROR_NO_DATA].iter().any(|&code| error.raw_os_error() == Some(code as i32))
}

/// One end of a connected pipe.
pub struct Connection(Arc<Handle>);

impl Connection {
    /// A reading half and a writing half, each with its own event, for use
    /// from two threads at once.
    pub fn split(self) -> io::Result<(PipeReader, PipeWriter)> {
        Ok((PipeReader { pipe: self.0.clone(), event: event()? }, PipeWriter { pipe: self.0, event: event()? }))
    }
}

pub struct PipeReader {
    pipe: Arc<Handle>,
    event: Handle,
}

impl io::Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut overlapped = OVERLAPPED { hEvent: self.event.0, ..OVERLAPPED::default() };
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: the buffer and the OVERLAPPED outlive the operation, which
        // `finish` waits for.
        let ok = unsafe { ReadFile(self.pipe.0, buf.as_mut_ptr(), len, null_mut(), &mut overlapped) };
        match finish(self.pipe.0, ok, &overlapped) {
            Ok(read) => Ok(read as usize),
            Err(e) if gone(&e) => Ok(0),
            Err(e) => Err(e),
        }
    }
}

pub struct PipeWriter {
    pipe: Arc<Handle>,
    event: Handle,
}

impl io::Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut overlapped = OVERLAPPED { hEvent: self.event.0, ..OVERLAPPED::default() };
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: as in `read`.
        let ok = unsafe { WriteFile(self.pipe.0, buf.as_ptr(), len, null_mut(), &mut overlapped) };
        finish(self.pipe.0, ok, &overlapped).map(|written| written as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The user's SID as text, and whether this process is elevated.
fn user() -> io::Result<(String, bool)> {
    let mut token = null_mut();
    // SAFETY: the pseudo-handle of this process; `token` receives a handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = Handle(token);
    let mut len = 0;
    // SAFETY: asks only for the size.
    unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len) };
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
        return Err(error);
    }
    // u64s, so the TOKEN_USER in it is aligned.
    let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: the buffer holds `len` bytes.
    if unsafe { GetTokenInformation(token.0, TokenUser, buffer.as_mut_ptr().cast(), len, &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call filled the buffer with a TOKEN_USER.
    let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut text = null_mut();
    // SAFETY: `sid` points into `buffer`, alive here; `text` is freed below.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a NUL-terminated string from the call above.
    let sid_text = unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    };
    // SAFETY: allocated by ConvertSidToStringSidW.
    unsafe { LocalFree(text.cast()) };
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let size = size_of::<TOKEN_ELEVATION>() as u32;
    // SAFETY: the structure is `size` bytes.
    if unsafe { GetTokenInformation(token.0, TokenElevation, (&raw mut elevation).cast(), size, &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((sid_text, elevation.TokenIsElevated != 0))
}

/// The pipe of the core for clients started as this one was: the same
/// program file, the same user and elevation, and the same environment, so
/// a client's commands never run with another client's environment.
pub fn default_name() -> io::Result<String> {
    let (sid, elevated) = user()?;
    // As the kernel names it, the form a client compares (see `connect`).
    let exe = image_of(std::process::id())?;
    let meta = std::fs::metadata(&exe)?;
    let mut hasher = std::hash::DefaultHasher::new();
    (exe, meta.len(), meta.modified().ok(), sid, elevated).hash(&mut hasher);
    let mut vars: Vec<_> = std::env::vars_os().collect();
    vars.sort();
    vars.hash(&mut hasher);
    // Versioned by release: a client of a new release computes a different
    // name, so it starts a new core instead of joining the old one, and the
    // old core drains when idle. Dev builds use "dev" and still differ by
    // the binary's length and modification time above.
    crate::stamp::this_release().map(|r| r.tag()).unwrap_or_else(|| "dev".to_owned()).hash(&mut hasher);
    Ok(format!(r"\\.\pipe\lajush-{:016x}", hasher.finish()))
}

/// A security descriptor made from SDDL, freed when dropped.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.0.cast()) };
    }
}

/// Only the user, at high integrity when elevated.
fn descriptor() -> io::Result<Descriptor> {
    let (sid, elevated) = user()?;
    let label = if elevated { "S:(ML;;NWNR;;;HI)" } else { "" };
    let sddl = wide(&format!("D:P(A;;GA;;;{sid}){label}"));
    let mut descriptor = null_mut();
    // SAFETY: a NUL-terminated string; the descriptor is freed by `Descriptor`.
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut descriptor, null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Descriptor(descriptor))
}

/// An instance waiting for a client, with its overlapped connect.
struct Waiting {
    pipe: Option<Handle>,
    event: Handle,
    /// Boxed: the kernel holds its address while the connect is pending.
    overlapped: Box<OVERLAPPED>,
    started: bool,
}

impl Waiting {
    fn handle(&self) -> HANDLE {
        self.pipe.as_ref().map_or(INVALID_HANDLE_VALUE, |p| p.0)
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if let (true, Some(pipe)) = (self.started, &self.pipe) {
            let mut moved = 0;
            // SAFETY: cancels the pending connect and waits for it to end,
            // so the OVERLAPPED is not in use when it is freed.
            unsafe {
                CancelIoEx(pipe.0, &*self.overlapped);
                GetOverlappedResult(pipe.0, &*self.overlapped, &mut moved, 1);
            }
        }
    }
}

/// The serving end: hands out one connection per client.
pub struct Listener {
    name: Vec<u16>,
    descriptor: Descriptor,
    waiting: Option<Waiting>,
}

impl Listener {
    /// Claims `name`; fails when another process holds it.
    pub fn bind(name: &str) -> io::Result<Self> {
        let mut listener = Self { name: wide(name), descriptor: descriptor()?, waiting: None };
        listener.waiting = Some(listener.instance(true)?);
        Ok(listener)
    }

    fn instance(&self, first: bool) -> io::Result<Waiting> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.0,
            bInheritHandle: 0,
        };
        let open = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
        let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        // SAFETY: a NUL-terminated name and attributes alive for the call.
        let pipe = unsafe { CreateNamedPipeW(self.name.as_ptr(), open, mode, INSTANCES, BUFFER, BUFFER, 0, &attributes) };
        if pipe == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let pipe = Handle(pipe);
        let event = event()?;
        let overlapped = Box::new(OVERLAPPED { hEvent: event.0, ..OVERLAPPED::default() });
        Ok(Waiting { pipe: Some(pipe), event, overlapped, started: false })
    }

    /// Nothing on Windows: the name stays while the waiting instance is open;
    /// a client that connected to it is taken by the next [`Listener::accept`].
    /// (On Unix this takes the socket file away.)
    pub fn close_name(&mut self) {}

    /// The next client to connect, waiting at most `wait`; `None` if none did.
    pub fn accept(&mut self, wait: Duration) -> io::Result<Option<Connection>> {
        let mut waiting = match self.waiting.take() {
            Some(w) => w,
            None => self.instance(false)?,
        };
        if !waiting.started {
            // SAFETY: the OVERLAPPED is boxed and kept until the connect ends.
            let ok = unsafe { ConnectNamedPipe(waiting.handle(), &mut *waiting.overlapped) };
            let error = io::Error::last_os_error();
            if ok == 0 && error.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) {
                return self.connected(waiting);
            }
            if ok == 0 && error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
            waiting.started = true;
        }
        let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: the event is open.
        match unsafe { WaitForSingleObject(waiting.event.0, ms) } {
            WAIT_OBJECT_0 => {
                let mut moved = 0;
                // SAFETY: the connect has ended; this reads its result.
                let ok = unsafe { GetOverlappedResult(waiting.handle(), &*waiting.overlapped, &mut moved, 0) };
                waiting.started = false;
                if ok == 0 {
                    // A client that came and went: drop the instance.
                    return Ok(None);
                }
                self.connected(waiting)
            }
            WAIT_TIMEOUT => {
                self.waiting = Some(waiting);
                Ok(None)
            }
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn connected(&mut self, mut waiting: Waiting) -> io::Result<Option<Connection>> {
        waiting.started = false;
        // The next client gets a fresh instance; this one is the client's.
        let pipe = waiting.pipe.take().expect("a waiting instance has its pipe");
        drop(waiting);
        self.waiting = Some(self.instance(false)?);
        Ok(Some(Connection(Arc::new(pipe))))
    }
}

/// The program file of process `pid`.
fn image_of(pid: u32) -> io::Result<PathBuf> {
    // SAFETY: plain arguments; the handle is checked and owned.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = Handle(process);
    let mut buffer = vec![0u16; 32 * 1024];
    let mut len = buffer.len() as u32;
    // SAFETY: the buffer holds `len` UTF-16 units.
    if unsafe { QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(PathBuf::from(String::from_utf16_lossy(&buffer[..len as usize])))
}

/// Connects to the core at `name`, waiting up to `wait` while every instance
/// is busy; `NotFound` when no core serves it. The core must run this program.
pub fn connect(name: &str, wait: Duration) -> io::Result<Connection> {
    let wide_name = wide(name);
    let until = Instant::now() + wait;
    let pipe = loop {
        let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
        // SAFETY: a NUL-terminated name; the handle is checked and owned.
        let pipe = unsafe { CreateFileW(wide_name.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, null(), OPEN_EXISTING, flags, null_mut()) };
        if pipe != INVALID_HANDLE_VALUE {
            break Handle(pipe);
        }
        let error = io::Error::last_os_error();
        let left = until.saturating_duration_since(Instant::now());
        if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            return Err(io::Error::new(io::ErrorKind::NotFound, error));
        }
        if error.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) || left.is_zero() {
            return Err(error);
        }
        let ms = u32::try_from(left.as_millis()).unwrap_or(u32::MAX - 1).max(1);
        // SAFETY: a NUL-terminated name.
        unsafe { WaitNamedPipeW(wide_name.as_ptr(), ms) };
    };
    let mut pid = 0;
    // SAFETY: the handle is a connected pipe.
    if unsafe { GetNamedPipeServerProcessId(pipe.0, &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // Both as the kernel names them: `current_exe` may give another form.
    let ours = image_of(std::process::id())?;
    let theirs = image_of(pid)?;
    let same = |a: &PathBuf, b: &PathBuf| a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy());
    if !same(&ours, &theirs) {
        let message = format!("the process serving {name} runs {}, not this program", theirs.display());
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
    }
    Ok(Connection(Arc::new(pipe)))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::time::{Duration, Instant};

    use super::{Listener, connect};

    /// One client, in a thread of its own: lines go both ways, while the
    /// other end's reader waits; a second claim of the name fails.
    ///
    /// Bounded on purpose: the accept loop gives up after 10 s, and the
    /// whole exchange runs in a thread the test waits at most 30 s for. A
    /// pipe read has no timeout of its own, so without this a client that
    /// never connects (or dies mid-exchange) hangs the test forever
    /// instead of failing it.
    #[test]
    fn a_client_and_the_core_talk_both_ways() {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let body = std::thread::spawn(move || {
            let name = format!(r"\\.\pipe\lajush-unit-{}", std::process::id());
            let mut listener = Listener::bind(&name).unwrap();
            assert!(Listener::bind(&name).is_err(), "the name is claimed once");
            let client_name = name.clone();
            let client = std::thread::spawn(move || {
                let (reader, mut writer) = connect(&client_name, Duration::from_secs(5)).unwrap().split().unwrap();
                let mut reader = BufReader::new(reader);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line, "hello\n");
                writer.write_all(b"ping\n").unwrap();
                line.clear();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line, "got ping\n");
            });
            let accept_until = Instant::now() + Duration::from_secs(10);
            let connection = loop {
                if let Some(c) = listener.accept(Duration::from_millis(100)).unwrap() {
                    break c;
                }
                if Instant::now() >= accept_until {
                    panic!("listener.accept timed out after 10s: the client never connected");
                }
            };
            let (reader, mut writer) = connection.split().unwrap();
            let mut reader = BufReader::new(reader);
            // Written while the client's reader is already waiting.
            writer.write_all(b"hello\n").unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            writer.write_all(format!("got {line}").as_bytes()).unwrap();
            client.join().unwrap();
            // The client has gone: the end, not an error.
            line.clear();
            assert_eq!(reader.read_line(&mut line).unwrap(), 0);
            let _ = done.send(());
        });
        match wait.recv_timeout(Duration::from_secs(30)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!(
                "a_client_and_the_core_talk_both_ways timed out after 30s: the client thread never finished (accept loop, a read_line, or client.join() is stuck)"
            ),
            _ => body.join().unwrap(),
        }
    }
}
