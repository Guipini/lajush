//! Automatic updates within a release lane (see `docs/releases.md`): a
//! download is staged only after checksum and provenance checks pass.
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::stamp::{Lane, Release};

/// Where the releases are listed.
const RELEASES: &str = "https://api.github.com/repos/UntaDotMy/lajush/releases?per_page=100";
/// The program's asset name in a release: one per system release built.
#[cfg(windows)]
const PROGRAM: &str = "lajush.exe";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const PROGRAM: &str = "lajush-linux-x86_64";
/// No release is built for this system: no release lists this name, so a
/// build here finds no update.
#[cfg(not(any(windows, all(target_os = "linux", target_arch = "x86_64"))))]
const PROGRAM: &str = "lajush-unreleased";
/// The checksums' asset name in a release.
const SUMS: &str = "SHA256SUMS";
/// How often the MCP server looks for an update.
pub const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// Least the update check may be set to (`LAJUSH_UPDATE_CHECK_SECS`): five
/// minutes, so even the fastest setting stays well under GitHub's 60
/// unauthenticated API calls an hour (12 an hour at five minutes).
pub const MIN_CHECK_EVERY: Duration = Duration::from_secs(5 * 60);
/// Most the update check may be set to: a week.
pub const MAX_CHECK_EVERY: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How often the MCP server looks for an update: `LAJUSH_UPDATE_CHECK_SECS`
/// (seconds), or `CHECK_EVERY` when unset. A value that does not parse or
/// is out of range is an error that names the variable, never a silent
/// fallback.
pub fn check_every(lookup: impl Fn(&str) -> Option<String>) -> Result<Duration, String> {
    let Some(raw) = lookup("LAJUSH_UPDATE_CHECK_SECS") else { return Ok(CHECK_EVERY) };
    match raw.trim().parse::<u64>() {
        Ok(secs) if secs < MIN_CHECK_EVERY.as_secs() => {
            Err(format!("LAJUSH_UPDATE_CHECK_SECS={raw} is too small; the least is {}", MIN_CHECK_EVERY.as_secs()))
        }
        Ok(secs) if secs > MAX_CHECK_EVERY.as_secs() => {
            Err(format!("LAJUSH_UPDATE_CHECK_SECS={raw} is too large; the most is {}", MAX_CHECK_EVERY.as_secs()))
        }
        Ok(secs) => Ok(Duration::from_secs(secs)),
        Err(_) => Err(format!("LAJUSH_UPDATE_CHECK_SECS={raw} is not a whole number of seconds")),
    }
}

/// Whether a running MCP server picks a staged update up at its next
/// request: the relay is on (`LAJUSH_RELAY` unset or `on`, the default) and
/// the server is not shared (`LAJUSH_SHARED` unset or `off`), since a
/// shared core never looks for updates and the relay does not run when
/// shared comes first.
fn relay_mode(lookup: impl Fn(&str) -> Option<String>) -> bool {
    let relay = matches!(lookup("LAJUSH_RELAY").as_deref().map(str::trim), None | Some("on"));
    let shared = matches!(lookup("LAJUSH_SHARED").as_deref().map(str::trim), Some("on"));
    relay && !shared
}

/// Whether automatic updates are on: `LAJUSH_UPDATE` is `on` (the default)
/// or `off`.
pub fn enabled(lookup: impl Fn(&str) -> Option<String>) -> Result<bool, String> {
    match lookup("LAJUSH_UPDATE").as_deref() {
        None | Some("on") => Ok(true),
        Some("off") => Ok(false),
        Some(other) => Err(format!("LAJUSH_UPDATE must be on or off, not {other:?}")),
    }
}

/// `exe` with `suffix` added to its file name (`lajush.exe.update`).
fn beside(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(exe.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

/// Where a checked download of a later release waits beside `exe` until it
/// takes `exe`'s place (and where a relay finds the program it moves to).
pub fn staged(exe: &Path) -> PathBuf {
    beside(exe, ".update")
}

/// Windows' own `curl.exe`, by full path so no other `curl` on PATH stands in.
#[cfg(windows)]
fn curl() -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    Path::new(&root).join("System32").join("curl.exe")
}

/// The system's `curl`, from `/usr/bin` when it is there, else from PATH.
#[cfg(unix)]
fn curl() -> PathBuf {
    let system = Path::new("/usr/bin/curl");
    if system.is_file() { system.to_path_buf() } else { PathBuf::from("curl") }
}

/// @param url HTTPS address to fetch; @param to destination file, if any.
/// @param remaining seconds left of the overall bound for this attempt.
fn curl_args(url: &str, to: Option<&Path>, remaining: u64) -> Vec<std::ffi::OsString> {
    let flags =
        ["--fail", "--silent", "--show-error", "--location", "--proto", "=https", "--proto-redir", "=https", "--connect-timeout", "30"];
    let mut args: Vec<std::ffi::OsString> = flags.iter().map(Into::into).collect();
    args.extend(["--speed-limit", "102400", "--speed-time", "10", "--max-time"].iter().map(Into::into));
    args.push(remaining.to_string().into());
    if let Some(to) = to {
        args.extend(["--continue-at", "-", "--output"].iter().map(Into::into));
        args.push(to.into());
    } else {
        args.extend(["--retry", "5"].iter().map(Into::into));
    }
    args.push(url.into());
    args
}

/// @param to_file whether the fetch writes a file (30 minutes, 100
/// attempts, as the installers) rather than a body (60 seconds, one).
fn fetch_limits(to_file: bool) -> (Duration, u32) {
    if to_file { (Duration::from_secs(30 * 60), 100) } else { (Duration::from_secs(60), 1) }
}

/// @param to_file file fetch; @param attempts_done attempts so far.
/// @param elapsed time so far; @param grew whether the file grew.
fn fetch_may_retry(to_file: bool, attempts_done: u32, elapsed: Duration, grew: bool) -> bool {
    let (limit, attempts) = fetch_limits(to_file);
    grew && attempts_done < attempts && elapsed < limit
}

/// @param url HTTPS address to fetch; @param to destination file, if
/// any. Each attempt gets only the time left of the overall bound.
fn fetch(url: &str, to: Option<&Path>) -> Result<Vec<u8>, String> {
    let (limit, max_attempts) = fetch_limits(to.is_some());
    let started = Instant::now();
    let deadline = started + limit;
    let mut size_before = None;
    let mut attempts = 0;
    loop {
        attempts += 1;
        let remaining = deadline.saturating_duration_since(Instant::now()).as_secs();
        if remaining == 0 {
            return Err(format!("cannot fetch {url}: the {} second overall limit was reached", limit.as_secs()));
        }
        let mut cmd = Command::new(curl());
        cmd.args(curl_args(url, to, remaining)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("cannot run {}: {e}", curl().display()))?;
        let mut out_pipe = child.stdout.take().expect("stdout is piped");
        let mut err_pipe = child.stderr.take().expect("stderr is piped");
        let out_thread = std::thread::spawn(move || {
            use std::io::Read as _;
            let mut buf = Vec::new();
            let _ = out_pipe.read_to_end(&mut buf);
            buf
        });
        let err_thread = std::thread::spawn(move || {
            use std::io::Read as _;
            let mut buf = Vec::new();
            let _ = err_pipe.read_to_end(&mut buf);
            buf
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                Err(e) => return Err(format!("cannot fetch {url}: {e}")),
            }
        };
        let stdout = out_thread.join().unwrap_or_default();
        let stderr = err_thread.join().unwrap_or_default();
        let Some(status) = status else {
            return Err(format!("cannot fetch {url}: the {} second overall limit was reached", limit.as_secs()));
        };
        if status.success() {
            return Ok(stdout);
        }
        let mut size = None;
        if let Some(path) = to
            && let Ok(meta) = std::fs::metadata(path)
        {
            size = Some(meta.len());
        }
        if !fetch_may_retry(to.is_some(), attempts, started.elapsed(), grew(size_before, size)) {
            let why = if started.elapsed() >= limit {
                format!("the {} second overall limit was reached: ", limit.as_secs())
            } else if attempts >= max_attempts && to.is_some() {
                format!("the {max_attempts} attempt overall limit was reached: ")
            } else {
                String::new()
            };
            return Err(format!("cannot fetch {url}: {why}{}", String::from_utf8_lossy(&stderr).trim()));
        }
        size_before = size;
    }
}

/// Whether a download that failed goes on: its file is there and, if a try
/// before this one left a size, larger than that.
fn grew(before: Option<u64>, now: Option<u64>) -> bool {
    now.is_some_and(|now| before.is_none_or(|before| now > before))
}

/// A release to update to, and where its files are.
#[derive(Debug, PartialEq, Eq)]
struct Found {
    release: Release,
    program: String,
    sums: String,
}

/// The newest release after `current` on its lane in GitHub's list of
/// `releases`, if it has both files. Drafts don't count.
fn newest(current: &Release, releases: &serde_json::Value) -> Option<Found> {
    let mut best: Option<Found> = None;
    for r in releases.as_array()? {
        if r["draft"].as_bool() != Some(false) {
            continue;
        }
        let Some(release) = r["tag_name"].as_str().and_then(Release::from_tag) else { continue };
        if !current.is_older_than(&release) || best.as_ref().is_some_and(|b| !b.release.is_older_than(&release)) {
            continue;
        }
        let url = |name: &str| {
            r["assets"].as_array()?.iter().find(|a| a["name"].as_str() == Some(name))?["browser_download_url"].as_str().map(str::to_owned)
        };
        if let (Some(program), Some(sums)) = (url(PROGRAM), url(SUMS)) {
            best = Some(Found { release, program, sums });
        }
    }
    best
}

/// The checksum `sums` (`sha256sum` output) gives for `name`.
fn sum_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (sum, file) = line.split_once(' ')?;
        let file = file.strip_prefix(['*', ' ']).unwrap_or(file);
        (file == name && sum.len() == 64).then(|| sum.to_ascii_lowercase())
    })
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The repository whose release workflow must have built an update.
const ATTESTATION_REPO: &str = "UntaDotMy/lajush";
/// The signer workflow an update's provenance attestation must name.
const ATTESTATION_SIGNER: &str = "UntaDotMy/lajush/.github/workflows/release.yml";
/// The SLSA provenance predicate type an update's attestation must carry.
const ATTESTATION_PREDICATE: &str = "https://slsa.dev/provenance/v1";
/// Most a provenance check may take before it fails closed.
const ATTESTATION_LIMIT: Duration = Duration::from_secs(120);

/// @param file downloaded program to verify.
fn attestation_args(file: &Path) -> Vec<OsString> {
    [
        "attestation".into(),
        "verify".into(),
        file.into(),
        "-R".into(),
        ATTESTATION_REPO.into(),
        "--signer-workflow".into(),
        ATTESTATION_SIGNER.into(),
        "--predicate-type".into(),
        ATTESTATION_PREDICATE.into(),
    ]
    .into()
}

/// @param gh GitHub CLI program; @param file downloaded program.
/// @param tag release the program claims to be; refusal is fail-closed.
fn verify_attestation_with(gh: &Path, file: &Path, tag: &str) -> Result<(), String> {
    let mut cmd = Command::new(gh);
    cmd.args(attestation_args(file)).env("GH_NO_UPDATE_NOTIFIER", "1").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return Err(format!(
                "cannot verify the build provenance of {tag}: GitHub CLI (gh) is required; \
                 install gh and sign in (gh auth login), then retry ({e})"
            ));
        }
    };
    let mut out_pipe = child.stdout.take().expect("stdout is piped");
    let mut err_pipe = child.stderr.take().expect("stderr is piped");
    /// @param pipe child output pipe to read to its end.
    fn drain(pipe: &mut dyn std::io::Read) -> Vec<u8> {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    }
    let out_thread = std::thread::spawn(move || drain(&mut out_pipe));
    let err_thread = std::thread::spawn(move || drain(&mut err_pipe));
    let deadline = Instant::now() + ATTESTATION_LIMIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(e) => return Err(format!("cannot verify the build provenance of {tag}: {e}")),
        }
    };
    let _ = out_thread.join();
    let stderr = err_thread.join().unwrap_or_default();
    let Some(status) = status else {
        return Err(format!(
            "cannot verify the build provenance of {tag}: gh attestation verify did not finish within {} seconds",
            ATTESTATION_LIMIT.as_secs()
        ));
    };
    if status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&stderr);
    let why = why.trim();
    Err(if why.is_empty() {
        format!("the build provenance attestation of {tag} does not verify; the update is refused")
    } else {
        format!("the build provenance attestation of {tag} does not verify; the update is refused: {why}")
    })
}

/// [`verify_attestation_with`] with the system's `gh`.
/// @param file downloaded program; @param tag its release.
fn verify_attestation(file: &Path, tag: &str) -> Result<(), String> {
    verify_attestation_with(Path::new("gh"), file, tag)
}

/// @param url program download; @param part destination file.
/// @param want expected SHA-256; @param tag release; failures remove `part`.
/// @param verify provenance check for the downloaded file.
fn download_checked_with(
    url: &str,
    part: &Path,
    want: &str,
    tag: &str,
    verify: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    fetch(url, Some(part))?;
    let got = std::fs::read(part).map(|bytes| sha256_hex(&bytes));
    if got.as_deref().ok() != Some(want) {
        let _ = std::fs::remove_file(part);
        return Err(format!("the download of {tag} does not match its checksum"));
    }
    if let Err(e) = verify(part, tag) {
        let _ = std::fs::remove_file(part);
        return Err(e);
    }
    // A download is not executable until it is told so.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(part, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("cannot make the update executable: {e}"))?;
    }
    Ok(())
}

/// Whether `root` already holds `release`'s binary with checksum `want`,
/// with its `bash`/`sh` copies beside it (a stage left half-done by a
/// crash does not count).
fn staged_good(root: &Path, release: &Release, want: &str) -> bool {
    let target = crate::layout::version_exe(root, &release.tag());
    let Ok(bytes) = std::fs::read(&target) else { return false };
    if sha256_hex(&bytes) != want {
        return false;
    }
    let dir = crate::layout::version_dir(root, &release.tag());
    COPIES.iter().all(|name| {
        let copy = dir.join(name);
        // The same file (usually a hard link of the binary), or the
        // same bytes: a same-length foreign file does not count.
        crate::layout::same_file(&target, &copy) || std::fs::read(&copy).is_ok_and(|other| other == bytes)
    })
}

/// Whether the already-staged `release` in `root` also passes the
/// provenance check: a checksum match alone never counts as staged,
/// because `SHA256SUMS` is unsigned and a staged file may predate
/// attestation enforcement or have been replaced after staging.
/// @param verify provenance check for the staged file.
fn staged_verified(
    root: &Path,
    release: &Release,
    want: &str,
    verify: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> bool {
    staged_good(root, release, want) && verify(&crate::layout::version_exe(root, &release.tag()), &release.tag()).is_ok()
}

/// Stages a checked download of `release` into its version directory in
/// `root`: `<root>/<tag>/lajush[.exe]`, verified against `want` before it
/// is put in place, with its `bash`/`sh` copies beside it (the version
/// directory mirrors the single-file install, so a process invoked as a
/// shell keeps its meaning). A directory already holding a binary with
/// that checksum and a verified attestation is left as it is
/// (already staged); an unverified staged copy is replaced by a
/// checked download, never trusted on its checksum alone.
fn stage_version(root: &Path, release: &Release, url: &str, want: &str) -> Result<(), String> {
    stage_version_wait(root, release, url, want, Duration::from_secs(35 * 60))
}

/// [`stage_version`] with the stage-lock wait given, for tests. The
/// stage lock is held across the download (#25): two processes
/// staging the same release no longer both download it — the second
/// waits, then finds the version staged and downloads nothing. The
/// lock order is stage, then swap (placement), never the reverse,
/// and the swap lock is never held across a download. A holder that
/// dies releases the OS lock at once; a live holder is waited for up
/// to the bound, never stolen from.
fn stage_version_wait(root: &Path, release: &Release, url: &str, want: &str, wait: Duration) -> Result<(), String> {
    stage_version_wait_with(root, release, url, want, wait, &verify_attestation)
}

/// [`stage_version_wait`] with the provenance check given, for tests.
/// @param verify provenance check for staged and downloaded files.
fn stage_version_wait_with(
    root: &Path,
    release: &Release,
    url: &str,
    want: &str,
    wait: Duration,
    verify: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    let tag = release.tag();
    if crate::layout::read_pointer(root).as_deref() == Some(tag.as_str()) {
        return Err(format!("{tag} is already the current version"));
    }
    if staged_verified(root, release, want, verify) {
        return Ok(());
    }
    let _stage = crate::layout::lock_file(&root.join(format!("{tag}.stage.lock")), wait, &format!("the staging of {tag}"))?;
    if crate::layout::read_pointer(root).as_deref() == Some(tag.as_str()) {
        return Err(format!("{tag} is already the current version"));
    }
    if staged_verified(root, release, want, verify) {
        return Ok(());
    }
    // One part file per stager: two processes staging the same release
    // at once must not write the same file. Parts left by a crashed
    // stager are taken away (a live stager keeps its own), as is the
    // shared part name an earlier version wrote.
    let part_prefix = format!("{tag}.part-");
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(pid) = name.strip_prefix(&part_prefix).and_then(|p| p.parse::<u32>().ok())
                && !crate::job::process_alive(pid)
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let _ = std::fs::remove_file(root.join(format!("{tag}.part")));
    let part = root.join(format!("{part_prefix}{}", std::process::id()));
    download_checked_with(url, &part, want, &tag, verify)?;
    // The placement holds the swap lock: a concurrent prune (which runs
    // under the same lock) cannot delete the version directory while it
    // is being filled. Another stager may have placed this version
    // while this one downloaded: its bytes are checked, so take them.
    let _placement = crate::layout::lock_swap(root)?;
    if staged_verified(root, release, want, verify) {
        let _ = std::fs::remove_file(&part);
        return Ok(());
    }
    let dir = crate::layout::version_dir(root, &tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let target = crate::layout::version_exe(root, &tag);
    std::fs::rename(&part, &target).map_err(|e| format!("cannot keep the update: {e}"))?;
    for name in COPIES {
        crate::layout::link_or_copy(&target, &dir.join(name)).map_err(|e| {
            let _ = std::fs::remove_dir_all(&dir);
            format!("cannot put the {name} copy beside the update: {e}")
        })?;
    }
    Ok(())
}

/// Stages a checked download beside a single-file install, under a
/// stage lock beside the program (#25): two processes staging the
/// same release do not both download it, and each downloads into its
/// own part file, never a shared one. A staged file already holding
/// the wanted checksum and a verified attestation is left as it is;
/// an unverified staged copy is replaced by a checked download,
/// never trusted on its checksum alone.
fn stage_single(exe: &Path, url: &str, want: &str, tag: &str) -> Result<(), String> {
    stage_single_with(exe, url, want, tag, &verify_attestation)
}

/// [`stage_single`] with the provenance check given, for tests.
/// @param verify provenance check for staged and downloaded files.
fn stage_single_with(
    exe: &Path,
    url: &str,
    want: &str,
    tag: &str,
    verify: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    let _stage = crate::layout::lock_file(&beside(exe, ".stage.lock"), Duration::from_secs(35 * 60), &format!("the staging of {tag}"))?;
    if std::fs::read(staged(exe)).is_ok_and(|bytes| sha256_hex(&bytes) == want) && verify(&staged(exe), tag).is_ok() {
        return Ok(());
    }
    // Parts left by a crashed stager are taken away (a live stager
    // keeps its own), as is the shared part name an earlier version
    // wrote.
    let part_prefix = format!("{}.part-", exe.file_name().unwrap_or_default().to_string_lossy());
    if let Some(dir) = exe.parent()
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(pid) = name.strip_prefix(&part_prefix).and_then(|p| p.parse::<u32>().ok())
                && !crate::job::process_alive(pid)
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let _ = std::fs::remove_file(beside(exe, ".part"));
    let part = beside(exe, &format!(".part-{}", std::process::id()));
    download_checked_with(url, &part, want, tag, verify)?;
    std::fs::rename(&part, staged(exe)).map_err(|e| format!("cannot keep the update: {e}"))
}

/// Looks for a later release of `current`'s lane and, if there is one,
/// downloads and checks it, leaving it beside `exe` as `<exe>.update`,
/// or in its version directory when `exe` is in the versioned layout.
fn check_and_stage(exe: &Path, current: &Release) -> Result<Option<Release>, String> {
    let list = fetch(RELEASES, None)?;
    let list: serde_json::Value = serde_json::from_slice(&list).map_err(|e| format!("cannot read the release list: {e}"))?;
    let Some(found) = newest(current, &list) else { return Ok(None) };
    let sums = fetch(&found.sums, None)?;
    let want = sum_for(&String::from_utf8_lossy(&sums), PROGRAM)
        .ok_or_else(|| format!("{} lists no checksum for {PROGRAM}", found.release.tag()))?;
    if let Some(root) = crate::layout::root_for(exe) {
        stage_version(&root, &found.release, &found.program, &want)?;
    } else {
        stage_single(exe, &found.program, &want, &found.release.tag())?;
    }
    Ok(Some(found.release))
}

/// The staged versions in `root` that are later than the floor, on
/// the floor's lane, newest first: the order [`apply_staged`] tries
/// them in. The floor is the pointer's version when the pointer
/// names one; with no pointer (#25) it is the running version — the
/// version directory `exe` sits in, else this build's stamped
/// release — and with no floor at all only the release lane counts,
/// newest first. Never another lane, never below the floor, and no
/// cross-lane fallback when nothing qualifies. A directory whose
/// binary is missing or empty does not count, nor one whose name is
/// no release tag. Ties on (version, build) break on the tag, so the
/// order is deterministic.
fn staged_tags_newest_first(root: &Path, exe: &Path) -> Vec<String> {
    let floor = crate::layout::read_pointer(root)
        .and_then(|t| Release::from_tag(&t))
        .or_else(|| {
            let tag = exe.parent()?.file_name()?.to_str()?;
            (exe == crate::layout::version_exe(root, tag)).then(|| Release::from_tag(tag)).flatten()
        })
        .or_else(crate::stamp::this_release);
    let mut found: Vec<(Release, String)> = crate::layout::staged_tags(root)
        .into_iter()
        .filter_map(|tag| {
            let release = Release::from_tag(&tag)?;
            let qualifies = match &floor {
                Some(floor) => floor.is_older_than(&release),
                None => release.lane == Lane::Release,
            };
            if !qualifies {
                return None;
            }
            if !crate::layout::version_exe(root, &tag).metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
                return None;
            }
            Some((release, tag))
        })
        .collect();
    found.sort_by(|(a, ta), (b, tb)| (b.version, b.build, tb).cmp(&(a.version, a.build, ta)));
    found.into_iter().map(|(_, tag)| tag).collect()
}

/// The newest staged version [`staged_tags_newest_first`] would try.
///
/// Unix tests only: its callers are `#[cfg(unix)]`, so compiling it on
/// Windows leaves it with no caller and Clippy's `dead_code` (denied by
/// `-D warnings`) fires.
#[cfg(all(test, unix))]
fn newest_staged_tag(root: &Path, exe: &Path) -> Option<String> {
    staged_tags_newest_first(root, exe).into_iter().next()
}

/// Puts a downloaded update in `exe`'s place, unless there is none or
/// another process runs `exe`. Returns whether it did.
///
/// In the versioned layout the update is a version directory, and putting
/// it in place is the atomic pointer swap to the newest staged version: no
/// process is in the way of a swap, and a staged version that does not run
/// is refused instead of being swapped to. Refused versions are skipped,
/// newest first, so one bad staged version does not block an older good
/// one — and a refused newest no longer wedges every later start on the
/// same version. A failure that is not a refusal (a write that failed)
/// is still an error. `Ok(false)` when no staged version applies.
///
/// Every candidate's attestation is verified again before it is
/// swapped to or renamed into place, and before the swap probe runs
/// it: a staged file may predate attestation enforcement or have
/// been replaced after staging, so staging-time verification alone
/// does not cover apply. A candidate that does not verify is
/// refused, never applied; without `gh` nothing staged applies.
fn apply_staged(exe: &Path) -> Result<bool, String> {
    apply_staged_with(exe, &verify_attestation)
}

/// [`apply_staged`] with the provenance check given, for tests.
/// @param verify provenance check for the staged candidate.
fn apply_staged_with(
    exe: &Path,
    verify: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<bool, String> {
    if let Some(root) = crate::layout::root_for(exe) {
        for tag in staged_tags_newest_first(&root, exe) {
            if let Err(message) = verify(&crate::layout::version_exe(&root, &tag), &tag) {
                eprintln!("lajush: refusing staged {tag}: {message}");
                continue;
            }
            match crate::layout::swap_to(&root, &tag) {
                Ok((changed, _)) => {
                    if changed {
                        for problem in update_copies_layout(exe) {
                            eprintln!("lajush: {problem}");
                        }
                    }
                    return Ok(changed);
                }
                // The swap classified its own failure, so the
                // candidate is probed once in all (#25): a refusal
                // or a version pruned by a concurrent swap is
                // skipped for an older staged one, a probe that
                // could not be carried out says nothing about the
                // candidate and is an error, and any other failure
                // stands as it is.
                Err(crate::layout::SwapError::Refused(message)) => {
                    eprintln!("lajush: refusing staged {tag}: {message}");
                    continue;
                }
                Err(crate::layout::SwapError::Gone(_)) => {
                    eprintln!("lajush: staged {tag} is gone (pruned by another swap); skipping");
                    continue;
                }
                Err(crate::layout::SwapError::Infra(message)) => {
                    return Err(format!("cannot probe staged {tag}: {message}"));
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        return Ok(false);
    }
    let staged = staged(exe);
    if !staged.is_file() || crate::job::others_running(exe).unwrap_or(true) {
        return Ok(false);
    }
    verify(&staged, "the staged update")?;
    let old = beside(exe, ".old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old).map_err(|e| format!("cannot move the old program aside: {e}"))?;
    if let Err(e) = std::fs::rename(&staged, exe) {
        let _ = std::fs::rename(&old, exe);
        return Err(format!("cannot put the update in place: {e}"));
    }
    for problem in update_copies(exe, &old) {
        eprintln!("lajush: {problem}");
    }
    Ok(true)
}

/// Applies a staged version and then prunes, in that order: prune keeps
/// only the current and previous version directories, so pruning first
/// would delete a staged-but-unapplied version before apply can swap
/// to it, breaking the "next server start applies a staged update"
/// contract. A failed apply (`Err`) prunes nothing, so the version
/// stays on disk for inspection; a refused version (`Ok(false)`) is
/// pruned with the rest, since refusal is not an error — it is deleted
/// at server start and re-staged on the next check.
fn apply_then_prune(exe: &Path) -> Result<bool, String> {
    apply_then_prune_with(exe, &verify_attestation)
}

/// [`apply_then_prune`] with the provenance check given, for tests.
/// @param verify provenance check for the staged candidate.
fn apply_then_prune_with(
    exe: &Path,
    verify: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<bool, String> {
    let applied = apply_staged_with(exe, verify)?;
    if let Some(root) = crate::layout::root_for(exe) {
        // Under the swap lock: a concurrent swap cannot be mid-flight
        // while its version directory is pruned away (see Z1). When the
        // lock is held, that swap's own prune cleans up instead.
        if let Ok(_lock) = crate::layout::lock_swap(&root) {
            crate::layout::prune(&root);
        }
    }
    Ok(applied)
}

/// The names a copy of the program has beside it to be run as bash (see
/// [`crate::bash_cli`]).
#[cfg(windows)]
const COPIES: [&str; 2] = ["bash.exe", "sh.exe"];
#[cfg(unix)]
const COPIES: [&str; 2] = ["bash", "sh"];

/// After `exe` was updated, with its previous program now at `old`: each copy
/// of the previous program beside it, named as in [`COPIES`], becomes a copy
/// of the new one. The copy is moved aside first (to `<copy>.old`), so one
/// that runs goes on running. Returns what could not be done.
///
/// In the versioned layout the copies beside the launcher are copies of
/// the launcher, which dispatches through the pointer, so they are made
/// sure to exist rather than replaced (see [`update_copies_layout`]).
fn update_copies(exe: &Path, old: &Path) -> Vec<String> {
    if crate::layout::root_for(exe).is_some() {
        return update_copies_layout(exe);
    }
    let mut problems = Vec::new();
    let (Some(dir), Ok(previous)) = (exe.parent(), std::fs::read(old)) else { return problems };
    for name in COPIES {
        let copy = dir.join(name);
        if exe.file_name().is_some_and(|n| n.eq_ignore_ascii_case(name)) || std::fs::read(&copy).ok().as_ref() != Some(&previous) {
            continue;
        }
        let aside = beside(&copy, ".old");
        let _ = std::fs::remove_file(&aside);
        if let Err(e) = std::fs::rename(&copy, &aside) {
            problems.push(format!("cannot move {} aside to update it: {e}", copy.display()));
            continue;
        }
        if let Err(e) = std::fs::copy(exe, &copy) {
            let _ = std::fs::rename(&aside, &copy);
            problems.push(format!("cannot update {}: {e}", copy.display()));
        }
    }
    problems
}

/// In the versioned layout: the `bash`/`sh` copies beside the launcher
/// are copies of the launcher, so after a swap they already run the new
/// version through the pointer and are never replaced — only made sure to
/// exist. Returns what could not be done.
fn update_copies_layout(exe: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    let Some(root) = crate::layout::root_for(exe) else { return problems };
    let Some(launcher) = crate::layout::launcher_path_for_root(&root) else { return problems };
    if !launcher.is_file() {
        return problems;
    }
    let Some(dir) = launcher.parent() else { return problems };
    for name in COPIES {
        if let Err(e) = crate::layout::ensure_proxy(&dir.join(name), &launcher) {
            problems.push(e);
        }
    }
    problems
}

/// Moves a single-file release install into the versioned layout (see
/// [`crate::layout`]), returning the versioned binary's path when it did.
/// Nothing happens for a build already in the layout, a `dev` build (which
/// has no release tag to name its directory), or a program not in a `bin`
/// directory (no conventional prefix to lay out under): those keep the
/// single-file behaviour. The running program keeps running from its old
/// file, renamed aside and taken away at the next server start when the
/// platform would not delete it while it runs; the next process starts
/// through the launcher.
pub fn ensure_layout(exe: &Path) -> Result<Option<PathBuf>, String> {
    if crate::layout::root_for(exe).is_some() {
        return Ok(None);
    }
    let Some(release) = crate::stamp::this_release() else { return Ok(None) };
    let Some(dir) = exe.parent() else { return Ok(None) };
    if !dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("bin")) {
        return Ok(None);
    }
    let Some(prefix) = dir.parent() else { return Ok(None) };
    let root = prefix.join("lib").join("lajush");
    let tag = release.tag();
    let versioned = crate::layout::version_exe(&root, &tag);
    // The versioned copy first: until the pointer names it, nothing has
    // changed, so a failure here leaves a single-file install.
    let bytes = std::fs::read(exe).map_err(|e| format!("cannot read {}: {e}", exe.display()))?;
    if std::fs::read(&versioned).ok().as_deref() != Some(bytes.as_slice()) {
        let dir = crate::layout::version_dir(&root, &tag);
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        let _ = std::fs::remove_file(&versioned);
        std::fs::copy(exe, &versioned).map_err(|e| format!("cannot copy {} to {}: {e}", exe.display(), versioned.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&versioned, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("cannot make the update executable: {e}"))?;
        }
    }
    crate::layout::write_pointer(&root, &tag)?;
    // The launcher takes the program's place: the running file is renamed
    // aside first (allowed on Windows for a running program), then linked
    // to the versioned binary (a copy when the volume refuses a link).
    let aside = beside(exe, ".old");
    let _ = std::fs::remove_file(&aside);
    std::fs::rename(exe, &aside).map_err(|e| {
        format!(
            "cannot move {} aside to put the launcher in its place: {e}; the versioned layout is already in place, run again",
            exe.display()
        )
    })?;
    if let Err(e) = crate::layout::link_or_copy(&versioned, exe) {
        let _ = std::fs::rename(&aside, exe);
        return Err(format!("cannot put the launcher at {}: {e}", exe.display()));
    }
    // On Windows this fails while the program runs; the next server start
    // takes the old file away.
    let _ = std::fs::remove_file(&aside);
    // The version directory mirrors the single-file install: the bash/sh
    // copies beside the versioned binary, so a process invoked as a shell
    // keeps its meaning.
    let dir = crate::layout::version_dir(&root, &tag);
    for name in COPIES {
        if let Err(e) = crate::layout::link_or_copy(&versioned, &dir.join(name)) {
            eprintln!("lajush: cannot put the {name} copy beside the versioned binary: {e}");
        }
    }
    // The bash/sh proxies beside the launcher.
    for problem in update_copies(&versioned, exe) {
        eprintln!("lajush: {problem}");
    }
    Ok(Some(versioned))
}

/// `lajush update --rollback`: puts the previous version back as the
/// current one, for a versioned install. New processes run it at once; a
/// running relay moves to it at its next request. Returns the exit status.
fn rollback_now() -> u8 {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("lajush: cannot find this program: {e}");
            return 1;
        }
    };
    let Some(root) = crate::layout::root_for(&exe) else {
        eprintln!("lajush: this install is not versioned, so there is no previous version to go back to");
        return 1;
    };
    match crate::layout::rollback(&root) {
        Ok(tag) => {
            let _ = writeln!(std::io::stdout(), "lajush rolled back to {tag}");
            0
        }
        Err(e) => {
            eprintln!("lajush: {e}");
            1
        }
    }
}

/// `lajush update [--rollback]`: updates now, if a later release of this
/// build's lane exists and no other process runs this program. Returns the
/// exit status.
/// What `lajush update` prints when this build is already the newest of
/// its lane: `lajush v0.0.8 is the latest release` on the release lane,
/// `lajush v0.0.1-alpha.7 is the latest alpha release` on the alpha lane.
/// The lane name is said once: on the release lane `lane.name()` already
/// is "release", so the template's trailing "release" would print the
/// doubled "latest release release".
fn latest_message(current: &Release) -> String {
    match current.lane {
        Lane::Release => format!("lajush {} is the latest release", current.tag()),
        lane => format!("lajush {} is the latest {} release", current.tag(), lane.name()),
    }
}

pub fn update_now(args: &[&str]) -> u8 {
    if args == ["--rollback"] {
        return rollback_now();
    }
    if !args.is_empty() {
        eprintln!("lajush: usage: lajush update [--rollback]");
        return 2;
    }
    let Some(current) = crate::stamp::this_release() else {
        eprintln!("lajush: a dev build does not update itself; builds of a release lane (alpha, beta, release) do");
        return 1;
    };
    let mut exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("lajush: cannot find this program: {e}");
            return 1;
        }
    };
    // A single-file release install moves into the versioned layout first,
    // so the update lands in a version directory and the pointer moves.
    match ensure_layout(&exe) {
        Ok(Some(versioned)) => {
            let pair = crate::layout::root_for(&versioned)
                .and_then(|root| crate::layout::launcher_path_for_root(&root).map(|launcher| (root, launcher)));
            let Some((root, launcher)) = pair else {
                eprintln!("lajush: the versioned layout is in place but its launcher cannot be found");
                return 1;
            };
            let _ = writeln!(
                std::io::stdout(),
                "lajush: this install is now versioned under {}; the launcher is {}",
                root.display(),
                launcher.display()
            );
            exe = versioned;
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("lajush: {e}");
            return 1;
        }
    }
    let release = match check_and_stage(&exe, &current) {
        Ok(Some(release)) => release,
        Ok(None) => {
            let _ = writeln!(std::io::stdout(), "{}", latest_message(&current));
            return 0;
        }
        Err(e) => {
            eprintln!("lajush: {e}");
            return 1;
        }
    };
    if let Some(root) = crate::layout::root_for(&exe) {
        // The swap is atomic and safe while processes run, so an update
        // takes effect at once for every new process.
        return match apply_staged(&exe) {
            Ok(true) => {
                let tag = crate::layout::read_pointer(&root).unwrap_or_else(|| release.tag());
                let _ = writeln!(std::io::stdout(), "lajush updated to {tag}");
                0
            }
            Ok(false) => {
                let tag = crate::layout::read_pointer(&root).unwrap_or_else(|| release.tag());
                if tag == release.tag() {
                    // Another process swapped it in first.
                    let _ = writeln!(std::io::stdout(), "lajush updated to {tag}");
                    0
                } else if Release::from_tag(&tag).is_some_and(|have| release.is_older_than(&have)) {
                    // The pointer already names a newer version.
                    let _ = writeln!(std::io::stdout(), "lajush is already on {tag}, newer than {}", release.tag());
                    0
                } else {
                    eprintln!("lajush: {} is staged but was not applied; the pointer still names {tag}", release.tag());
                    1
                }
            }
            Err(e) => {
                eprintln!("lajush: {e}");
                1
            }
        };
    }
    match apply_staged(&exe) {
        Ok(true) => {
            let _ = writeln!(std::io::stdout(), "lajush updated to {}", release.tag());
        }
        Ok(false) => {
            // Another process runs this program. A relay server picks the
            // staged update up at its next request; otherwise it waits for
            // the next server start.
            if relay_mode(|name| std::env::var(name).ok()) {
                let _ =
                    writeln!(std::io::stdout(), "lajush {} is downloaded; a running server picks it up at the next request", release.tag());
            } else {
                let _ = writeln!(
                    std::io::stdout(),
                    "lajush {} is downloaded; it takes over once no other process runs this program",
                    release.tag()
                );
            }
        }
        Err(e) => {
            eprintln!("lajush: {e}");
            return 1;
        }
    }
    0
}

/// At the MCP server's start: puts a downloaded update in place and runs it
/// with `args` in this process's place, returning its exit status; otherwise
/// starts the update check in the background and returns `None`.
pub fn at_server_start(args: &[&str]) -> Option<i32> {
    let current = crate::stamp::this_release()?;
    match enabled(|name| std::env::var(name).ok()) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => {
            eprintln!("lajush: {e}");
            return None;
        }
    }
    let every = match check_every(|name| std::env::var(name).ok()) {
        Ok(every) => every,
        Err(e) => {
            eprintln!("lajush: {e}");
            return None;
        }
    };
    let exe = std::env::current_exe().ok()?;
    let _ = std::fs::remove_file(beside(&exe, ".old"));
    if let Some(dir) = exe.parent() {
        for name in COPIES {
            let _ = std::fs::remove_file(beside(&dir.join(name), ".old"));
        }
    }
    if let Some(root) = crate::layout::root_for(&exe) {
        // A migration leaves the old single file beside the launcher until
        // a process that does not run from it can take it away.
        if let Some(launcher) = crate::layout::launcher_path_for_root(&root) {
            let _ = std::fs::remove_file(beside(&launcher, ".old"));
        }
    }
    // A staged version is applied before any pruning (see
    // `apply_then_prune`): pruning first would delete it before apply
    // can swap to it.
    match apply_then_prune(&exe) {
        Ok(true) => {
            // The pointer moved: run the version it names now, not the
            // binary this process started from.
            let current = crate::self_exe::current_program().unwrap_or(exe);
            return Some(run_in_place(&current, args));
        }
        Ok(false) => {}
        Err(e) => {
            eprintln!("lajush: {e}");
        }
    }
    // For as long as the server runs: a session longer than the check
    // interval checks again, as a new server would.
    std::thread::spawn(move || {
        let marker = beside(&exe, ".update-check");
        loop {
            let checked = std::fs::metadata(&marker).and_then(|m| m.modified()).ok();
            let wait = next_check_in(checked.map(|t| t.elapsed()), every);
            if wait.is_zero() {
                let _ = std::fs::write(&marker, b"");
                // The current release is re-read each time: the relay
                // may have moved to a newer core since this thread
                // started, and checking as the old release would
                // re-stage that version every hour ("already the
                // current version").
                let current = crate::layout::root_for(&exe)
                    .and_then(|root| crate::layout::read_pointer(&root))
                    .and_then(|tag| Release::from_tag(&tag))
                    .unwrap_or(current);
                match check_and_stage(&exe, &current) {
                    Ok(Some(_)) if crate::layout::root_for(&exe).is_some() => {
                        // The pointer swap is atomic and safe while this
                        // server runs, so a staged version takes effect at
                        // once; a single-file install still waits for the
                        // next start (see apply_staged).
                        if let Err(e) = apply_staged(&exe) {
                            eprintln!("lajush: update check: {e}");
                        }
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("lajush: update check: {e}"),
                }
                std::thread::sleep(every);
            } else {
                std::thread::sleep(wait);
            }
        }
    });
    None
}

/// How long until the next update check, given how long ago the last one was
/// (`None`: never; an error: its time is in the future) and the check
/// interval `every`: none when one is due.
fn next_check_in(since: Option<Result<Duration, std::time::SystemTimeError>>, every: Duration) -> Duration {
    match since {
        Some(Ok(age)) => every.saturating_sub(age),
        Some(Err(_)) | None => Duration::ZERO,
    }
}

/// Runs `exe` with `args` and this process's standard streams, tied to this
/// process's life; returns its exit status.
fn run_in_place(exe: &Path, args: &[&str]) -> i32 {
    let job = crate::job::Job::new();
    let mut command = Command::new(exe);
    command.args(args);
    #[cfg(unix)]
    crate::job::prepare(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!("lajush: cannot start the updated program: {e}");
            return 1;
        }
    };
    if let Ok(job) = &job {
        let _ = job.assign(&child);
    }
    match child.wait() {
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_stalled_download_starts_again_where_it_stopped() {
        let args = curl_args("https://example.invalid/x", Some(Path::new("x.part")), 1800);
        let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let pairs = [
            ("--proto", "=https"),
            ("--proto-redir", "=https"),
            ("--speed-limit", "102400"),
            ("--speed-time", "10"),
            ("--max-time", "1800"),
            ("--continue-at", "-"),
        ];
        for (flag, value) in pairs {
            let at = args.iter().position(|a| a == flag).unwrap_or_else(|| panic!("{flag} missing: {args:?}"));
            assert_eq!(args.get(at + 1).map(String::as_str), Some(value), "{args:?}");
        }
        assert!(!args.contains(&"--retry".to_string()), "curl --retry restarts a file at byte 0: {args:?}");
        let mut body: Vec<String> = Vec::new();
        for arg in curl_args("https://example.invalid/x", None, 60) {
            body.push(arg.to_string_lossy().into_owned());
        }
        for pair in [["--proto-redir", "=https"], ["--max-time", "60"], ["--retry", "5"]] {
            let mut found = false;
            for at in 0..body.len().saturating_sub(1) {
                found |= body[at] == pair[0] && body[at + 1] == pair[1];
            }
            assert!(found, "{pair:?} missing: {body:?}");
        }
        assert!(!body.contains(&"--continue-at".to_string()), "{body:?}");
    }

    fn tag(t: &str) -> Release {
        Release::from_tag(t).unwrap()
    }

    fn release(tag: &str, draft: bool, files: &[&str]) -> serde_json::Value {
        let assets: Vec<_> = files.iter().map(|f| json!({"name": f, "browser_download_url": format!("https://x/{tag}/{f}")})).collect();
        json!({"tag_name": tag, "draft": draft, "assets": assets})
    }

    #[test]
    fn the_up_to_date_message_names_the_lane_once() {
        assert_eq!(latest_message(&tag("v0.0.8")), "lajush v0.0.8 is the latest release");
        assert_eq!(latest_message(&tag("v0.0.1-alpha.7")), "lajush v0.0.1-alpha.7 is the latest alpha release");
        assert_eq!(latest_message(&tag("v0.0.1-beta.2")), "lajush v0.0.1-beta.2 is the latest beta release");
    }

    #[test]
    fn the_newest_later_release_of_the_lane_wins() {
        let both = [PROGRAM, SUMS];
        let list = json!([
            release("v0.0.1-alpha.9", false, &both),
            release("v0.0.1-alpha.12", true, &both),
            release("v0.0.1-alpha.11", false, &[PROGRAM]),
            release("v0.0.1-alpha.10", false, &both),
            release("v0.0.2-beta.1", false, &both),
            release("v0.0.1-alpha.3", false, &both),
            release("not-a-tag", false, &both),
        ]);
        let found = newest(&tag("v0.0.1-alpha.4"), &list).unwrap();
        assert_eq!(found.release, tag("v0.0.1-alpha.10"));
        assert_eq!(found.program, format!("https://x/v0.0.1-alpha.10/{PROGRAM}"));
        assert_eq!(found.sums, "https://x/v0.0.1-alpha.10/SHA256SUMS");
        assert_eq!(newest(&tag("v0.0.1-alpha.10"), &list), None);
        assert_eq!(newest(&tag("v0.0.1"), &list), None);
    }

    #[test]
    fn checksums_are_read_as_sha256sum_writes_them() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!("{a}  other.exe\n{b} *lajush.exe\n");
        assert_eq!(sum_for(&sums, "lajush.exe"), Some("b".repeat(64)));
        assert_eq!(sum_for(&sums, "other.exe"), Some(a));
        assert_eq!(sum_for(&sums, "missing.exe"), None);
        assert_eq!(sum_for("abc  lajush.exe\n", "lajush.exe"), None);
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    /// A stand-in `gh` that records its arguments and exits with `code`.
    /// @param dir fixture directory; @param code exit code to return.
    fn fake_gh(dir: &Path, code: i32) -> (PathBuf, PathBuf) {
        let log = dir.join("gh-args.txt");
        #[cfg(windows)]
        let gh = {
            let gh = dir.join("gh.cmd");
            std::fs::write(&gh, format!("@echo %*>\"{}\"\r\n@exit /b {code}\r\n", log.display())).unwrap();
            gh
        };
        #[cfg(not(windows))]
        let gh = {
            use std::os::unix::fs::PermissionsExt;
            let gh = dir.join("gh");
            std::fs::write(&gh, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\nexit {code}\n", log.display())).unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
            gh
        };
        (gh, log)
    }

    #[test]
    fn provenance_verification_pins_repo_signer_and_predicate() {
        let mut args: Vec<String> = Vec::new();
        for arg in attestation_args(Path::new("part")) {
            args.push(arg.to_string_lossy().into_owned());
        }
        assert_eq!(
            args,
            [
                "attestation",
                "verify",
                "part",
                "-R",
                "UntaDotMy/lajush",
                "--signer-workflow",
                "UntaDotMy/lajush/.github/workflows/release.yml",
                "--predicate-type",
                "https://slsa.dev/provenance/v1",
            ]
        );
    }

    #[test]
    fn provenance_verification_fails_closed_without_a_working_gh() {
        let (dir, _root) = layout_prefix("attestation_gate");
        let part = dir.join("v0.0.11.part-1");
        std::fs::write(&part, b"new").unwrap();
        let missing = verify_attestation_with(&dir.join("no-such-gh"), &part, "v0.0.11");
        assert!(missing.is_err(), "no gh refuses the update: {missing:?}");
        assert!(missing.unwrap_err().contains("GitHub CLI (gh) is required"));
        let (gh, log) = fake_gh(&dir, 1);
        let refused = verify_attestation_with(&gh, &part, "v0.0.11");
        assert!(refused.is_err(), "a failing gh refuses the update: {refused:?}");
        assert!(refused.unwrap_err().contains("does not verify"));
        let seen = std::fs::read_to_string(&log).unwrap();
        assert!(seen.contains("attestation verify"), "{seen}");
        assert!(seen.contains("--signer-workflow UntaDotMy/lajush/.github/workflows/release.yml"), "{seen}");
        let (gh, _log) = fake_gh(&dir, 0);
        assert_eq!(verify_attestation_with(&gh, &part, "v0.0.11"), Ok(()), "a verifying gh lets the update stage");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_download_goes_on_while_its_file_grows() {
        assert!(grew(None, Some(0)), "the first failure, file there");
        assert!(grew(Some(10), Some(11)));
        assert!(!grew(Some(10), Some(10)), "no progress");
        assert!(!grew(Some(10), Some(9)));
        assert!(!grew(None, None), "no file: a body fetch, or nothing came");
        assert!(!grew(Some(10), None));
    }

    #[test]
    fn a_download_is_bounded_overall() {
        assert_eq!(fetch_limits(true), (Duration::from_secs(30 * 60), 100));
        assert_eq!(fetch_limits(false), (Duration::from_secs(60), 1));
        assert!(fetch_may_retry(true, 99, Duration::from_secs(60), true), "growing, inside both bounds");
        assert!(!fetch_may_retry(true, 100, Duration::from_secs(60), true), "the invocation bound stops it");
        assert!(!fetch_may_retry(true, 1, Duration::from_secs(30 * 60), true), "the time bound stops it");
        assert!(!fetch_may_retry(true, 1, Duration::from_secs(60), false), "no growth stops it");
        assert!(!fetch_may_retry(false, 1, Duration::from_secs(1), true), "a body fetch is one invocation");
    }

    /// Two processes staging the same release do not both download
    /// it (#25): the stage lock is held across the download, a second
    /// stager waits, and once the first has placed the version the
    /// second finds it staged and downloads nothing.
    #[test]
    fn staging_the_same_release_twice_downloads_once() {
        let (_dir, root) = layout_prefix("stage_lock");
        let release = tag("v0.0.9");
        let want = sha256_hex(b"new");
        let held = crate::layout::lock_file(&root.join("v0.0.9.stage.lock"), Duration::from_secs(5), "the stage lock").unwrap();
        let waited = stage_version_wait_with(
            &root,
            &release,
            "https://example.invalid/x",
            &want,
            Duration::from_millis(300),
            &|_, _| Ok(()),
        );
        assert!(waited.is_err(), "a second stager waits for the stage lock: {waited:?}");
        // The first stager places the version, then releases.
        let target = crate::layout::version_exe(&root, "v0.0.9");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"new").unwrap();
        let dir = crate::layout::version_dir(&root, "v0.0.9");
        std::fs::write(dir.join(COPIES[0]), b"new").unwrap();
        std::fs::write(dir.join(COPIES[1]), b"new").unwrap();
        drop(held);
        assert_eq!(
            stage_version_wait_with(
                &root,
                &release,
                "https://example.invalid/x",
                &want,
                Duration::from_secs(5),
                &|_, _| Ok(()),
            ),
            Ok(()),
            "staged by the first: no second download"
        );
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// With no pointer, staged versions are picked by the running
    /// version's lane and floor, never across lanes or below it
    /// (#25); with no floor at all, the release lane alone.
    #[test]
    #[cfg(unix)]
    fn a_missing_pointer_picks_by_lane_and_floor() {
        let (_dir, root) = layout_prefix("missing_pointer_floor");
        for staged in ["v0.0.8", "v0.0.10", "v0.0.11-alpha.1"] {
            stand_in(&crate::layout::version_dir(&root, staged));
        }
        let exe = crate::layout::version_exe(&root, "v0.0.9");
        assert_eq!(staged_tags_newest_first(&root, &exe), vec!["v0.0.10".to_owned()], "same lane, above the floor only");
        // No floor at all (a launcher and an unstamped build): the
        // release lane alone. A stamped build has its own floor, so
        // this half only runs unstamped, as the unit tests build.
        if crate::stamp::this_release().is_none() {
            let launcher = _dir.join("bin").join(crate::layout::program_name());
            assert_eq!(
                staged_tags_newest_first(&root, &launcher),
                vec!["v0.0.10".to_owned(), "v0.0.8".to_owned()],
                "no floor: the release lane alone, newest first"
            );
        }
        let _ = std::fs::remove_dir_all(&_dir);
    }

    #[test]
    fn a_check_is_due_once_an_hour_for_as_long_as_the_server_runs() {
        let hour = Duration::from_secs(60 * 60);
        assert_eq!(next_check_in(None, CHECK_EVERY), Duration::ZERO, "never checked");
        assert_eq!(next_check_in(Some(Ok(hour)), CHECK_EVERY), CHECK_EVERY - hour);
        assert_eq!(next_check_in(Some(Ok(CHECK_EVERY)), CHECK_EVERY), Duration::ZERO);
        assert_eq!(next_check_in(Some(Ok(CHECK_EVERY * 2)), CHECK_EVERY), Duration::ZERO);
        // A check marked in the future (the clock went back): due now.
        let later = std::time::SystemTime::UNIX_EPOCH.duration_since(std::time::SystemTime::now()).map(|_| Duration::ZERO);
        assert_eq!(next_check_in(Some(later), CHECK_EVERY), Duration::ZERO);
        // A configured interval is honoured, not just the default.
        let five_minutes = Duration::from_secs(5 * 60);
        assert_eq!(next_check_in(Some(Ok(Duration::from_secs(100))), five_minutes), Duration::from_secs(200));
        assert_eq!(next_check_in(Some(Ok(five_minutes)), five_minutes), Duration::ZERO);
    }

    /// The update check runs once an hour unless `LAJUSH_UPDATE_CHECK_SECS`
    /// says otherwise (seconds, 5 minutes to a week); a bad value names the
    /// variable instead of falling back silently.
    #[test]
    fn the_update_check_runs_once_an_hour_by_default_and_is_configurable() {
        assert_eq!(CHECK_EVERY, Duration::from_secs(60 * 60));
        assert_eq!(check_every(|_| None), Ok(CHECK_EVERY));
        assert_eq!(check_every(|_| Some("300".into())), Ok(Duration::from_secs(300)));
        assert_eq!(check_every(|_| Some(" 3600 ".into())), Ok(Duration::from_secs(3600)));
        assert_eq!(check_every(|_| Some("604800".into())), Ok(Duration::from_secs(604800)));
        for bad in ["soon", "0", "59", "604801", "-1", ""] {
            let err = check_every(|_| Some(bad.into())).unwrap_err();
            assert!(err.contains("LAJUSH_UPDATE_CHECK_SECS") && err.contains(bad), "{bad}: {err}");
        }
    }

    /// Whether a running server picks a staged update up at its next
    /// request: the relay is on (the default) and the server is not shared,
    /// since a shared core never looks for updates and the relay does not
    /// run when shared comes first.
    #[test]
    fn a_relay_server_picks_a_staged_update_up_at_its_next_request() {
        let mode = |vars: &[(&str, &str)]| relay_mode(|name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string()));
        assert!(mode(&[]), "relay is on by default");
        assert!(mode(&[("LAJUSH_RELAY", "on")]));
        assert!(!mode(&[("LAJUSH_RELAY", "off")]), "direct mode: no relay");
        assert!(!mode(&[("LAJUSH_RELAY", "maybe")]), "not on: no relay");
        assert!(!mode(&[("LAJUSH_SHARED", "on")]), "shared comes first: no relay");
        assert!(!mode(&[("LAJUSH_SHARED", "on"), ("LAJUSH_RELAY", "on")]));
        assert!(mode(&[("LAJUSH_SHARED", "off")]), "shared off: relay runs");
    }

    #[test]
    fn the_setting_is_on_or_off() {
        assert_eq!(enabled(|_| None), Ok(true));
        assert_eq!(enabled(|_| Some("on".into())), Ok(true));
        assert_eq!(enabled(|_| Some("off".into())), Ok(false));
        assert!(enabled(|_| Some("no".into())).unwrap_err().contains("LAJUSH_UPDATE"));
    }

    #[test]
    fn a_staged_update_takes_the_program_s_place() {
        let dir = std::env::temp_dir().join(format!("lajush_update_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("lajush.exe");
        std::fs::write(&exe, "old").unwrap();
        assert_eq!(apply_staged_with(&exe, &|_, _| Ok(())), Ok(false), "nothing staged");
        std::fs::write(beside(&exe, ".update"), "new").unwrap();
        assert_eq!(apply_staged_with(&exe, &|_, _| Ok(())), Ok(true));
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(beside(&exe, ".old")).unwrap(), "old");
        assert!(!beside(&exe, ".update").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Copies of the old program beside it, named as bash runs it, are
    /// updated with it; another file of that name is left alone.
    #[test]
    fn copies_run_as_bash_are_updated_too() {
        let dir = std::env::temp_dir().join(format!("lajush_update_copies_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join(format!("lajush{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&exe, "old").unwrap();
        std::fs::write(dir.join(COPIES[0]), "old").unwrap();
        std::fs::write(dir.join(COPIES[1]), "someone else's").unwrap();
        std::fs::write(beside(&exe, ".update"), "new").unwrap();
        assert_eq!(apply_staged_with(&exe, &|_, _| Ok(())), Ok(true));
        assert_eq!(std::fs::read_to_string(dir.join(COPIES[0])).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(beside(&dir.join(COPIES[0]), ".old")).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(dir.join(COPIES[1])).unwrap(), "someone else's");
        assert!(!beside(&dir.join(COPIES[1]), ".old").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn layout_prefix(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("lajush_update_layout_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib").join("lajush");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        (dir, root)
    }

    /// A stand-in binary that answers `--version`: a copy of /bin/true
    /// under the program's name.
    #[cfg(unix)]
    fn stand_in(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::copy("/bin/true", dir.join(crate::layout::program_name())).unwrap();
    }

    /// A staged version is known by its checksum: the right bytes count
    /// as staged, wrong bytes and a missing binary do not.
    #[test]
    fn a_staged_version_is_known_by_its_checksum() {
        let (_dir, root) = layout_prefix("staged_good");
        let release = tag("v0.0.9");
        assert!(!staged_good(&root, &release, &sha256_hex(b"new")));
        let target = crate::layout::version_exe(&root, "v0.0.9");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"new").unwrap();
        // `staged_good` requires the bash/sh copies beside the binary
        // too: a bare binary is not a staged version.
        let dir = crate::layout::version_dir(&root, "v0.0.9");
        std::fs::write(dir.join(COPIES[0]), b"new").unwrap();
        std::fs::write(dir.join(COPIES[1]), b"new").unwrap();
        assert!(staged_good(&root, &release, &sha256_hex(b"new")));
        assert!(!staged_good(&root, &release, &sha256_hex(b"other")));
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// A staged version's bash/sh copies count only when they are the
    /// binary (or its bytes): a same-length foreign file does not.
    #[test]
    fn a_staged_version_s_copies_must_be_the_binary() {
        let (_dir, root) = layout_prefix("staged_copies");
        let release = tag("v0.0.9");
        let target = crate::layout::version_exe(&root, "v0.0.9");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"new").unwrap();
        let dir = crate::layout::version_dir(&root, "v0.0.9");
        std::fs::write(dir.join(COPIES[0]), b"xxx").unwrap();
        std::fs::write(dir.join(COPIES[1]), b"new").unwrap();
        assert!(!staged_good(&root, &release, &sha256_hex(b"new")), "a same-length foreign copy does not count");
        std::fs::write(dir.join(COPIES[0]), b"new").unwrap();
        assert!(staged_good(&root, &release, &sha256_hex(b"new")));
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// A staged version is applied before it can be pruned away, and a
    /// refused version is pruned with the rest: apply runs first, so a
    /// staged version is swapped to instead of deleted, and the prune
    /// afterwards takes the stale and refused directories.
    #[test]
    #[cfg(unix)]
    fn apply_runs_before_prune_and_a_refused_version_is_pruned() {
        let (_dir, root) = layout_prefix("apply_prune_order");
        stand_in(&crate::layout::version_dir(&root, "v0.0.8"));
        stand_in(&crate::layout::version_dir(&root, "v0.0.9"));
        std::fs::create_dir_all(crate::layout::version_dir(&root, "v0.0.7")).unwrap();
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.8").unwrap();
        let exe = crate::layout::version_exe(&root, "v0.0.8");
        assert_eq!(apply_then_prune_with(&exe, &|_, _| Ok(())), Ok(true), "the staged version applies, not pruned first");
        assert_eq!(crate::layout::read_pointer(&root), Some("v0.0.9".to_owned()));
        assert!(!crate::layout::version_dir(&root, "v0.0.7").exists(), "the stale version is pruned after the apply");
        assert!(crate::layout::version_dir(&root, "v0.0.8").exists(), "the previous version is kept");
        // A refused version is pruned, not kept for inspection: refusal
        // is Ok(false), and the prune after it takes the directory.
        let bad = crate::layout::version_dir(&root, "v0.0.11");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(crate::layout::version_exe(&root, "v0.0.11"), b"not a program").unwrap();
        assert_eq!(apply_then_prune_with(&exe, &|_, _| Ok(())), Ok(false), "the refused version applies nothing");
        assert!(!bad.exists(), "the refused version is pruned");
        assert_eq!(crate::layout::read_pointer(&root), Some("v0.0.9".to_owned()));
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// In the versioned layout the pointer swaps to the newest staged
    /// version, keeps the previous one, and refuses a staged version that
    /// does not run; a second apply swaps nothing.
    #[test]
    #[cfg(unix)]
    fn the_pointer_swaps_to_the_newest_staged_version() {
        let (_dir, root) = layout_prefix("apply_layout");
        stand_in(&crate::layout::version_dir(&root, "v0.0.8"));
        stand_in(&crate::layout::version_dir(&root, "v0.0.9"));
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.8").unwrap();
        // An empty binary and a directory that is no release tag do not count.
        let empty = crate::layout::version_dir(&root, "v0.0.10");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(crate::layout::version_exe(&root, "v0.0.10"), b"").unwrap();
        stand_in(&crate::layout::version_dir(&root, "notes"));
        assert_eq!(newest_staged_tag(&root, &crate::layout::version_exe(&root, "v0.0.8")), Some("v0.0.9".to_owned()));
        let exe = crate::layout::version_exe(&root, "v0.0.8");
        assert_eq!(apply_staged_with(&exe, &|_, _| Ok(())), Ok(true));
        assert_eq!(crate::layout::read_pointer(&root), Some("v0.0.9".to_owned()));
        assert_eq!(crate::layout::read_previous(&root), Some("v0.0.8".to_owned()));
        assert_eq!(apply_staged_with(&exe, &|_, _| Ok(())), Ok(false), "nothing newer staged");
        // A staged version that does not run is refused, pointer untouched,
        // and no version applies, so nothing is swapped to.
        let bad = crate::layout::version_dir(&root, "v0.0.11");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(crate::layout::version_exe(&root, "v0.0.11"), b"not a program").unwrap();
        assert_eq!(newest_staged_tag(&root, &crate::layout::version_exe(&root, "v0.0.8")), Some("v0.0.11".to_owned()));
        assert_eq!(apply_staged_with(&exe, &|_, _| Ok(())), Ok(false), "the refused version blocks nothing; it just does not apply");
        assert_eq!(crate::layout::read_pointer(&root), Some("v0.0.9".to_owned()));
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// A refused newest staged version does not block an older good one:
    /// apply tries newest first and swaps to the older good version.
    #[test]
    #[cfg(unix)]
    fn a_refused_newest_staged_version_falls_back_to_an_older_good_one() {
        let (_dir, root) = layout_prefix("apply_fallback");
        stand_in(&crate::layout::version_dir(&root, "v0.0.8"));
        stand_in(&crate::layout::version_dir(&root, "v0.0.10"));
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.8").unwrap();
        let bad = crate::layout::version_dir(&root, "v0.0.11");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(crate::layout::version_exe(&root, "v0.0.11"), b"not a program").unwrap();
        let exe8 = crate::layout::version_exe(&root, "v0.0.8");
        assert_eq!(staged_tags_newest_first(&root, &exe8), vec!["v0.0.11".to_owned(), "v0.0.10".to_owned()]);
        let exe = crate::layout::version_exe(&root, "v0.0.8");
        assert_eq!(apply_staged_with(&exe, &|_, _| Ok(())), Ok(true));
        assert_eq!(crate::layout::read_pointer(&root), Some("v0.0.10".to_owned()));
        assert_eq!(crate::layout::read_previous(&root), Some("v0.0.8".to_owned()));
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// A refused staged version is probed once per apply, not twice:
    /// the swap's refusal is the classification, so apply does not
    /// probe again to tell a refusal from a failed write (#25).
    #[test]
    #[cfg(unix)]
    fn a_refused_staged_version_is_probed_once() {
        let (_dir, root) = layout_prefix("probe_once");
        stand_in(&crate::layout::version_dir(&root, "v0.0.8"));
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.8").unwrap();
        let counter = _dir.join("probes.txt");
        let bad = crate::layout::version_dir(&root, "v0.0.9");
        std::fs::create_dir_all(&bad).unwrap();
        let candidate = crate::layout::version_exe(&root, "v0.0.9");
        std::fs::write(&candidate, format!("#!/bin/sh\necho x >> '{}'\nexit 1\n", counter.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755)).unwrap();
        let exe = crate::layout::version_exe(&root, "v0.0.8");
        assert_eq!(apply_staged_with(&exe, &|_, _| Ok(())), Ok(false), "the refused version does not apply");
        let probes = std::fs::read_to_string(&counter).unwrap_or_default().lines().count();
        assert_eq!(probes, 1, "the refused candidate is probed exactly once");
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// In the versioned layout the bash/sh copies beside the launcher are
    /// made sure to exist as launcher copies; a foreign file of that name
    /// is left alone.
    #[test]
    fn copies_beside_the_launcher_are_made_sure_to_exist() {
        let (dir, root) = layout_prefix("copies_layout");
        let launcher = dir.join("bin").join(crate::layout::program_name());
        std::fs::write(&launcher, b"launcher").unwrap();
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.8").unwrap();
        let exe = crate::layout::version_exe(&root, "v0.0.8");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"v8").unwrap();
        assert_eq!(update_copies(&exe, &exe), Vec::<String>::new());
        for name in COPIES {
            assert_eq!(std::fs::read(dir.join("bin").join(name)).unwrap(), b"launcher");
        }
        std::fs::write(dir.join("bin").join(COPIES[0]), b"someone else's").unwrap();
        assert_eq!(update_copies(&exe, &exe), Vec::<String>::new());
        assert_eq!(std::fs::read(dir.join("bin").join(COPIES[0])).unwrap(), b"someone else's");
        let _ = std::fs::remove_dir_all(&dir);
    }


    /// An already-staged copy whose attestation does not verify is
    /// never trusted on its checksum alone: staging tries a checked
    /// download instead (which fails here), and only a verifying
    /// staged copy is left as it is without a download.
    #[test]
    fn an_unverified_already_staged_copy_is_not_trusted() {
        let (_dir, root) = layout_prefix("staged_unverified");
        let release = tag("v0.0.9");
        let want = sha256_hex(b"new");
        let target = crate::layout::version_exe(&root, "v0.0.9");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"new").unwrap();
        let dir = crate::layout::version_dir(&root, "v0.0.9");
        std::fs::write(dir.join(COPIES[0]), b"new").unwrap();
        std::fs::write(dir.join(COPIES[1]), b"new").unwrap();
        let refused = stage_version_wait_with(
            &root,
            &release,
            "https://example.invalid/x",
            &want,
            Duration::from_secs(5),
            &|_, _| Err("no attestation".into()),
        );
        assert!(refused.is_err(), "unverified staged copy is not accepted: {refused:?}");
        assert_eq!(
            stage_version_wait_with(
                &root,
                &release,
                "https://example.invalid/x",
                &want,
                Duration::from_secs(5),
                &|_, _| Ok(()),
            ),
            Ok(()),
            "verified staged copy needs no download"
        );
        let _ = std::fs::remove_dir_all(&_dir);
        let dir = std::env::temp_dir().join(format!("lajush_update_single_unverified_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("lajush.exe");
        std::fs::write(&exe, "old").unwrap();
        std::fs::write(beside(&exe, ".update"), "new").unwrap();
        let want = sha256_hex(b"new");
        let refused = stage_single_with(&exe, "https://example.invalid/x", &want, "v0.0.9", &|_, _| Err("no attestation".into()));
        assert!(refused.is_err(), "unverified staged file is not accepted: {refused:?}");
        assert_eq!(stage_single_with(&exe, "https://example.invalid/x", &want, "v0.0.9", &|_, _| Ok(())), Ok(()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Apply re-verifies: a staged update whose attestation does not
    /// verify is refused in both layouts and the running program and
    /// pointer are untouched.
    #[test]
    fn apply_refuses_a_staged_update_that_does_not_verify() {
        let dir = std::env::temp_dir().join(format!("lajush_update_apply_unverified_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("lajush.exe");
        std::fs::write(&exe, "old").unwrap();
        std::fs::write(beside(&exe, ".update"), "new").unwrap();
        let refused = apply_staged_with(&exe, &|_, _| Err("no attestation".into()));
        assert!(refused.is_err(), "unverified staged update is not applied: {refused:?}");
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "old");
        assert!(beside(&exe, ".update").exists(), "the refused update stays for inspection");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn apply_refuses_an_unverified_staged_version() {
        let (_dir, root) = layout_prefix("apply_unverified");
        stand_in(&crate::layout::version_dir(&root, "v0.0.8"));
        stand_in(&crate::layout::version_dir(&root, "v0.0.9"));
        std::fs::write(crate::layout::pointer_path(&root), "v0.0.8").unwrap();
        let exe = crate::layout::version_exe(&root, "v0.0.8");
        assert_eq!(apply_staged_with(&exe, &|_, _| Err("no attestation".into())), Ok(false), "nothing unverified applies");
        assert_eq!(crate::layout::read_pointer(&root), Some("v0.0.8".to_owned()));
        let _ = std::fs::remove_dir_all(&_dir);
    }

    /// A dev build (no release stamp, as under `cargo test`) is left as a
    /// single file: migration is for release builds only.
    #[test]
    fn a_dev_build_is_left_as_a_single_file() {
        assert_eq!(crate::stamp::this_release(), None, "test builds are dev builds");
        let dir = std::env::temp_dir().join(format!("lajush_update_dev_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(crate::layout::program_name());
        std::fs::write(&exe, b"dev").unwrap();
        assert_eq!(ensure_layout(&exe), Ok(None));
        assert_eq!(std::fs::read(&exe).unwrap(), b"dev");
        assert!(!dir.join("lib").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
