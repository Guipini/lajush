//! Unix sockets between `lajush mcp` (a relay) and the core shared by every
//! client started the same way; [`crate::pipe`] on Unix.
//!
//! The socket lives in a folder only the user may open (mode 0700, owned by
//! the user), so nobody else can reach the core or put a socket of their own
//! in its place. A client checks that the process serving the socket is the
//! user's own and runs this program.

use std::hash::{Hash, Hasher};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How often a waiting accept looks again.
const POLL: Duration = Duration::from_millis(20);

/// A connection to the core, or a client's to it.
pub struct Connection(UnixStream);

/// A connection's reading half.
pub type PipeReader = UnixStream;
/// A connection's writing half.
pub type PipeWriter = UnixStream;

impl Connection {
    /// The connection as a reading and a writing half.
    pub fn split(self) -> io::Result<(PipeReader, PipeWriter)> {
        let writer = self.0.try_clone()?;
        Ok((self.0, writer))
    }
}

/// The user's private folder for sockets: under `XDG_RUNTIME_DIR` when set,
/// else the temporary folder; made if missing, and refused unless it is the
/// user's own and nobody else may open it.
fn private_dir() -> io::Result<PathBuf> {
    // SAFETY: no preconditions.
    let uid = unsafe { libc::getuid() };
    let base = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let dir = base.join(format!("lajush-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != uid || meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} is not a folder only this user may open", dir.display())));
    }
    Ok(dir)
}

/// The hash that names the core, from the program, the user, the environment,
/// and the release. A different release hashes differently, so a client of a
/// new release starts a new core instead of joining the old one, and the old
/// core drains when idle.
fn name_hash(
    exe: &PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
    uid: u32,
    vars: &[(std::ffi::OsString, std::ffi::OsString)],
    release: &str,
) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    (exe, len, modified, uid).hash(&mut hasher);
    vars.hash(&mut hasher);
    release.hash(&mut hasher);
    hasher.finish()
}

/// The socket of the core for clients started as this one was: the same
/// program file, the same user and the same environment, so a client's
/// commands never run with another client's environment.
pub fn default_name() -> io::Result<String> {
    let exe = std::env::current_exe()?;
    let meta = std::fs::metadata(&exe)?;
    let mut vars: Vec<_> = std::env::vars_os().collect();
    vars.sort();
    // The release this binary was stamped with ("dev" for a dev build).
    let release = crate::stamp::this_release().map(|r| r.tag()).unwrap_or_else(|| "dev".to_owned());
    // SAFETY: no preconditions.
    let hash = name_hash(&exe, meta.len(), meta.modified().ok(), unsafe { libc::getuid() }, &vars, &release);
    Ok(private_dir()?.join(format!("core-{hash:016x}.sock")).to_string_lossy().into_owned())
}

/// The core's end: waits for clients at a socket.
pub struct Listener {
    listener: UnixListener,
    path: PathBuf,
    /// Whether [`Listener::close_name`] removed the socket file already.
    closed: bool,
}

impl Listener {
    /// Serves `name`. An error when a core already serves it; a socket file
    /// nobody serves is replaced.
    pub fn bind(name: &str) -> io::Result<Self> {
        let path = PathBuf::from(name);
        if UnixStream::connect(&path).is_ok() {
            return Err(io::Error::new(io::ErrorKind::AddrInUse, "another core serves it"));
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, path, closed: false })
    }

    /// Takes the socket file away, so no client can connect any more; those
    /// that did are still accepted. Once: a later core may have made the
    /// file again by then.
    pub fn close_name(&mut self) {
        if !self.closed {
            self.closed = true;
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// The next client, waiting up to `wait`; `None` when none came.
    pub fn accept(&mut self, wait: Duration) -> io::Result<Option<Connection>> {
        let until = Instant::now() + wait;
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    return Ok(Some(Connection(stream)));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= until {
                        return Ok(None);
                    }
                    std::thread::sleep(POLL.min(until.saturating_duration_since(Instant::now())));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.close_name();
    }
}

/// Connects to the core at `name`; `NotFound` when no core serves it. The
/// core must be this user's and run this program. `wait` is not needed: a
/// socket takes every client at once.
pub fn connect(name: &str, _wait: Duration) -> io::Result<Connection> {
    let stream = match UnixStream::connect(name) {
        Ok(s) => s,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            return Err(io::Error::new(io::ErrorKind::NotFound, e));
        }
        Err(e) => return Err(e),
    };
    check_peer(&stream)?;
    Ok(Connection(stream))
}

/// Refuses a core that is another user's or runs another program.
#[cfg(target_os = "linux")]
fn check_peer(stream: &UnixStream) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` is writable for `len` bytes.
    let rc = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &raw mut len) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: no preconditions.
    if cred.uid != unsafe { libc::getuid() } {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the core runs as another user"));
    }
    let theirs = std::fs::read_link(format!("/proc/{}/exe", cred.pid))?;
    if theirs != std::env::current_exe()? {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("the core runs {}, not this program", theirs.display())));
    }
    Ok(())
}

/// Other Unix systems: the folder's owner and mode are the only check.
#[cfg(not(target_os = "linux"))]
fn check_peer(_stream: &UnixStream) -> io::Result<()> {
    Ok(())
}

/// Whether `path` is in the user's private folder (for tests).
#[cfg(test)]
fn is_private(path: &std::path::Path) -> bool {
    private_dir().is_ok_and(|d| path.starts_with(d))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};
    use std::path::Path;

    #[test]
    fn a_client_reaches_the_core_and_a_second_core_is_refused() {
        let name = private_dir().unwrap().join(format!("test-{}.sock", std::process::id())).to_string_lossy().into_owned();
        assert!(is_private(Path::new(&name)));
        assert_eq!(connect(&name, Duration::ZERO).err().map(|e| e.kind()), Some(io::ErrorKind::NotFound));
        let mut listener = Listener::bind(&name).unwrap();
        assert!(Listener::bind(&name).is_err(), "one core per socket");
        // That bind looked by connecting: the core sees a client that has gone.
        let (probe, _) = listener.accept(Duration::from_secs(10)).unwrap().unwrap().split().unwrap();
        let mut nothing = String::new();
        assert_eq!(io::BufReader::new(probe).read_line(&mut nothing).unwrap(), 0);
        let client = std::thread::spawn({
            let name = name.clone();
            move || {
                let (mut reader, mut writer) = connect(&name, Duration::ZERO).unwrap().split().unwrap();
                writeln!(writer, "hello").unwrap();
                let mut line = String::new();
                io::BufReader::new(&mut reader).read_line(&mut line).unwrap();
                line
            }
        });
        let (reader, mut writer) = listener.accept(Duration::from_secs(10)).unwrap().unwrap().split().unwrap();
        let mut line = String::new();
        io::BufReader::new(reader).read_line(&mut line).unwrap();
        assert_eq!(line, "hello\n");
        writeln!(writer, "back").unwrap();
        assert_eq!(client.join().unwrap(), "back\n");
        assert!(listener.accept(Duration::from_millis(50)).unwrap().is_none());
        drop(listener);
        assert!(!Path::new(&name).exists(), "the socket goes with the core");
    }

    /// The name is stable for one release, and a new release gets a new
    /// name: the versioning that lets a new client start a new core after
    /// an update while the old one drains.
    #[test]
    fn the_name_is_versioned_by_release() {
        let exe = PathBuf::from("/usr/local/bin/lajush");
        let vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = vec![("HOME".into(), "/home/x".into())];
        let base = name_hash(&exe, 1000, None, 1000, &vars, "v0.0.8");
        assert_eq!(base, name_hash(&exe, 1000, None, 1000, &vars, "v0.0.8"), "same release, same name");
        assert_ne!(base, name_hash(&exe, 1000, None, 1000, &vars, "v0.0.9"), "a new release gets a new name");
        assert_ne!(base, name_hash(&exe, 1000, None, 1000, &vars, "v0.0.8-alpha.1"), "a new lane gets a new name");
        assert_ne!(base, name_hash(&exe, 1000, None, 1000, &vars, "dev"), "a dev build gets a new name");
        assert_ne!(
            base,
            name_hash(&PathBuf::from("/opt/lajush"), 1000, None, 1000, &vars, "v0.0.8"),
            "a different program still gets a new name"
        );
        assert_eq!(default_name().unwrap(), default_name().unwrap(), "the name is stable in one process");
    }
}
