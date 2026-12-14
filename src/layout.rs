//! The versioned install layout (Phase 2 of seamless updates).
//!
//! A release install keeps one directory per version under a root, and a
//! plain-text pointer file names the current one:
//!
//! ```text
//! <prefix>/bin/lajush[.exe]               the launcher: a copy of the
//!                                           lajush binary, on PATH
//! <prefix>/bin/bash[.exe], sh[.exe]       launcher copies, so tools that
//!                                           run bash find it beside lajush
//! <prefix>/lib/lajush/<tag>/lajush[.exe]  one directory per version, with
//!                                           its `bash`/`sh` copies beside it
//! <prefix>/lib/lajush/current             the current tag, plain text
//! <prefix>/lib/lajush/previous            the tag before the current one
//! ```
//!
//! The launcher is the lajush binary itself under the stable PATH name:
//! when a process finds its own file is not the version the pointer names,
//! it starts that version instead ([`shim`]), so every new process is
//! current. The version it starts is the one with the name it was invoked
//! under (`bash` starts the current version's `bash`), so a process invoked
//! as a shell keeps its meaning exactly; only when no such copy exists
//! does the shim start the program binary with the shell's name first.
//! The pointer is a plain file, not a symlink, so the layout works
//! on Windows too, where symlinks need Developer Mode. Swapping the pointer
//! is a rename in the same directory, so it is atomic: a launcher never
//! sees a missing pointer, and a process running from the old version keeps
//! its file while new processes get the new one. The previous version stays
//! on disk, so [`rollback`] puts it back with the same swap.
//!
//! Nothing here depends on any other lajush module, only the standard
//! library, so this file can be checked on its own (`rustc --test
//! src/layout.rs`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// This program's file name: `lajush.exe` on Windows, `lajush` elsewhere.
pub fn program_name() -> &'static str {
    if cfg!(windows) { "lajush.exe" } else { "lajush" }
}

/// Whether `tag` may name a version directory: non-empty, no separator or
/// NUL, not `.` or `..`, so it can never escape its root; not the
/// pointer files' own names (`current`, `previous`, any case), not a
/// Windows reserved device name, and not a name with a trailing dot
/// (which Windows strips, colliding with its undotted twin). Release
/// tags (`v0.0.8`, `v0.0.1-alpha.7`) pass; a pointer naming anything
/// else is refused and the caller falls back.
pub fn valid_tag(tag: &str) -> bool {
    if tag.is_empty() || tag == "." || tag == ".." {
        return false;
    }
    let bare = tag.trim_end_matches(['.', ' ']);
    if bare.eq_ignore_ascii_case("current") || bare.eq_ignore_ascii_case("previous") {
        return false;
    }
    if tag.ends_with('.') {
        return false;
    }
    let upper = bare.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4 && (upper.starts_with("COM") || upper.starts_with("LPT")) && matches!(upper.as_bytes()[3], b'1'..=b'9'))
    {
        return false;
    }
    tag.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

/// The install root `exe` belongs to, if it is in the versioned layout:
/// the grandparent of a versioned binary (`<root>/<tag>/<exe>`), or the
/// `<prefix>/lib/lajush` beside a launcher (`<prefix>/bin/<exe>`). `None`
/// for a single-file install or a build run from its own target directory.
pub fn root_for(exe: &Path) -> Option<PathBuf> {
    let version_dir = exe.parent()?;
    // A versioned binary: its directory's name is a tag and its
    // grandparent holds the pointer, whatever tag the pointer names (a
    // stale binary is still in the layout, and must find the current one).
    if let Some(name) = version_dir.file_name().and_then(|n| n.to_str())
        && valid_tag(name)
        && let Some(root) = version_dir.parent()
        && pointer_path(root).is_file()
    {
        return Some(root.to_path_buf());
    }
    // A launcher: its directory's parent holds `lib/lajush` with a pointer.
    let prefix = version_dir.parent()?;
    let root = prefix.join("lib").join("lajush");
    pointer_path(&root).is_file().then_some(root)
}

/// The pointer file in `root`: `<root>/current`.
pub fn pointer_path(root: &Path) -> PathBuf {
    root.join("current")
}

/// The previous-version file in `root`: `<root>/previous`.
pub fn previous_path(root: &Path) -> PathBuf {
    root.join("previous")
}

/// The directory of version `tag` in `root`: `<root>/<tag>`.
pub fn version_dir(root: &Path, tag: &str) -> PathBuf {
    root.join(tag)
}

/// The binary of version `tag` in `root`: `<root>/<tag>/lajush[.exe]`.
pub fn version_exe(root: &Path, tag: &str) -> PathBuf {
    version_dir(root, tag).join(program_name())
}

/// The tags with a directory in `root`, for a caller that picks among them.
pub fn staged_tags(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| valid_tag(name))
        .collect()
}

/// Writes `tag` to the pointer file in `root`, atomically (see
/// [`write_tag_file`]).
pub fn write_pointer(root: &Path, tag: &str) -> Result<(), String> {
    if !valid_tag(tag) {
        return Err(format!("{tag:?} is not a version tag"));
    }
    write_tag_file(&pointer_path(root), tag).map_err(|e| format!("cannot point {} at {tag}: {e}", root.display()))
}
fn read_tag_file(path: &Path) -> Option<String> {
    let tag = std::fs::read_to_string(path).ok()?;
    let tag = tag.trim();
    // A leading byte-order mark (an editor that saves one) must not
    // brick the layout: it is stripped before validation.
    let tag = tag.strip_prefix('\u{feff}').unwrap_or(tag);
    valid_tag(tag).then(|| tag.to_owned())
}

/// The current tag in `root`, or `None` when the pointer is missing or bad.
pub fn read_pointer(root: &Path) -> Option<String> {
    read_tag_file(&pointer_path(root))
}

/// The previous tag in `root`, or `None` when nothing is kept.
pub fn read_previous(root: &Path) -> Option<String> {
    read_tag_file(&previous_path(root))
}

/// Takes away stale `<path>.tmp-<pid>-<n>` files left by crashed
/// writers of `path`: a dead writer's tmp is removed, a live writer's
/// is kept however old it is (age alone is no proof a suspended or
/// slow writer is gone), and one whose writer cannot be told apart
/// from a live process is removed only once it is over an hour old.
/// Only the exact tmp pattern is touched, only plain files, and never
/// this process's own tmps. Best effort: a failure here never fails
/// the write that follows.
fn sweep_stale_tag_tmps(path: &Path) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|name| name.to_str())) else { return };
    let prefix = format!("{name}.tmp-");
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(rest) = file_name.to_str().and_then(|name| name.strip_prefix(&prefix)) else { continue };
        let Some((pid, n)) = rest.split_once('-') else { continue };
        let (Ok(pid), Ok(_n)) = (pid.parse::<u32>(), n.parse::<u64>()) else { continue };
        if pid == std::process::id() || !entry.file_type().map(|kind| kind.is_file()).unwrap_or(false) {
            continue;
        }
        let stale = match owner_state(pid) {
            OwnerState::Dead => true,
            OwnerState::Alive => false,
            OwnerState::Unknown => entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age > Duration::from_secs(3600))),
        };
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Sweeps the stale pointer and previous-version tmp files in `root`
/// (see [`sweep_stale_tag_tmps`]).
pub(crate) fn sweep_stale_pointer_tmps(root: &Path) {
    sweep_stale_tag_tmps(&pointer_path(root));
    sweep_stale_tag_tmps(&previous_path(root));
}

/// Writes `tag` to `path` atomically: a new file in the same directory
/// takes the path's place by rename, so a reader never sees a half-written
/// or missing file. The write is flushed to disk before the rename, so
/// the new pointer survives a power cut, not just a process crash.
/// Stale tmp files from crashed writers are swept first (see
/// [`sweep_stale_tag_tmps`]). The tmp name is unique per call (pid
/// plus a process-wide counter), so two threads of one process never
/// share one and interleave their writes.
fn write_tag_file(path: &Path, tag: &str) -> std::io::Result<()> {
    sweep_stale_tag_tmps(path);
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut file = std::fs::File::create(&tmp)?;
        use std::io::Write as _;
        file.write_all(tag.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Whether `a` and `b` are the same file under two names (as a hard
/// link is): equal device and inode on Unix, equal volume serial and
/// file index on Windows. `canonicalize` does not see hard links, so
/// this is the check for them.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else { return false };
        use std::os::unix::fs::MetadataExt;
        ma.dev() == mb.dev() && ma.ino() == mb.ino()
    }
    #[cfg(windows)]
    {
        // `MetadataExt::file_index` is unstable (rust-lang/rust#63010),
        // so compare the stable identity the `same-file` crate already
        // provides (volume serial + file index, via
        // GetFileInformationByHandle): a hard link is still the same
        // file. No new dependency: the crate is already used by cat.rs.
        let (Ok(fa), Ok(fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else { return false };
        let (Ok(ha), Ok(hb)) = (::same_file::Handle::from_file(fa), ::same_file::Handle::from_file(fb)) else {
            return false;
        };
        ha == hb
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (a, b);
        false
    }
}

/// Whether two paths name the same location: equal as written, or equal
/// once links and spelling differences are resolved. A hard link is NOT
/// the same location: it is the same file under another name, and a
/// process running from it still runs under that name — its exe path
/// names no version — so the shim must exec it into the versioned
/// binary instead of treating it as already current. (Comparing file
/// identity here used to do exactly that: after `install` hard-links
/// the launcher to the versioned binary, every launcher-started
/// process kept the launcher's exe path, and the relay's cores could
/// not be proven to run from any version.)
fn same_location(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The versioned binary a process started from `exe` should run as
/// instead, and whether the shell's name must go first: the version
/// directory's copy with the name `exe` was invoked under, when there is
/// one (`bash` starts the current version's `bash`, so a process invoked
/// as a shell keeps its meaning exactly); else the program binary, with
/// `shell` first when this process was invoked as a shell. `None` when
/// `exe` already is the current version under its own name, the pointer is
/// missing or bad, or this is no versioned install at all (then the
/// process runs as itself).
pub fn shim_target(exe: &Path, shell: Option<&str>) -> Option<(PathBuf, Option<String>)> {
    let root = root_for(exe)?;
    let tag = read_pointer(&root)?;
    let name = exe.file_name()?;
    let same_named = version_dir(&root, &tag).join(name);
    if same_named.is_file() {
        if same_location(&same_named, exe) {
            return None;
        }
        return Some((same_named, None));
    }
    let program = version_exe(&root, &tag);
    if !program.is_file() || same_location(&program, exe) {
        return None;
    }
    Some((program, shell.map(str::to_owned)))
}

/// The exit status to report for a child: its whole status, however
/// wide the platform makes it (a Windows child may end with a code
/// over 255, or a negative-looking one whose bits are the status),
/// or 1 when the child ended with no code (a signal on Unix).
#[cfg(any(not(unix), test))]
fn child_status(code: Option<i32>) -> i32 {
    code.unwrap_or(1)
}

/// The launcher's job: run `target` with `args` (and `shell` first, when
/// the launcher was invoked under a shell's name), in this process's place
/// on Unix, or as a child whose exit status is returned on Windows (which
/// has no `exec`). Returns that status whole (see [`child_status`]), or
/// 1 when the target cannot start.
fn run_as(target: &Path, args: &[OsString], shell: Option<&str>) -> i32 {
    let mut command = Command::new(target);
    if let Some(shell) = shell {
        command.arg(shell);
    }
    command.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = command.exec();
        eprintln!("lajush: cannot start {}: {e}", target.display());
        1
    }
    #[cfg(not(unix))]
    {
        match command.spawn() {
            Ok(mut child) => match child.wait() {
                Ok(status) => child_status(status.code()),
                Err(_) => 1,
            },
            Err(e) => {
                eprintln!("lajush: cannot start {}: {e}", target.display());
                1
            }
        }
    }
}

/// The shim, run first in `main`: when this process was started from a
/// launcher or a stale versioned binary, runs the install's current
/// version instead and returns its exit status. `shell` is the name this
/// process was invoked under when it is `bash` or `sh` (see
/// [`crate::bash_cli::SHELL_NAMES`]), so the current version still runs as
/// that shell when its directory holds no copy under that name. Returns
/// `None` when this process already is the current version, or when there
/// is no versioned install to follow.
pub fn shim(args: &[OsString], shell: Option<&str>) -> Option<i32> {
    let exe = std::env::current_exe().ok()?;
    let (target, shell) = shim_target(&exe, shell)?;
    Some(run_as(&target, args, shell.as_deref()))
}

/// A fresh directory for probing a swap candidate, outside any install
/// layout: [`root_for`] returns `None` for a path under it, so a binary
/// run from there cannot shim. One per probe (a process-wide counter
/// under this process's id), so concurrent swaps never share one.
fn probe_dir() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    std::env::temp_dir().join(format!("lajush-probe-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)))
}

/// Takes away probe directories left by processes that died mid-probe:
/// a probe that ends normally removes its own directory, but a crash
/// cannot, so each new probe sweeps the dead owners' directories away.
/// Only a directory whose owner is dead is removed on Unix (see
/// [`probe_dir_is_stale`]); never this process's own (its concurrent
/// probes may still be using them).
fn remove_stale_probe_dirs() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(rest) = name.strip_prefix("lajush-probe-") else { continue };
        let Some(pid) = rest.split('-').next().and_then(|pid| pid.parse::<u32>().ok()) else { continue };
        if pid != std::process::id() && probe_dir_is_stale(&entry.path(), pid) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Whether a probe directory left by `pid` may be swept away: its
/// owner is dead, so the directory is abandoned; or its owner cannot
/// be told apart from a live process and the directory is untouched
/// for over an hour — a probe lasts seconds at most (the `--version`
/// call caps at 10 s), so an hour-old directory cannot be in flight.
/// A directory whose age cannot be read is kept, not swept.
fn probe_dir_is_stale(path: &Path, pid: u32) -> bool {
    match owner_state(pid) {
        OwnerState::Dead => true,
        OwnerState::Alive => false,
        OwnerState::Unknown => {
            std::fs::metadata(path).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > Duration::from_secs(3600)))
        }
    }
}

/// Why a swap candidate failed its `--version` probe: the binary
/// itself does not run (`Refused`), or the probe could not be carried
/// out (`Infra`) — a temp-dir or copy failure, which says nothing
/// about the candidate and must not be read as a refusal.
pub(crate) enum ProbeError {
    Refused(String),
    Infra(String),
}

impl From<ProbeError> for String {
    fn from(error: ProbeError) -> String {
        match error {
            ProbeError::Refused(message) | ProbeError::Infra(message) => message,
        }
    }
}

/// Why a swap did not move the pointer, classified where it failed
/// so the caller never probes the candidate a second time to tell a
/// refusal from a failed write (#25): the candidate does not run
/// (`Refused`), the probe could not be carried out (`Infra`), the
/// candidate is not there (`Gone`), or something else failed
/// (`Other`). The message is the original error text either way.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SwapError {
    Refused(String),
    Infra(String),
    Gone(String),
    Other(String),
}

impl SwapError {
    fn message(&self) -> &str {
        match self {
            SwapError::Refused(message) | SwapError::Infra(message) | SwapError::Gone(message) | SwapError::Other(message) => message,
        }
    }
}

impl std::fmt::Display for SwapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl From<ProbeError> for SwapError {
    fn from(error: ProbeError) -> Self {
        match error {
            ProbeError::Refused(message) => SwapError::Refused(message),
            ProbeError::Infra(message) => SwapError::Infra(message),
        }
    }
}

impl From<SwapError> for String {
    fn from(error: SwapError) -> String {
        error.message().to_owned()
    }
}

/// Whether `candidate` answers `--version` successfully within 10
/// seconds: a binary that does not run must never become the current
/// version, however it got into a version directory.
///
/// The candidate is copied outside the layout first and the copy is
/// probed, never the candidate itself: a real lajush binary runs the
/// shim dispatch first (see [`shim`]), so probing it in place would run
/// the version the pointer already names and exit 0, and the check
/// would verify that version instead of the candidate — any executable
/// lajush binary would pass, including one whose own `--version`
/// handling is broken. The copy is removed again either way.
pub(crate) fn runs_version(candidate: &Path) -> Result<(), ProbeError> {
    // Probes are serialised in this process: two threads probing at
    // once can trip "Text file busy" on the spawn (the window is under
    // a millisecond after a copy — a 1 ms gap clears it — and it is
    // strictly intra-process), so only one probe's sweep, copy and
    // spawn runs at a time. Production probes are already serialised
    // by the swap lock; this is the test suite, and any future
    // concurrent caller, that needs it.
    let _probe = probe_lock();
    remove_stale_probe_dirs();
    let dir = probe_dir();
    let probe = dir.join(program_name());
    let outcome = (|| {
        std::fs::create_dir_all(&dir).map_err(|e| ProbeError::Infra(format!("cannot make {}: {e}", dir.display())))?;
        // The probe must be outside any install layout, or the shim
        // would answer for the copy: this holds by construction when
        // TMPDIR is hygienic, but a TMPDIR inside the install (or an
        // install prefix of /tmp) would break it, so it is checked
        // here and refused as a probe failure, not only in the test.
        if root_for(&probe).is_some() {
            return Err(ProbeError::Infra(format!("probe {} is inside an install layout", probe.display())));
        }
        #[cfg(unix)]
        {
            // The candidate's own mode decides: a staged binary
            // without an execute bit must be refused, not made
            // executable for the probe (the old unconditional 0o755
            // let a mode-644 candidate pass the gate and then fail
            // every real spawn). `fs::copy` below preserves the
            // candidate's permissions, so the probe runs with them.
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(candidate)
                .map_err(|e| ProbeError::Infra(format!("cannot read {}: {e}", candidate.display())))?
                .permissions()
                .mode();
            if mode & 0o111 == 0 {
                return Err(ProbeError::Refused(format!("{} is not executable", candidate.display())));
            }
        }
        std::fs::copy(candidate, &probe).map_err(|e| ProbeError::Infra(format!("cannot copy {} to probe it: {e}", candidate.display())))?;
        // The tag the candidate's directory names is what its
        // `--version` must report: a staged directory holding the
        // wrong version's binary would otherwise pass on exit 0.
        // (A dev build is the exception: see `is_dev_version_line`.)
        let expected = candidate.parent().and_then(|dir| dir.file_name()).and_then(|name| name.to_str()).and_then(expected_version_line);
        run_version(&probe, expected.as_deref()).map_err(ProbeError::Refused)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

/// The start of the `--version` line a binary staged under `tag` must
/// print (`lajush 0.0.9 (release,` or `lajush 0.0.8 (alpha 7,`): the
/// same shape as `crate::stamp::version_line`, derived from the tag
/// alone so this module stays self-contained. `None` when the tag is
/// not a release tag.
fn expected_version_line(tag: &str) -> Option<String> {
    if !is_release_tag(tag) {
        return None;
    }
    let rest = tag.strip_prefix('v')?;
    let (version, lane, build) = match rest.split_once('-') {
        None => (rest, "release", None),
        Some((version, suffix)) => {
            let (lane, build) = suffix.split_once('.')?;
            (version, lane, Some(build))
        }
    };
    Some(match build {
        None => format!("lajush {version} (release,"),
        Some(build) => format!("lajush {version} ({lane} {build},"),
    })
}

/// Whether `line` is a dev build's `--version` line (`lajush X.Y.Z (dev)`):
/// a dev build reports the Cargo version whatever tag directory it sits
/// in, so its version number can never be the tag's — the tag match in
/// [`run_version`] cannot apply to it, and the probe accepts it on the
/// strength of the line's shape alone (a binary that runs and answers
/// as lajush). A line that only looks dev-shaped (a short version, extra
/// text after `(dev)`) is not one, so it still falls under the tag match
/// and is refused.
fn is_dev_version_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("lajush ") else { return false };
    let Some((version, lane)) = rest.split_once(' ') else { return false };
    if lane != "(dev)" {
        return false;
    }
    let mut parts = version.split('.');
    let [Some(a), Some(b), Some(c)] = [parts.next(), parts.next(), parts.next()] else { return false };
    parts.next().is_none() && is_plain_number(a) && is_plain_number(b) && is_plain_number(c)
}

/// Runs `probe --version` and requires exit 0 within 10 seconds, and —
/// when the probe answers with a version line — that it names the
/// candidate's tag (`expected`): a staged directory holding the wrong
/// version's binary is refused instead of passing on exit 0 alone. A
/// dev build's line is the exception: it reports the Cargo version, not
/// the tag's, so it passes on its shape alone (see
/// [`is_dev_version_line`]). A probe that prints no version line (a
/// stand-in, or a binary that answers `--version` silently) is still
/// judged on exit 0 only.
fn run_version(probe: &Path, expected: Option<&str>) -> Result<(), String> {
    let mut command = Command::new(probe);
    command.arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    let mut child = spawn_version_probe(&mut command, probe)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let mut output = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    use std::io::Read as _;
                    let _ = stdout.read_to_string(&mut output);
                }
                if let Some(expected) = expected
                    && output.trim_start().starts_with("lajush ")
                    && !output.contains(expected)
                    && !is_dev_version_line(output.trim())
                {
                    return Err(format!("{} --version names the wrong version: {}", probe.display(), output.trim()));
                }
                return Ok(());
            }
            Ok(Some(status)) => return Err(format!("{} --version ended with {status}", probe.display())),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} did not answer --version within 10s", probe.display()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("cannot tell whether {} answered --version: {e}", probe.display())),
        }
    }
}

/// The in-process probe lock: at most one thread probes at a time
/// (see [`runs_version`]). A poisoned lock is still usable — the
/// critical section keeps no invariant a panic could corrupt (each
/// probe uses its own directory), so a panic in one probe must not
/// wedge every later one.
fn probe_lock() -> std::sync::MutexGuard<'static, ()> {
    static PROBE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    PROBE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Spawns `probe --version`, retrying when the exec fails with "Text
/// file busy": the kernel refuses the exec while any process holds the
/// file open for writing, and in the probe the only writers are this
/// process's own probe copies (and a forked child that inherited their
/// handle), which close within milliseconds — so a busy file is a
/// property of the moment, not of the candidate, and the spawn is
/// retried a few times before the candidate is refused. A file that
/// stays busy (a writer that does not go away) still fails, after a
/// bounded wait, and the error says how many attempts were made. Any
/// other spawn error fails at once: only a busy file is transient in
/// this sense.
fn spawn_version_probe(command: &mut Command, probe: &Path) -> Result<std::process::Child, String> {
    const ATTEMPTS: u32 = 5;
    let mut attempt = 0;
    loop {
        attempt += 1;
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < ATTEMPTS => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                return Err(if attempt > 1 {
                    format!("cannot run {} --version: {e} (after {attempt} attempts)", probe.display())
                } else {
                    format!("cannot run {} --version: {e}", probe.display())
                });
            }
        }
    }
}

/// Whether a lock or tmp file's owner process is alive, dead, or
/// cannot be told apart from a live one. Only `Dead` proves the
/// owner is gone (a zombie counts as dead: it will never run again);
/// a failure to tell is `Unknown`, never read as death.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerState {
    Alive,
    Dead,
    Unknown,
}

/// The state letter of a `/proc/<pid>/stat` line: the field after
/// the last `)`, since the command name in parentheses may itself
/// hold spaces and parentheses.
#[cfg(any(unix, test))]
fn proc_stat_state(text: &str) -> Option<char> {
    text.rsplit_once(") ")?.1.chars().next()
}

/// The state of process `pid` (see [`OwnerState`]).
pub(crate) fn owner_state(pid: u32) -> OwnerState {
    #[cfg(unix)]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(text) => match proc_stat_state(&text) {
                Some('Z' | 'X' | 'x') => OwnerState::Dead,
                Some(_) => OwnerState::Alive,
                None => OwnerState::Unknown,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && Path::new("/proc").is_dir() => OwnerState::Dead,
            Err(_) => OwnerState::Unknown,
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        // SAFETY: plain arguments; the handle is checked.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid) };
        if process.is_null() {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(code) if code == ERROR_ACCESS_DENIED as i32 => OwnerState::Alive,
                Some(code) if code == ERROR_INVALID_PARAMETER as i32 => OwnerState::Dead,
                _ => OwnerState::Unknown,
            };
        }
        // SAFETY: `process` is open until it is closed below, once.
        let waited = unsafe { WaitForSingleObject(process, 0) };
        // SAFETY: as above.
        unsafe { CloseHandle(process) };
        match waited {
            WAIT_OBJECT_0 => OwnerState::Dead,
            WAIT_TIMEOUT => OwnerState::Alive,
            _ => OwnerState::Unknown,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        OwnerState::Unknown
    }
}

/// A unique name beside a lock file, for moving it aside: the rename
/// is atomic, so only one stealer or releaser ever moves a given
/// lock file, and what was moved can be checked before it is deleted
/// or put back.
fn lock_trash_path(path: &Path, kind: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut trash = path.as_os_str().to_owned();
    trash.push(format!(".{kind}-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    PathBuf::from(trash)
}

/// Moves the token lock file at `path` aside and deletes it only when
/// it still holds `expected`; a lock that changed hands between the
/// read and the rename is put back instead of deleted. Only ever
/// called for a token whose owner is proven dead (or unknown and
/// untouched for over a minute), or for this guard's own token while
/// the OS lock below serializes every current release: displacing a
/// live successor's token could let a third process in while the
/// successor still held it (#25), so a live holder is waited for,
/// never displaced. Returns whether the way is clear to try again.
fn displace_lock(path: &Path, expected: &str, kind: &str) -> bool {
    let trash = lock_trash_path(path, kind);
    if std::fs::rename(path, &trash).is_err() {
        return false;
    }
    let held = std::fs::read_to_string(&trash).unwrap_or_default();
    if held.trim() != expected {
        // Not the lock that was read: put it back when the way is
        // free, and never delete it as if it were the stale one.
        let _ = std::fs::hard_link(&trash, path);
    }
    let _ = std::fs::remove_file(&trash);
    true
}

/// An OS advisory lock on a stable file that is never deleted
/// (`flock` on Unix, `LockFileEx` on Windows, through
/// `std::fs::File::try_lock`): the kernel releases it when the
/// holder's handle closes, however the holder ends — crash, kill, or
/// a zombie whose descriptors are already gone — so it can neither
/// go stale nor be stolen, and no rename dance can admit a second
/// holder beside the first (#25). Released when the guard drops.
pub(crate) struct FileLock {
    _file: std::fs::File,
}

/// Takes the OS lock on `path`, creating the file if needed and
/// waiting up to `wait` for another holder. `what` names the lock in
/// the timeout error. The file is left in place on release: deleting
/// it would let a waiter lock a fresh inode beside a holder of the
/// old one.
pub(crate) fn lock_file(path: &Path, wait: Duration, what: &str) -> Result<FileLock, String> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| format!("cannot lock {}: {e}", path.display()))?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(FileLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("cannot lock {}: {e}", path.display()));
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("another update holds {what} for over {} s; try again", wait.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// The swap lock for `root`, so two concurrent swaps cannot
/// interleave: without it, one swap's prune could delete the other
/// swap's target directory, leaving the pointer naming a version
/// that no longer exists, and the previous chain could skip a
/// version. Two locks are held together, in this order:
///
/// - the OS lock on `<root>/swap.oslock` (see [`FileLock`]), which
///   serializes every current release and is released by the kernel
///   however the holder ends, a zombie included (#25);
/// - the token file `<root>/swap.lock` holding `pid-token`, which
///   earlier releases take alone: holding it too keeps an earlier
///   release mid-swap and a current one from interleaving across an
///   upgrade. A token left by a dead (or zombie) earlier holder is
///   taken away at once, one whose owner cannot be told apart from
///   a live process only once untouched for over a minute, and a
///   proven-live holder is waited for, never displaced.
///
/// The token is removed when the guard drops, before the OS lock is
/// released, so no acquirer can see the token free while this guard
/// still counts as the holder.
pub(crate) struct SwapLock {
    path: PathBuf,
    pid: u32,
    /// Unique to this acquisition (a process-wide counter): the token
    /// file holds `pid-token`, and drop removes it only when it still
    /// holds this token. A pid alone is not enough — two threads of
    /// one process share a pid, so a holder's drop could otherwise
    /// delete a successor thread's token.
    token: u64,
    /// The OS lock, released after the token on drop. `None` only in
    /// the test that builds a foreign guard by hand.
    os: Option<FileLock>,
}

impl SwapLock {
    fn held(&self) -> String {
        format!("{}-{}", self.pid, self.token)
    }

    /// Whether this acquisition still holds the swap lock: the OS
    /// lock cannot be taken over while the guard lives, and the
    /// token file still names this acquisition. The fencing check
    /// before a swap commits.
    pub(crate) fn owned(&self) -> bool {
        self.os.is_some()
            && std::fs::read_to_string(&self.path).ok().is_some_and(|held| held.trim() == self.held())
    }
}

impl Drop for SwapLock {
    fn drop(&mut self) {
        // Only remove the token when it is still ours, and do it
        // while the OS lock is still held, so the next acquirer
        // (serialized by that lock) cannot claim the token and then
        // find this guard still counted as holder.
        displace_lock(&self.path, &self.held(), "release");
        drop(self.os.take());
    }
}

/// Takes the swap lock for `root`, waiting up to 30 s for another
/// swap to finish.
pub(crate) fn lock_swap(root: &Path) -> Result<SwapLock, String> {
    lock_swap_wait(root, Duration::from_secs(30))
}

/// [`lock_swap`] with the wait given, for tests.
pub(crate) fn lock_swap_wait(root: &Path, wait: Duration) -> Result<SwapLock, String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = root.join("swap.lock");
    let pid = std::process::id();
    let token = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let deadline = Instant::now() + wait;
    // The OS lock first: it serializes every current release, so the
    // token claim below races only an earlier release, whose live
    // holder is waited for and whose dead one is taken away.
    let os = lock_file(&root.join("swap.oslock"), wait, &path.display().to_string())?;
    loop {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                use std::io::Write as _;
                if let Err(e) = file.write_all(format!("{pid}-{token}").as_bytes()) {
                    drop(file);
                    let held = std::fs::read_to_string(&path).unwrap_or_default();
                    displace_lock(&path, held.trim(), "release");
                    return Err(format!("cannot lock {}: {e}", path.display()));
                }
                return Ok(SwapLock { path, pid, token, os: Some(os) });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot lock {}: {e}", path.display())),
        }
        let held = std::fs::read_to_string(&path).unwrap_or_default();
        let owner = held.trim().split('-').next().and_then(|owner| owner.parse::<u32>().ok());
        let stale = match owner.map(owner_state) {
            Some(OwnerState::Dead) => true,
            Some(OwnerState::Alive) => false,
            // No owner to read, or one that cannot be told apart
            // from a live process: only age proves it stale.
            _ => std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > Duration::from_secs(60))),
        };
        if stale && displace_lock(&path, held.trim(), "steal") {
            continue;
        }
        if Instant::now() >= deadline {
            return Err(format!("another update holds {} for over {} s; try again", path.display(), wait.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Makes `tag` the current version in `root`: the previous version is
/// kept for rollback, and the pointer swap is atomic (see the module
/// docs). Returns whether the pointer moved, and the tag it named before.
/// A version whose binary is missing, empty, or does not answer
/// `--version` is refused and the pointer is left as it was.
///
/// A swap to the version already current returns at once without
/// the lock and without a probe. Other swaps are serialized by the
/// swap lock, and the target is re-validated
/// just before the pointer moves, so a concurrent swap or prune cannot
/// leave the pointer naming a deleted version. The pointer is written
/// before the previous file: if the process dies between the two, the
/// previous file still names a real older version (or nothing), never
/// the version the pointer just left, so rollback keeps working instead
/// of erroring "already the current version"; a previous write that
/// fails after the pointer moved is warned about, not fatal, because
/// the swap itself has happened. A losing swap to a different version
/// fails cleanly ("no installed binary": the winner's prune took its
/// target) and the version is re-staged on the next check.
pub(crate) fn swap_to(root: &Path, tag: &str) -> Result<(bool, Option<String>), SwapError> {
    if !valid_tag(tag) {
        return Err(SwapError::Other(format!("{tag:?} is not a version tag")));
    }
    let target = version_exe(root, tag);
    let usable = || std::fs::metadata(&target).is_ok_and(|m| m.is_file() && m.len() > 0);
    // Already current: return without taking the swap lock (#25). A
    // current version with no usable binary still errors, as it did
    // under the lock, and no probe runs either way.
    if read_pointer(root).as_deref() == Some(tag) {
        if usable() {
            return Ok((false, Some(tag.to_owned())));
        }
        return Err(SwapError::Gone(format!("no installed binary for {tag} in {}", root.display())));
    }
    let lock = lock_swap(root).map_err(SwapError::Other)?;
    if !usable() {
        return Err(SwapError::Gone(format!("no installed binary for {tag} in {}", root.display())));
    }
    let old = read_pointer(root);
    if old.as_deref() == Some(tag) {
        // Another swap moved the pointer here while this one waited
        // for the lock: the move wanted is already done.
        return Ok((false, old));
    }
    runs_version(&target)?;
    // Re-validate just before the pointer moves: a concurrent prune or
    // delete may have taken the target away since the probe, and a
    // holder displaced by a steal must not commit over its successor.
    if !usable() {
        return Err(SwapError::Gone(format!("{tag} disappeared from {} before the swap", root.display())));
    }
    if !lock.owned() {
        return Err(SwapError::Other(format!("the swap lock in {} was taken over; try again", root.display())));
    }
    write_tag_file(&pointer_path(root), tag).map_err(|e| SwapError::Other(format!("cannot point {} at {tag}: {e}", root.display())))?;
    match &old {
        Some(old) => {
            if let Err(e) = write_tag_file(&previous_path(root), old) {
                eprintln!("lajush: cannot keep the previous version in {}: {e}", root.display());
            }
        }
        // No pointer before: a previous file from an earlier install
        // would name a version that may no longer exist; drop it.
        None => {
            let _ = std::fs::remove_file(previous_path(root));
        }
    }
    // Prune only while the lock is still this swap's: a successor
    // that took it over prunes for itself.
    if lock.owned() {
        prune(root);
    }
    Ok((true, old))
}

/// Puts the previous version back as the current one, keeping the version
/// it replaces as the new previous, so a second rollback goes forward
/// again. Fails, leaving the pointer as it was, when no previous version
/// is kept or it does not run. Succeeds without moving when the previous
/// version is already current: two rollbacks racing read the same
/// previous version, and the loser finds the winner already moved the
/// pointer to it — that is the move it wanted, not a failure (erroring
/// here made one of eight parallel rollbacks fail spuriously).
pub fn rollback(root: &Path) -> Result<String, String> {
    let Some(previous) = read_previous(root) else {
        return Err(format!("no previous version is kept in {}", root.display()));
    };
    // `swap_to` reports whether the pointer moved; an already-current
    // target is a success, not an error — see above.
    let (_changed, _) = swap_to(root, &previous).map_err(String::from)?;
    Ok(previous)
}

/// Whether `tag` reads as a release tag (`v1.2.3`, `v1.2.3-alpha.7`):
/// the same grammar as `crate::stamp::Release::from_tag` (a `v`,
/// three dot-separated numbers with no leading zeros, and on a lane
/// `-alpha.N` or `-beta.N`). Kept in step with that function by the
/// tag table in the tests below; it fails closed, so a tag it does not
/// recognise is left on disk, never deleted.
fn is_release_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else { return false };
    let (version, lane, build) = match rest.split_once('-') {
        None => (rest, None, None),
        Some((version, suffix)) => {
            let Some((lane, build)) = suffix.split_once('.') else { return false };
            (version, Some(lane), Some(build))
        }
    };
    let mut parts = version.split('.');
    let [Some(a), Some(b), Some(c)] = [parts.next(), parts.next(), parts.next()] else { return false };
    if parts.next().is_some() || !(is_plain_number(a) && is_plain_number(b) && is_plain_number(c)) {
        return false;
    }
    match (lane, build) {
        (None, None) => true,
        (Some(lane), Some(build)) => matches!(lane, "alpha" | "beta") && is_plain_number(build),
        _ => false,
    }
}

/// A decimal number with no sign and no leading zeros (other than `0`
/// itself): the number rule `crate::stamp` uses in release tags.
fn is_plain_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && !(text.len() > 1 && text.starts_with('0'))
}

/// Takes away version directories in `root` that are neither the current
/// nor the previous version. Best effort: a directory still in use (a
/// running process on Windows) is left for the next prune. Only
/// directories that read as release tags are removed, so a stray
/// directory (a `notes` folder, say) is left alone; and nothing is
/// removed when the pointer cannot be read, since then nothing is
/// known to be safe to delete.
pub fn prune(root: &Path) {
    sweep_stale_pointer_tmps(root);
    let Some(pointer) = read_pointer(root) else { return };
    let keep: Vec<String> = [Some(pointer), read_previous(root)].into_iter().flatten().collect();
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if is_release_tag(name) && entry.file_type().map(|t| t.is_dir()).unwrap_or(false) && !keep.iter().any(|k| k == name) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The launcher's path for a root: `<prefix>/bin/lajush[.exe]` for
/// `<prefix>/lib/lajush`. `None` when the root has no such prefix.
pub fn launcher_path_for_root(root: &Path) -> Option<PathBuf> {
    let prefix = root.parent()?.parent()?;
    Some(prefix.join("bin").join(program_name()))
}

/// The stable path clients should run: the launcher, when `exe` is in the
/// versioned layout (a versioned binary or the launcher itself), else
/// `exe` itself (a single-file install or a build from source).
pub fn launcher_for(exe: &Path) -> PathBuf {
    root_for(exe).and_then(|root| launcher_path_for_root(&root)).unwrap_or_else(|| exe.to_path_buf())
}

/// Puts a copy of the launcher in place as `dst` (a `bash` or `sh` proxy
/// beside it): a hard link when the volume allows it, else a copy.
/// Returns whether it wrote one. A file already there with the launcher's
/// bytes is already a proxy and is left alone; a file with other bytes is
/// someone else's and is left alone too. An error says why it could not
/// be written.
pub fn ensure_proxy(dst: &Path, launcher: &Path) -> Result<bool, String> {
    let launcher_bytes = std::fs::read(launcher).map_err(|e| format!("cannot read {}: {e}", launcher.display()))?;
    match std::fs::read(dst) {
        Ok(bytes) if bytes == launcher_bytes => Ok(false),
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match link_or_copy(launcher, dst) {
            Ok(()) => Ok(true),
            // Another process put a file there in the meantime (the
            // read-then-link race): whatever it is — the launcher's
            // bytes or someone else's — it is left alone.
            Err(link_err) => match std::fs::read(dst) {
                Ok(_) => Ok(false),
                Err(_) => Err(format!("cannot put a launcher copy at {}: {link_err}", dst.display())),
            },
        },
        // An unreadable file is left alone and reported, not deleted:
        // the old catch-all unlinked it and put a launcher copy in its
        // place, although the doc promises a foreign file is left alone.
        Err(e) => Err(format!("cannot read {}: {e}; leaving it alone", dst.display())),
    }
}

/// A hard link from `src` to `dst` when the volume allows it, else a copy.
/// `dst` must not already exist: the copy is made with `create_new`,
/// so a file that appears there in the meantime is never truncated,
/// and it takes `src`'s permissions (a program copy stays executable).
/// A copy that fails part-way leaves nothing at `dst`: a partial file
/// there would read as a foreign file to [`ensure_proxy`], which would
/// accept it silently and never repair it.
pub fn link_or_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => {
            let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(dst)?;
            let result = (|| {
                let mut input = std::fs::File::open(src)?;
                std::io::copy(&mut input, &mut out)?;
                let permissions = std::fs::metadata(src)?.permissions();
                std::fs::set_permissions(dst, permissions)?;
                Ok::<(), std::io::Error>(())
            })();
            if let Err(e) = result {
                // Only this call's file is removed: `create_new` above
                // is what put it there, so nothing of another
                // process's can be at `dst` now.
                let _ = std::fs::remove_file(dst);
                return Err(e);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lajush_layout_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("lib").join("lajush")).unwrap();
        dir
    }

    fn root(dir: &Path) -> PathBuf {
        dir.join("lib").join("lajush")
    }

    /// A stand-in binary that answers `--version`: a copy of /bin/true
    /// under the program's name.
    #[cfg(unix)]
    fn stand_in(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::copy("/bin/true", dir.join(program_name())).unwrap();
    }

    #[test]
    fn only_plain_tags_name_a_version() {
        for good in ["v0.0.8", "v0.0.1-alpha.7", "v1.20.3-beta.70", "dev"] {
            assert!(valid_tag(good), "{good}");
        }
        for bad in [
            "", ".", "..", "../etc", "a/b", "a\\b", "a\0b", "v 1", "v0.0.8/", "current", "Current", "previous", "...", "v0.0.8.", "CON",
            "nul", "COM1", "LPT9",
        ] {
            assert!(!valid_tag(bad), "{bad:?}");
        }
    }

    /// A pointer with a leading byte-order mark still reads: an editor
    /// that saves one must not brick the layout.
    #[test]
    fn a_bom_pointer_still_reads() {
        let dir = prefix("bom");
        let root = root(&dir);
        std::fs::write(pointer_path(&root), "\u{feff}v0.0.8\n").unwrap();
        assert_eq!(read_pointer(&root), Some("v0.0.8".to_owned()));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Only release tags count for pruning: the grammar matches
    /// `stamp::Release::from_tag` (a `v`, three numbers, `-alpha.N`
    /// or `-beta.N` on a lane).
    #[test]
    fn only_release_tags_are_pruned() {
        for good in ["v0.0.8", "v0.0.1-alpha.7", "v1.20.3-beta.70"] {
            assert!(is_release_tag(good), "{good}");
        }
        for bad in [
            "notes",
            "dev",
            "current",
            "v1.2",
            "v01.2.3",
            "v0.0.8.",
            "v0.0.8-gamma.1",
            "v0.0.8-alpha",
            "v0.0.8-alpha.01",
            "v0.0.8-alpha.7.8",
        ] {
            assert!(!is_release_tag(bad), "{bad}");
        }
    }

    /// Pruning leaves a non-release directory alone, and deletes
    /// nothing at all when the pointer cannot be read.
    #[test]
    fn pruning_leaves_non_release_dirs_and_refuses_a_bad_pointer() {
        let dir = prefix("prune_scope");
        let root = root(&dir);
        std::fs::create_dir_all(version_dir(&root, "notes")).unwrap();
        std::fs::create_dir_all(version_dir(&root, "v0.0.7")).unwrap();
        std::fs::create_dir_all(version_dir(&root, "v0.0.8")).unwrap();
        std::fs::write(pointer_path(&root), "v0.0.8").unwrap();
        std::fs::write(previous_path(&root), "v0.0.7").unwrap();
        prune(&root);
        assert!(version_dir(&root, "notes").exists(), "a non-release directory is left alone");
        assert!(version_dir(&root, "v0.0.7").exists());
        assert!(version_dir(&root, "v0.0.8").exists());
        std::fs::write(pointer_path(&root), "!!!not-a-tag").unwrap();
        std::fs::create_dir_all(version_dir(&root, "v0.0.9")).unwrap();
        prune(&root);
        assert!(version_dir(&root, "v0.0.9").exists(), "a bad pointer prunes nothing");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A hardlinked launcher is the current binary's bytes under another
    /// name, but not under its own name: the shim execs it into the
    /// versioned binary, so the process runs from a path that names its
    /// version. A core's exe path is how the relay's pickup is proven
    /// (the e2e driver reads it from /proc), and a core that kept
    /// running from the launcher would name no version at all — the
    /// same-file shortcut used to leave it there, so the driver failed
    /// its "relay's core runs from the OLD version" check although the
    /// core answered on the old version.
    #[test]
    #[cfg(unix)]
    fn a_hardlinked_launcher_shims_to_the_versioned_binary() {
        let dir = prefix("hardlink");
        let root = root(&dir);
        stand_in(&version_dir(&root, "v0.0.8"));
        std::fs::write(pointer_path(&root), "v0.0.8").unwrap();
        let launcher = dir.join("bin").join(program_name());
        std::fs::hard_link(version_exe(&root, "v0.0.8"), &launcher).unwrap();
        assert_eq!(
            shim_target(&launcher, None),
            Some((version_exe(&root, "v0.0.8"), None)),
            "a hard link runs from the versioned binary, not the launcher"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_root_is_found_from_a_versioned_binary_and_from_a_launcher() {
        let dir = prefix("root_for");
        let root = root(&dir);
        std::fs::write(pointer_path(&root), "v0.0.8\n").unwrap();
        let versioned = version_exe(&root, "v0.0.8");
        let launcher = dir.join("bin").join(program_name());
        assert_eq!(root_for(&versioned), Some(root.clone()));
        assert_eq!(root_for(&launcher), Some(root.clone()));
        // A stale versioned binary is still in the layout.
        assert_eq!(root_for(&version_exe(&root, "v0.0.7")), Some(root.clone()));
        assert_eq!(root_for(&std::env::temp_dir().join("lajush")), None);
        // Outside the prefix entirely: neither derivation finds a root.
        // (An executable in another folder directly under the same prefix
        // does find it through the launcher derivation, by design.)
        let outside = std::env::temp_dir().join(format!("lajush_layout_outside_{}", std::process::id())).join(program_name());
        assert_eq!(root_for(&outside), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The pointer decides, and a missing or bad pointer falls back (no
    /// target), so the process runs as itself.
    #[test]
    fn the_pointer_names_the_version_a_process_runs_as() {
        let dir = prefix("shim_target");
        let root = root(&dir);
        let v8 = version_exe(&root, "v0.0.8");
        let v9 = version_exe(&root, "v0.0.9");
        std::fs::create_dir_all(v8.parent().unwrap()).unwrap();
        std::fs::create_dir_all(v9.parent().unwrap()).unwrap();
        std::fs::write(&v8, b"v8").unwrap();
        std::fs::write(&v9, b"v9").unwrap();
        let launcher = dir.join("bin").join(program_name());
        std::fs::write(&launcher, b"launcher").unwrap();
        std::fs::write(pointer_path(&root), "v0.0.8\n").unwrap();
        assert_eq!(shim_target(&v8, None), None, "already the current version");
        assert_eq!(shim_target(&v9, None), Some((v8.clone(), None)));
        assert_eq!(shim_target(&launcher, None), Some((v8.clone(), None)));
        std::fs::write(pointer_path(&root), "v0.0.9").unwrap();
        assert_eq!(shim_target(&v8, None), Some((v9.clone(), None)));
        std::fs::write(pointer_path(&root), "v9.9.9").unwrap();
        assert_eq!(shim_target(&v8, None), None, "no such version: run as itself");
        std::fs::remove_file(pointer_path(&root)).unwrap();
        assert_eq!(shim_target(&v8, None), None, "no pointer: run as itself");
        // A version directory with no copy under the invoked name falls
        // back to the program binary, with the shell's name first.
        std::fs::create_dir_all(version_dir(&root, "v0.0.10")).unwrap();
        std::fs::write(version_exe(&root, "v0.0.10"), b"v10").unwrap();
        std::fs::write(pointer_path(&root), "v0.0.10").unwrap();
        let bash = dir.join("bin").join("bash");
        std::fs::write(&bash, b"bash").unwrap();
        assert_eq!(shim_target(&bash, Some("bash")), Some((version_exe(&root, "v0.0.10"), Some("bash".to_owned()))));
        assert_eq!(shim_target(&bash, None), Some((version_exe(&root, "v0.0.10"), None)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A swap keeps the previous version, refuses a version that does not
    /// run, and rolls back (twice: a second rollback goes forward again).
    #[test]
    #[cfg(unix)]
    fn a_swap_keeps_the_previous_version_and_rolls_back() {
        let dir = prefix("swap");
        let root = root(&dir);
        stand_in(&version_dir(&root, "v0.0.8"));
        stand_in(&version_dir(&root, "v0.0.9"));
        std::fs::write(pointer_path(&root), "v0.0.8").unwrap();
        assert_eq!(swap_to(&root, "v0.0.9"), Ok((true, Some("v0.0.8".to_owned()))));
        assert_eq!(read_pointer(&root), Some("v0.0.9".to_owned()));
        assert_eq!(read_previous(&root), Some("v0.0.8".to_owned()));
        assert_eq!(swap_to(&root, "v0.0.9"), Ok((false, Some("v0.0.9".to_owned()))));
        assert_eq!(rollback(&root), Ok("v0.0.8".to_owned()));
        assert_eq!(read_pointer(&root), Some("v0.0.8".to_owned()));
        assert_eq!(read_previous(&root), Some("v0.0.9".to_owned()));
        assert_eq!(rollback(&root), Ok("v0.0.9".to_owned()), "a second rollback goes forward again");
        // A version directory with no binary is refused, pointer untouched.
        std::fs::create_dir_all(version_dir(&root, "v0.0.10")).unwrap();
        assert!(swap_to(&root, "v0.0.10").is_err());
        assert_eq!(read_pointer(&root), Some("v0.0.9".to_owned()));
        // A binary that does not answer --version is refused too.
        std::fs::create_dir_all(version_dir(&root, "v0.0.11")).unwrap();
        std::fs::write(version_exe(&root, "v0.0.11"), b"not a program").unwrap();
        assert!(swap_to(&root, "v0.0.11").is_err());
        assert_eq!(read_pointer(&root), Some("v0.0.9".to_owned()));
        // No previous version kept: rollback fails and leaves the pointer.
        let _ = std::fs::remove_file(previous_path(&root));
        assert!(rollback(&root).is_err());
        assert_eq!(read_pointer(&root), Some("v0.0.9".to_owned()));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Two swaps racing from the same version cannot leave the pointer
    /// naming a deleted version, nor skip a version for rollback: the
    /// swap lock serializes them, so the second swap reads the first
    /// one's pointer as its previous — or fails cleanly because the
    /// winner's prune took its target (then the version is re-staged
    /// on the next check). Either way the pointer and the previous
    /// version name directories still on disk, every round.
    #[test]
    #[cfg(unix)]
    fn concurrent_swaps_leave_no_dangling_pointer() {
        let dir = prefix("swap_race");
        let root = root(&dir);
        for _ in 0..40 {
            stand_in(&version_dir(&root, "v0.0.8"));
            stand_in(&version_dir(&root, "v0.0.9"));
            stand_in(&version_dir(&root, "v0.0.10"));
            std::fs::write(pointer_path(&root), "v0.0.8").unwrap();
            let _ = std::fs::remove_file(previous_path(&root));
            std::thread::scope(|s| {
                s.spawn(|| swap_to(&root, "v0.0.9"));
                s.spawn(|| swap_to(&root, "v0.0.10"));
            });
            let pointer = read_pointer(&root).expect("a pointer");
            let previous = read_previous(&root).expect("a previous version");
            assert_ne!(pointer, "v0.0.8", "at least one swap moved the pointer");
            assert!(version_dir(&root, &pointer).exists(), "pointer {pointer} names a version still on disk");
            assert!(version_dir(&root, &previous).exists(), "previous {previous} is still on disk");
            assert_ne!(pointer, previous);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A holder's drop removes only a lock still holding its own token:
    /// a guard built with another token (a successor's lock, taken
    /// after this one was released) leaves the file alone.
    #[test]
    fn a_lock_drop_removes_only_its_own_acquisition() {
        let dir = prefix("lock_token");
        let root = root(&dir);
        let path = root.join("swap.lock");
        let guard = lock_swap(&root).unwrap();
        assert!(path.exists());
        let foreign = SwapLock { path: path.clone(), pid: std::process::id(), token: guard.token + 1000, os: None };
        drop(foreign);
        assert!(path.exists(), "a foreign drop leaves the lock in place");
        drop(guard);
        assert!(!path.exists(), "the holder's own drop removes it");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A copy that fails leaves no partial file at the destination:
    /// a missing source fails after the destination was created, and
    /// the empty file is taken away again instead of standing in for
    /// a launcher copy.
    #[test]
    fn a_failed_copy_leaves_no_partial_file() {
        let dir = prefix("link_copy_fail");
        let dst = dir.join("bin").join("lajush");
        let missing = dir.join("no-such-file");
        assert!(link_or_copy(&missing, &dst).is_err());
        assert!(!dst.exists(), "no partial file is left behind");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A probe sweeps away a dead process's probe directory: a probe
    /// left behind by a crash does not litter /tmp forever.
    #[test]
    #[cfg(unix)]
    fn a_probe_sweeps_away_a_dead_process_probe_dir() {
        let stale = std::env::temp_dir().join("lajush-probe-3999999999-0");
        let _ = std::fs::remove_dir_all(&stale);
        std::fs::create_dir_all(&stale).unwrap();
        assert!(runs_version(std::path::Path::new("/bin/true")).is_ok());
        assert!(!stale.exists(), "the dead owner's probe directory is gone");
    }

    /// A staged candidate without an execute bit is refused: the
    /// probe must not chmod it into passing.
    #[test]
    #[cfg(unix)]
    fn a_non_executable_candidate_is_refused() {
        let dir = prefix("probe_noexec");
        let root = root(&dir);
        let candidate = version_exe(&root, "v0.0.9");
        std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
        std::fs::write(&candidate, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(runs_version(&candidate).is_err(), "a mode-644 candidate does not run");
        assert!(swap_to(&root, "v0.0.9").is_err(), "and so is never swapped to");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Two threads writing the pointer at once never corrupt it: each
    /// write uses its own tmp file, so the pointer always names one
    /// whole tag or the other, never an interleave of the two.
    #[test]
    fn concurrent_pointer_writes_never_corrupt_the_pointer() {
        let dir = prefix("pointer_race");
        let root = root(&dir);
        for _ in 0..40 {
            std::fs::write(pointer_path(&root), "v0.0.8").unwrap();
            std::thread::scope(|s| {
                s.spawn(|| write_pointer(&root, "v0.0.9").unwrap());
                s.spawn(|| write_pointer(&root, "v0.0.10").unwrap());
            });
            let pointer = read_pointer(&root).expect("a pointer");
            assert!(pointer == "v0.0.9" || pointer == "v0.0.10", "pointer {pointer} is a whole tag");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A staged directory holding the wrong version's binary is
    /// refused even though it exits 0: its `--version` must name the
    /// tag of the directory it sits in.
    #[test]
    #[cfg(unix)]
    fn a_wrong_version_binary_is_refused_by_its_version_line() {
        let dir = prefix("probe_wrongver");
        let root = root(&dir);
        let candidate = version_exe(&root, "v0.0.9");
        std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&candidate, "#!/bin/sh\necho 'lajush 0.0.8 (release, deadbee)'\n").unwrap();
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(runs_version(&candidate).is_err(), "the wrong version's binary does not pass");
        std::fs::write(&candidate, "#!/bin/sh\necho 'lajush 0.0.9 (release, deadbee)'\n").unwrap();
        assert!(runs_version(&candidate).is_ok(), "the right version's binary passes");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A dev build's `--version` line passes the probe whatever tag it
    /// sits under: it reports the Cargo version, not the tag's, so the
    /// tag match cannot apply to it — the probe accepts it on the
    /// line's shape alone. A dev-shaped line that is not exactly a dev
    /// line is still refused, as a release line naming the wrong
    /// version is (see the test above).
    #[test]
    #[cfg(unix)]
    fn a_dev_build_passes_the_probe_under_any_tag() {
        let dir = prefix("probe_dev");
        let root = root(&dir);
        let candidate = version_exe(&root, "v0.0.9");
        std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&candidate, "#!/bin/sh\necho 'lajush 0.0.8 (dev)'\n").unwrap();
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(runs_version(&candidate).is_ok(), "a dev 0.0.8 binary under v0.0.9 passes");
        assert!(swap_to(&root, "v0.0.9").is_ok(), "and so is swapped to");
        std::fs::write(&candidate, "#!/bin/sh\necho 'lajush 0.0.8 (dev) extra'\n").unwrap();
        assert!(runs_version(&candidate).is_err(), "extra text after (dev) is not a dev line");
        std::fs::write(&candidate, "#!/bin/sh\necho 'lajush 0.8 (dev)'\n").unwrap();
        assert!(runs_version(&candidate).is_err(), "a two-part version is not a dev line");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Two rollbacks racing the same previous version converge: the
    /// loser finds the pointer already on its target and succeeds
    /// instead of erroring "already the current version" (S13).
    #[test]
    #[cfg(unix)]
    fn a_rollback_to_the_current_version_succeeds() {
        let dir = prefix("rollback_same");
        let root = root(&dir);
        stand_in(&version_dir(&root, "v0.0.8"));
        stand_in(&version_dir(&root, "v0.0.9"));
        std::fs::write(pointer_path(&root), "v0.0.9").unwrap();
        std::fs::write(previous_path(&root), "v0.0.8").unwrap();
        assert_eq!(rollback(&root), Ok("v0.0.8".to_owned()));
        assert_eq!(read_pointer(&root), Some("v0.0.8".to_owned()));
        assert_eq!(read_previous(&root), Some("v0.0.9".to_owned()));
        // The loser of the race read the same previous version before
        // the winner swapped: put it back and roll back again.
        std::fs::write(previous_path(&root), "v0.0.8").unwrap();
        assert_eq!(rollback(&root), Ok("v0.0.8".to_owned()), "already current is a success, not an error");
        assert_eq!(read_pointer(&root), Some("v0.0.8".to_owned()));
        assert_eq!(read_previous(&root), Some("v0.0.8".to_owned()), "nothing moved");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A probe spawn that lands while the probe file is still open for
    /// writing is retried, not refused: the kernel answers "Text file
    /// busy" while any write handle to the file is open, and the
    /// handle here (another thread's in-flight copy, or a forked
    /// child that inherited it) closes within milliseconds. The
    /// holder signals once the file is open, so the first attempt is
    /// guaranteed to hit the busy file, and lets go after 25 ms, so
    /// a later attempt succeeds; without the retry this test fails.
    #[test]
    #[cfg(unix)]
    fn a_transient_text_file_busy_on_the_probe_spawn_is_retried() {
        let dir = prefix("probe_busy");
        let probe = dir.join(program_name());
        std::fs::copy("/bin/true", &probe).unwrap();
        let (open, opened) = std::sync::mpsc::channel::<()>();
        let held = probe.clone();
        let holder = std::thread::spawn(move || {
            let _held = std::fs::OpenOptions::new().write(true).open(&held).unwrap();
            open.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(25));
        });
        opened.recv().unwrap();
        assert!(run_version(&probe, None).is_ok(), "a transient Text file busy is retried, not refused");
        holder.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Concurrent probes never trip "Text file busy": probes are
    /// serialised in-process, so no thread's spawn lands while
    /// another thread's copy still holds a probe file open. Before
    /// the serialisation this shape (4 threads x 50 probes) busied
    /// 3-9 times per 200 probes in 10/10 runs.
    #[test]
    #[cfg(unix)]
    fn concurrent_probes_never_hit_text_file_busy() {
        let dir = prefix("probe_race");
        let root = root(&dir);
        stand_in(&version_dir(&root, "v0.0.8"));
        let candidate = version_exe(&root, "v0.0.8");
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..50 {
                        if let Err(e) = runs_version(&candidate) {
                            let message: String = e.into();
                            panic!("a concurrent probe failed: {message}");
                        }
                    }
                });
            }
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A swap candidate is probed with the shim disabled: a stand-in
    /// that answers `--version` only when run from inside the layout
    /// (as the shim would run the version the pointer already names,
    /// which is healthy) and fails outside it must be refused — probing
    /// the candidate in place would let it through. The probe path
    /// itself is outside any layout, so the shim cannot rescue it.
    #[test]
    #[cfg(unix)]
    fn a_swap_candidate_is_probed_with_the_shim_disabled() {
        let dir = prefix("probe_shim");
        let root = root(&dir);
        stand_in(&version_dir(&root, "v0.0.8"));
        std::fs::write(pointer_path(&root), "v0.0.8").unwrap();
        let probe = probe_dir();
        assert_eq!(root_for(&probe.join(program_name())), None, "the probe is outside any layout");
        let bad = version_dir(&root, "v0.0.9");
        std::fs::create_dir_all(&bad).unwrap();
        let candidate = version_exe(&root, "v0.0.9");
        std::fs::write(&candidate, "#!/bin/sh\ncase \"$0\" in *lib/lajush*) exit 0;; *) exit 1;; esac\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(runs_version(&candidate).is_err(), "the copy is probed outside the layout, where no shim runs");
        assert!(swap_to(&root, "v0.0.9").is_err());
        assert_eq!(read_pointer(&root), Some("v0.0.8".to_owned()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pruning_keeps_only_the_current_and_previous_versions() {
        let dir = prefix("prune");
        let root = root(&dir);
        for tag in ["v0.0.7", "v0.0.8", "v0.0.9"] {
            std::fs::create_dir_all(version_dir(&root, tag)).unwrap();
        }
        std::fs::write(pointer_path(&root), "v0.0.9").unwrap();
        std::fs::write(previous_path(&root), "v0.0.8").unwrap();
        prune(&root);
        assert!(!version_dir(&root, "v0.0.7").exists());
        assert!(version_dir(&root, "v0.0.8").exists());
        assert!(version_dir(&root, "v0.0.9").exists());
        assert!(pointer_path(&root).exists() && previous_path(&root).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A swap-lock holder that is a zombie is dead: its lock is stolen
    /// at once, not only once it has been untouched for over 60 s (#25).
    #[test]
    #[cfg(unix)]
    fn a_zombie_lock_holder_is_dead_and_its_lock_is_stolen() {
        let dir = prefix("zombie_lock");
        let root = root(&dir);
        let mut child = std::process::Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        let pid = child.id();
        let stat = format!("/proc/{pid}/stat");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state =
                std::fs::read_to_string(&stat).ok().and_then(|text| text.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            if state == Some('Z') {
                break;
            }
            assert!(Instant::now() < deadline, "the child never became a zombie (state {state:?})");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::write(root.join("swap.lock"), format!("{pid}-999")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let held_root = root.clone();
        std::thread::spawn(move || {
            let _ = tx.send(lock_swap(&held_root).map(|guard| guard.token));
        });
        let stolen = rx.recv_timeout(Duration::from_secs(5));
        let _ = child.wait();
        assert!(matches!(stolen, Ok(Ok(_))), "a zombie's lock is stolen at once: {stolen:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The swap lock is one holder at a time, deterministically: a
    /// second acquirer times out while the first holds it and gets it
    /// once the first drops it, and a live holder of the old token
    /// lock alone (an earlier release mid-swap) is waited for, never
    /// displaced (#25: renaming a successor's token lock aside could
    /// let a third process in while the successor still held it).
    #[test]
    fn the_swap_lock_admits_one_holder_at_a_time() {
        let dir = prefix("swap_lock_one_holder");
        let root = root(&dir);
        let first = lock_swap(&root).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let held_root = root.clone();
        std::thread::spawn(move || {
            let _ = tx.send(lock_swap_wait(&held_root, Duration::from_millis(300)).is_err());
        });
        assert!(rx.recv_timeout(Duration::from_secs(5)).expect("the second acquirer answers"), "no second holder while the first holds");
        drop(first);
        let second = lock_swap_wait(&root, Duration::from_secs(5)).expect("the lock frees on drop");
        drop(second);
        // An earlier release holds only the token lock: its live
        // holder is respected until the token goes away.
        std::fs::write(root.join("swap.lock"), format!("{}-999", std::process::id())).unwrap();
        assert!(lock_swap_wait(&root, Duration::from_millis(300)).is_err(), "a live token holder is not displaced");
        std::fs::remove_file(root.join("swap.lock")).unwrap();
        let third = lock_swap_wait(&root, Duration::from_secs(5)).expect("the lock is free once the token is gone");
        drop(third);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A swap to the version already current returns without taking
    /// the swap lock, and a current version with no binary still
    /// errors without it (#25).
    #[test]
    #[cfg(unix)]
    fn a_swap_to_the_current_version_takes_no_lock() {
        let dir = prefix("swap_current_no_lock");
        let root = root(&dir);
        stand_in(&version_dir(&root, "v0.0.8"));
        std::fs::write(pointer_path(&root), "v0.0.8").unwrap();
        let _held = lock_swap(&root).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let swap_root = root.clone();
        std::thread::spawn(move || {
            let _ = tx.send(swap_to(&swap_root, "v0.0.8"));
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).expect("the current swap does not wait for the lock"),
            Ok((false, Some("v0.0.8".to_owned())))
        );
        std::fs::write(pointer_path(&root), "v0.0.9").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let swap_root = root.clone();
        std::thread::spawn(move || {
            let _ = tx.send(swap_to(&swap_root, "v0.0.9").is_err());
        });
        assert!(rx.recv_timeout(Duration::from_secs(5)).expect("the missing current errors without the lock"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Stale pointer tmp files are swept: a dead writer's tmp goes, a
    /// live writer's tmp stays however old it is, and files that are
    /// not pointer tmps are left alone (#25).
    #[test]
    fn stale_pointer_tmp_files_are_swept_and_live_ones_kept() {
        let dir = prefix("stale_tmp");
        let root = root(&dir);
        std::fs::write(pointer_path(&root), "v0.0.8").unwrap();
        let dead_current = root.join("current.tmp-3999999999-0");
        let dead_previous = root.join("previous.tmp-3999999999-0");
        let live = root.join(format!("current.tmp-{}-0", std::process::id()));
        let unrelated = root.join("notes.tmp-3999999999-0");
        let dead_dir = root.join("current.tmp-3999999999-1");
        for path in [&dead_current, &dead_previous, &live, &unrelated] {
            std::fs::write(path, "v0.0.9").unwrap();
        }
        std::fs::create_dir_all(&dead_dir).unwrap();
        // The live writer's tmp is ancient: age alone never deletes it.
        let file = std::fs::File::options().write(true).open(&live).unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1)).unwrap();
        drop(file);
        write_pointer(&root, "v0.0.9").unwrap();
        prune(&root);
        assert!(!dead_current.exists(), "a dead writer's current tmp is swept");
        assert!(!dead_previous.exists(), "a dead writer's previous tmp is swept");
        assert!(live.exists(), "a live writer's tmp is kept however old");
        assert!(unrelated.exists(), "a file that is no pointer tmp is left alone");
        assert!(dead_dir.exists(), "a directory is left alone");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A child's whole exit status is reported, over 255 and
    /// negative-looking codes included; no code (a signal) is 1.
    #[test]
    fn a_child_status_is_reported_whole() {
        for code in [0, 1, 127, 255, 256, 300, -1, i32::MIN] {
            assert_eq!(child_status(Some(code)), code);
        }
        assert_eq!(child_status(None), 1);
    }

    /// The `/proc` state letter is read after the last `)`, so a
    /// command name holding spaces and parentheses cannot hide a
    /// zombie.
    #[test]
    fn a_proc_stat_state_is_read_after_the_last_paren() {
        assert_eq!(proc_stat_state("123 (lajush) Z 1 2 3"), Some('Z'));
        assert_eq!(proc_stat_state("123 (weird ) name) R 1 2 3"), Some('R'));
        assert_eq!(proc_stat_state("123 (weird ) name) Z 1 2 3"), Some('Z'));
        assert_eq!(proc_stat_state("no parens here"), None);
        assert_eq!(owner_state(std::process::id()), OwnerState::Alive);
        assert_eq!(owner_state(3999999999), OwnerState::Dead);
    }

    #[test]
    fn clients_run_the_launcher_not_a_versioned_binary() {
        let dir = prefix("launcher_for");
        let root = root(&dir);
        std::fs::write(pointer_path(&root), "v0.0.8").unwrap();
        let launcher = dir.join("bin").join(program_name());
        assert_eq!(launcher_for(&version_exe(&root, "v0.0.8")), launcher);
        assert_eq!(launcher_for(&launcher), launcher);
        let plain = std::env::temp_dir().join("lajush");
        assert_eq!(launcher_for(&plain), plain);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_proxy_copy_is_made_once_and_a_foreign_file_is_left_alone() {
        let dir = prefix("proxy");
        let launcher = dir.join("bin").join(program_name());
        std::fs::write(&launcher, b"launcher").unwrap();
        let bash = dir.join("bin").join("bash");
        assert_eq!(ensure_proxy(&bash, &launcher), Ok(true));
        assert_eq!(std::fs::read(&bash).unwrap(), b"launcher");
        assert_eq!(ensure_proxy(&bash, &launcher), Ok(false), "already a proxy");
        std::fs::write(&bash, b"someone else's bash").unwrap();
        assert_eq!(ensure_proxy(&bash, &launcher), Ok(false), "a foreign file is left alone");
        assert_eq!(std::fs::read(&bash).unwrap(), b"someone else's bash");
        let _ = std::fs::remove_dir_all(dir);
    }
}
