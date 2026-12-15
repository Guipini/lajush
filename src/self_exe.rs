//! The path lajush starts itself by: for a bundled command, `timeout`, a
//! worker or a core.
//!
//! [`std::env::current_exe`] names the file the program was started from.
//! That file can be renamed while the program runs: on Windows a running
//! program's file may be renamed but not deleted, which is how a binary is
//! replaced in place (move the running one aside, copy the new one in).
//! Between those two steps nothing is at the old path, and starting the
//! program there fails. [`path`] then gives where the running file is now.

use std::path::PathBuf;

#[cfg(windows)]
static OPENED: std::sync::OnceLock<Option<std::fs::File>> = std::sync::OnceLock::new();

/// Opens this program's own file, so that [`path`] can find it after a
/// rename. Call it first thing in `main`; elsewhere it does nothing.
pub fn remember() {
    #[cfg(windows)]
    let _ = OPENED.get_or_init(|| {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
        let exe = std::env::current_exe().ok()?;
        // Attributes only, sharing everything: the file can still be
        // renamed, replaced or read by anyone.
        std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(exe)
            .ok()
    });
}

/// The path to start this program by: [`std::env::current_exe`] while a
/// file is there, else where this program's own file is now.
pub fn path() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    if exe.exists() {
        return Ok(exe);
    }
    Ok(moved().unwrap_or(exe))
}

/// The program a relay or update acts on: the install's current version when
/// the versioned layout is in place (Phase 2), else this process's own
/// file. The versioned layout is `<root>/<tag>/<exe>` with a pointer file
/// `<root>/current` naming the current tag; this process's own file is
/// `<root>/<tag>/<exe>`, so the root is its grandparent.
pub fn current_program() -> std::io::Result<PathBuf> {
    if let Some(current) = path().ok().and_then(|exe| current_install_exe_from(&exe)) {
        return Ok(current);
    }
    path()
}

/// The install's current versioned binary, from the pointer file, if the
/// versioned layout is in place. `None` when it is not (the single-file
/// install, or no pointer file), so the caller falls back to this
/// process's own file. The pointer is a plain file (not a symlink) so it
/// works on Windows too, where symlinks need Developer Mode.
fn current_install_exe_from(exe: &std::path::Path) -> Option<PathBuf> {
    // The layout module finds the root from a versioned binary and from
    // the launcher alike (`<prefix>/bin/lajush` -> `<prefix>/lib/lajush`),
    // and reads and validates the pointer, so this cannot drift from
    // the tag rules swap_to and the shim use: a tag with a separator, a
    // space, or `.`/`..` is refused there. Naming the pointer's binary
    // directly matters for speed as well as meaning: a relay started
    // from the launcher used to start its first core from the launcher,
    // whose shim then started the pointer's binary as a further
    // process on the cold path.
    let root = crate::layout::root_for(exe)?;
    let tag = crate::layout::read_pointer(&root)?;
    let candidate = crate::layout::version_exe(&root, &tag);
    candidate.is_file().then_some(candidate)
}

/// Where this program's file is now, by the handle [`remember`] opened.
#[cfg(windows)]
fn moved() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let file = OPENED.get()?.as_ref()?;
    let mut buf = vec![0u16; 1024];
    loop {
        // SAFETY: the handle is open for the program's life; `buf` holds
        // `buf.len()` u16s.
        let n = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0) } as usize;
        if n == 0 {
            return None;
        }
        if n < buf.len() {
            buf.truncate(n);
            break;
        }
        buf.resize(n + 1, 0);
    }
    let path = PathBuf::from(std::ffi::OsString::from_wide(&buf));
    Some(strip_verbatim(path))
}

/// `\\?\C:\x` as `C:\x`, and `\\?\UNC\host\share` as `\\host\share`: the
/// forms every program takes.
#[cfg(windows)]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => path,
    }
}

/// Linux names the running file by `/proc/self/exe` even after it is
/// renamed or deleted, and starts it from there.
#[cfg(target_os = "linux")]
fn moved() -> Option<PathBuf> {
    Some(PathBuf::from("/proc/self/exe"))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn moved() -> Option<PathBuf> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn verbatim_prefixes_are_taken_off() {
        assert_eq!(strip_verbatim(PathBuf::from(r"\\?\D:\a\b.exe")), PathBuf::from(r"D:\a\b.exe"));
        assert_eq!(strip_verbatim(PathBuf::from(r"\\?\UNC\h\s\b.exe")), PathBuf::from(r"\\h\s\b.exe"));
        assert_eq!(strip_verbatim(PathBuf::from(r"D:\b.exe")), PathBuf::from(r"D:\b.exe"));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The pointer file names the current versioned binary, and a missing
    /// or bad pointer falls back (returns None) so the caller uses this
    /// process's own file.
    #[test]
    fn the_pointer_file_names_the_current_version() {
        let root = std::env::temp_dir().join(format!("lajush-self-exe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let v8 = root.join("v0.0.8");
        let v9 = root.join("v0.0.9");
        std::fs::create_dir_all(&v8).unwrap();
        std::fs::create_dir_all(&v9).unwrap();
        let exe8 = v8.join("lajush");
        let exe9 = v9.join("lajush");
        std::fs::write(&exe8, b"v8").unwrap();
        std::fs::write(&exe9, b"v9").unwrap();
        std::fs::write(root.join("current"), "v0.0.8\n").unwrap();
        assert_eq!(current_install_exe_from(&exe8), Some(exe8.clone()));
        assert_eq!(current_install_exe_from(&exe9), Some(exe8.clone()), "the pointer, not the caller's version, decides");
        std::fs::write(root.join("current"), "v0.0.9").unwrap();
        assert_eq!(current_install_exe_from(&exe8), Some(exe9.clone()));
        std::fs::write(root.join("current"), "../etc").unwrap();
        assert_eq!(current_install_exe_from(&exe8), None, "a tag with a separator is refused");
        std::fs::write(root.join("current"), "..").unwrap();
        assert_eq!(current_install_exe_from(&exe8), None, "a tag naming the parent is refused");
        std::fs::write(root.join("current"), "v 1").unwrap();
        assert_eq!(current_install_exe_from(&exe8), None, "a tag with a space is refused");
        std::fs::write(root.join("current"), "v9.9.9").unwrap();
        assert_eq!(current_install_exe_from(&exe8), None, "a tag with no such binary is refused");
        std::fs::remove_file(root.join("current")).unwrap();
        assert_eq!(current_install_exe_from(&exe8), None, "no pointer file, no install exe");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// From the launcher (`<prefix>/bin/lajush`, the path clients run)
    /// the current program is the pointer's binary under
    /// `<prefix>/lib/lajush`, named directly: a relay starting its
    /// first core from the launcher would pay a shim process that
    /// starts this same binary again.
    #[test]
    fn the_launcher_names_the_pointers_binary_directly() {
        let prefix = std::env::temp_dir().join(format!("lajush-self-exe-launcher-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&prefix);
        let root = prefix.join("lib").join("lajush");
        let exe8 = root.join("v0.0.8").join("lajush");
        std::fs::create_dir_all(exe8.parent().unwrap()).unwrap();
        std::fs::write(&exe8, b"v8").unwrap();
        std::fs::write(root.join("current"), "v0.0.8\n").unwrap();
        let launcher = prefix.join("bin").join("lajush");
        std::fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        std::fs::write(&launcher, b"launcher").unwrap();
        assert_eq!(current_install_exe_from(&launcher), Some(exe8));
        let _ = std::fs::remove_dir_all(&prefix);
    }
}
