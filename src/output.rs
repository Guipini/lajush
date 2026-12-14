//! A command's output as the server keeps it for a reply.
//!
//! What a terminal would not show is left out first: escape sequences
//! (colour, cursor moves, titles) and, on each line, everything before its
//! last carriage return, which a progress display overwrites. A line's own
//! `\r\n` stays.
//!
//! Up to the cap all of that is kept. Past it the first and the last whole
//! lines that fit in half the cap each are kept, and a line naming the lines
//! cut stands between them; one line longer than the cap is cut by bytes
//! instead. All the raw bytes then go to a file the line names, so the agent
//! can read exactly the part it needs, in this session or a later one: the
//! file survives the server ending (#54) until a later [`sweep`] removes it
//! as older than a day or past the total cap, oldest first. Retention is
//! best-effort, not a promise the file is there for a day. Bytes are decoded
//! only at the end, so a character split across chunks is never broken.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// Where cut output is kept whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputFiles {
    /// The folder for the files; made when first needed.
    pub dir: PathBuf,
    /// Most bytes one file holds; output past it is not kept.
    pub file_cap: u64,
    /// Most bytes all kept files in the folder hold together; past it the
    /// oldest are removed as new ones are made and at each [`sweep`].
    pub total_cap: u64,
}

/// Start of every kept file's name.
const PREFIX: &str = "lajush-output-";

/// Raw bytes held in memory before a file is started even with nothing cut
/// yet: a progress display can write far more than it leaves on screen.
const RAW_HOLD: usize = 1024 * 1024;

/// Longest unfinished line held back for a carriage return that may yet
/// overwrite it; past it the line is kept as it stands.
const LINE_HOLD: usize = 64 * 1024;

/// Age past which a kept file is removed by [`sweep`].
const STALE: Duration = Duration::from_secs(24 * 60 * 60);

/// A kept file younger than this is never evicted by another process's
/// [`sweep`] for the total cap: a reply naming it may still be read. The
/// cap across processes is therefore best-effort, not a hard bound while
/// many servers write at once.
const EVICT_GRACE: Duration = Duration::from_secs(5 * 60);

/// Files kept by this process and not yet removed.
static KEPT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Creates `path` for kept output, private to its owner where the system
/// has file modes: kept output can hold anything a command printed, and it
/// now outlives the server (#54).
fn create_private(path: &Path) -> std::io::Result<File> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Makes a new file in `files.dir` to keep output in. A name already taken
/// by a file an earlier server left behind is skipped for the next number,
/// so a cut output still gets its file (and its `[summary:]` lines) instead
/// of failing on the collision: pids are reused, and files younger than a
/// day survive [`sweep`], so `<pid>-<n>` can already exist when a new
/// server starts.
pub(crate) fn new_kept_file(files: &OutputFiles) -> std::io::Result<(PathBuf, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(&files.dir)?;
    for _ in 0..1024 {
        let name = format!("{PREFIX}{}-{}.txt", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = files.dir.join(name);
        match create_private(&path) {
            Ok(file) => {
                KEPT.lock().unwrap_or_else(PoisonError::into_inner).push(path.clone());
                return Ok((path, file));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "no free name for a kept output file"))
}

/// Removes this process's oldest kept files in `files.dir` while together
/// they hold more than `files.total_cap` bytes; the newest stays.
pub(crate) fn keep_under_cap(files: &OutputFiles) {
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut sizes: Vec<(usize, u64)> = Vec::new();
    for (i, path) in kept.iter().enumerate() {
        if path.parent() == Some(files.dir.as_path()) {
            sizes.push((i, std::fs::metadata(path).map_or(0, |m| m.len())));
        }
    }
    let mut total: u64 = sizes.iter().map(|&(_, n)| n).sum();
    let mut gone = Vec::new();
    for &(i, n) in &sizes[..sizes.len().saturating_sub(1)] {
        if total <= files.total_cap {
            break;
        }
        let _ = std::fs::remove_file(&kept[i]);
        total -= n;
        gone.push(i);
    }
    for i in gone.into_iter().rev() {
        kept.remove(i);
    }
}

/// Bounds the kept files in `files.dir` across processes (#54): removes
/// ones older than a day, then, while together they hold more than
/// `files.total_cap` bytes, the oldest first. One written in the last
/// [`EVICT_GRACE`] is not evicted for the cap, so a pointer a live reply
/// just named is not pulled away; the cap is best-effort while servers run
/// side by side. Only lajush's own kept files are touched, and a symlink
/// is never followed or removed.
pub fn sweep(files: &OutputFiles) {
    let Ok(entries) = std::fs::read_dir(&files.dir) else { return };
    let now = SystemTime::now();
    let mut kept: Vec<(SystemTime, u64, PathBuf, bool)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(PREFIX) {
            continue;
        }
        // symlink_metadata: a link wearing a kept file's name is not one.
        let Ok(meta) = entry.path().symlink_metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else { continue };
        if now.duration_since(modified).is_ok_and(|age| age > STALE) {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        let evictable = now.duration_since(modified).is_ok_and(|age| age > EVICT_GRACE);
        kept.push((modified, meta.len(), entry.path(), evictable));
    }
    let mut total: u64 = kept.iter().map(|&(_, n, _, _)| n).sum();
    kept.sort_by_key(|&(modified, _, _, _)| modified);
    for (_, n, path, evictable) in kept {
        if total <= files.total_cap {
            break;
        }
        if evictable && std::fs::remove_file(&path).is_ok() {
            total -= n;
        }
    }
}

/// One output stream, cleaned and capped at a fixed number of bytes.
pub struct Capped {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    head_cap: usize,
    tail_cap: usize,
    /// Bytes after cleaning, kept or not.
    total: u64,
    /// Line ends after cleaning.
    newlines: u64,
    last: Option<u8>,
    clean: Cleaner,
    raw: Raw,
    /// The summary of a cut output, started once the output outgrows what a
    /// reply keeps (when there is a file to name).
    summary: Option<Summary>,
}

/// The raw bytes, for the file a cut names.
enum Raw {
    /// No file is wanted.
    Off,
    /// Held until it is clear whether a file is needed.
    Held(Vec<u8>, OutputFiles),
    /// Going to a file.
    File { file: File, path: PathBuf, written: u64, total: u64, cap: u64 },
    /// The file could not be made or written.
    Failed(String),
}

impl Capped {
    /// Keeps at most `cap` bytes (at least one), with no file for the rest.
    pub fn new(cap: usize) -> Self {
        let head_cap = cap.max(1).div_ceil(2);
        Self {
            head: Vec::new(),
            tail: VecDeque::new(),
            head_cap,
            tail_cap: cap.max(1) - head_cap,
            total: 0,
            newlines: 0,
            last: None,
            clean: Cleaner::default(),
            raw: Raw::Off,
            summary: None,
        }
    }

    /// Keeps at most `cap` bytes, and all the raw bytes in a file under
    /// `files` once some are cut.
    pub fn with_files(cap: usize, files: &OutputFiles) -> Self {
        Self { raw: Raw::Held(Vec::new(), files.clone()), ..Self::new(cap) }
    }

    /// Adds bytes the command wrote.
    pub fn push(&mut self, bytes: &[u8]) {
        let mut clean = std::mem::take(&mut self.clean);
        clean.feed(bytes, &mut |b| self.keep(b));
        self.clean = clean;
        let over = self.total > (self.head_cap + self.tail_cap) as u64;
        match &mut self.raw {
            Raw::Held(held, _) => {
                held.extend_from_slice(bytes);
                if over || held.len() > RAW_HOLD {
                    self.start_file();
                }
            }
            Raw::File { file, written, total, cap, .. } => {
                *total += bytes.len() as u64;
                let room = usize::try_from(cap.saturating_sub(*written)).unwrap_or(usize::MAX).min(bytes.len());
                if room > 0 {
                    match file.write_all(&bytes[..room]) {
                        Ok(()) => *written += room as u64,
                        Err(e) => self.raw = Raw::Failed(e.to_string()),
                    }
                }
            }
            Raw::Off | Raw::Failed(_) => {}
        }
    }

    /// Moves the held raw bytes to a new file.
    fn start_file(&mut self) {
        if !matches!(self.raw, Raw::Held(..)) {
            return;
        }
        let Raw::Held(held, files) = std::mem::replace(&mut self.raw, Raw::Off) else { return };
        let (path, mut file) = match new_kept_file(&files) {
            Ok(made) => made,
            Err(e) => {
                self.raw = Raw::Failed(e.to_string());
                return;
            }
        };
        let room = usize::try_from(files.file_cap).unwrap_or(usize::MAX).min(held.len());
        if let Err(e) = file.write_all(&held[..room]) {
            self.raw = Raw::Failed(e.to_string());
            return;
        }
        keep_under_cap(&files);
        self.raw = Raw::File { file, path, written: room as u64, total: held.len() as u64, cap: files.file_cap };
    }

    /// Adds cleaned bytes.
    fn keep(&mut self, mut bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let over = self.total + bytes.len() as u64 > (self.head_cap + self.tail_cap) as u64;
        if over && self.summary.is_none() && !matches!(self.raw, Raw::Off) {
            // Nothing is cut yet: the head and the tail hold all of it so far.
            let mut summary = Summary::new();
            summary.feed(&self.head);
            let (front, back) = self.tail.as_slices();
            summary.feed(front);
            summary.feed(back);
            self.summary = Some(summary);
        }
        if let Some(summary) = &mut self.summary {
            summary.feed(bytes);
        }
        self.total += bytes.len() as u64;
        self.newlines += bytes.iter().filter(|&&b| b == b'\n').count() as u64;
        self.last = bytes.last().copied();
        let room = self.head_cap - self.head.len();
        let (to_head, rest) = bytes.split_at(room.min(bytes.len()));
        self.head.extend_from_slice(to_head);
        bytes = rest;
        if bytes.len() >= self.tail_cap {
            self.tail.clear();
            self.tail.extend(&bytes[bytes.len() - self.tail_cap..]);
            return;
        }
        let over = (self.tail.len() + bytes.len()).saturating_sub(self.tail_cap);
        self.tail.drain(..over);
        self.tail.extend(bytes);
    }

    /// Bytes after cleaning so far, cut or not, counting a line still held
    /// back for a carriage return that may overwrite it.
    pub fn total(&self) -> u64 {
        self.total + self.clean.line.len() as u64
    }

    /// Cleaned bytes held now; never more than the cap.
    pub fn held(&self) -> usize {
        self.head.len() + self.tail.len()
    }

    /// The kept output as text. Invalid UTF-8 becomes U+FFFD. When bytes were
    /// cut, a line naming them, and the file holding them all, stands where
    /// they were.
    pub fn finish(self) -> String {
        self.finish_kept().0
    }

    /// [`Capped::finish`], and the file holding the raw output when some was
    /// cut and the file could be made.
    pub fn finish_kept(mut self) -> (String, Option<KeptFile>) {
        let mut clean = std::mem::take(&mut self.clean);
        clean.end(&mut |b| self.keep(b));
        let dropped = self.total - self.held() as u64;
        if dropped > 0 {
            self.start_file();
        }
        let Self { mut head, tail, total, newlines, last, raw, summary, .. } = self;
        let mut tail = Vec::from(tail);
        if dropped == 0 {
            if let Raw::File { path, .. } = raw {
                forget(&path);
            }
            head.append(&mut tail);
            return (String::from_utf8_lossy(&head).into_owned(), None);
        }
        let mut kept = None;
        let raw = match raw {
            Raw::File { mut file, path, written, total, .. } => {
                let _ = file.flush();
                let text = slashed(&path);
                kept = Some(KeptFile { path, whole: written == total });
                Ok((text, written, total))
            }
            Raw::Failed(e) => Err(e),
            Raw::Off | Raw::Held(..) => Err(String::new()),
        };
        // Whole lines: the head up to its last line end, the tail from its first.
        let head_lines = head.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let tail_from = tail.iter().position(|&b| b == b'\n').map_or(tail.len(), |i| i + 1);
        let unended = u64::from(last != Some(b'\n'));
        if head_lines > 0 || tail_from < tail.len() {
            head.truncate(head_lines);
            let tail = &tail[tail_from..];
            let lines = newlines + unended;
            let kept_after = tail.iter().filter(|&&b| b == b'\n').count() as u64 + if tail.is_empty() { 0 } else { unended };
            let first = head.iter().filter(|&&b| b == b'\n').count() as u64 + 1;
            let end = lines - kept_after;
            let read = |path: &str| format!("sed -n '{first},{end}p' \"{path}\"");
            let marker = marker(&format!("lines {first}-{end} of {lines}"), &raw, read);
            let summary = kept.as_ref().and(summary).map(|s| s.render(Some((first, end)))).unwrap_or_default();
            return (format!("{}{marker}\n{summary}{}", String::from_utf8_lossy(&head), String::from_utf8_lossy(tail)), kept);
        }
        let head_cut = incomplete_end(&head);
        head.truncate(head.len() - head_cut);
        let tail_cut = tail.iter().take(3).take_while(|&&b| is_continuation(b)).count();
        let tail = &tail[tail_cut..];
        let first = head.len() as u64 + 1;
        let end = total - tail.len() as u64;
        let read = |path: &str| format!("head -c {end} \"{path}\" | tail -c +{first}");
        let marker = marker(&format!("bytes {first}-{end} of {total}"), &raw, read);
        let summary = kept.as_ref().and(summary).map(|s| s.render(None)).unwrap_or_default();
        (format!("{}\n{marker}\n{summary}{}", String::from_utf8_lossy(&head), String::from_utf8_lossy(tail)), kept)
    }
}

/// Most error and warning lines a summary quotes, errors first.
const QUOTED: usize = 5;

/// Most quote candidates of each kind a summary keeps while gathering.
/// Past it the kept candidates are thinned to every other one, so they
/// still cover the whole stream instead of only its start (#54).
const CANDIDATES: usize = 256;

/// Most files a summary names.
const NAMED: usize = 8;

/// Most bytes of a cut output a summary reads.
const SUMMARY_SCAN: u64 = 4 * 1024 * 1024;

/// A quoted error or warning line: its number and its text.
type Quote = (u64, String);

/// The lines summing up a cut output, gathered as the output comes, so that
/// nothing is read back once the command has ended (that read held up the
/// reply after a timeout). When most lines start with a file name (as `grep
/// -n` and compilers print them), the files most named, with their counts;
/// and the error and warning lines, counted, at most [`QUOTED`] quoted with
/// their line numbers from the lines a reply leaves out, since it shows the
/// others: errors first, warnings only in slots errors leave, spread over
/// the part cut so a middle error is shown, not only the first few (#54).
/// Only the first [`SUMMARY_SCAN`] bytes count.
///
/// Also used by CLI `run` ([`crate::cli`]): its raw cap feeds the same
/// summary, so a cut run prints the same `[summary:]` lines as the MCP path.
pub(crate) struct Summary {
    /// The line still coming.
    partial: Vec<u8>,
    /// Bytes in the whole lines counted, and whether more came past the scan.
    read: u64,
    over: bool,
    lines: u64,
    named: usize,
    /// Each file named: the order it was first seen in, and its count.
    files: std::collections::HashMap<Vec<u8>, (usize, usize)>,
    errors: usize,
    warnings: usize,
    /// Quotable lines of each kind, thinned as they grow past
    /// [`CANDIDATES`] so they cover the whole stream.
    error_lines: Vec<Quote>,
    warning_lines: Vec<Quote>,
}

impl Summary {
    pub(crate) fn new() -> Self {
        Self {
            partial: Vec::new(),
            read: 0,
            over: false,
            lines: 0,
            named: 0,
            files: std::collections::HashMap::new(),
            errors: 0,
            warnings: 0,
            error_lines: Vec::new(),
            warning_lines: Vec::new(),
        }
    }

    pub(crate) fn feed(&mut self, mut bytes: &[u8]) {
        while !self.over && !bytes.is_empty() {
            let Some(end) = bytes.iter().position(|&b| b == b'\n') else {
                self.partial.extend_from_slice(bytes);
                self.over = self.read + self.partial.len() as u64 > SUMMARY_SCAN;
                return;
            };
            let length = (self.partial.len() + end + 1) as u64;
            if self.read + length > SUMMARY_SCAN {
                self.over = true;
                return;
            }
            let line = if self.partial.is_empty() {
                bytes[..end].to_vec()
            } else {
                let mut whole = std::mem::take(&mut self.partial);
                whole.extend_from_slice(&bytes[..end]);
                whole
            };
            self.read += length;
            self.count(&line);
            bytes = &bytes[end + 1..];
        }
    }

    fn count(&mut self, line: &[u8]) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        self.lines += 1;
        if let Some(name) = file_named(line) {
            self.named += 1;
            let first = self.files.len();
            self.files.entry(name.to_vec()).or_insert((first, 0)).1 += 1;
        }
        let (count, quotes) = match issue(line) {
            Some(true) => (&mut self.errors, &mut self.error_lines),
            Some(false) => (&mut self.warnings, &mut self.warning_lines),
            None => return,
        };
        *count += 1;
        if quotes.len() >= CANDIDATES {
            // Thin to every other candidate: the ones kept still span the
            // stream so far, and newer ones keep arriving at full density.
            let mut at = 0;
            quotes.retain(|_| {
                at += 1;
                at % 2 == 1
            });
        }
        let shown: String = String::from_utf8_lossy(line).trim().chars().take(160).collect();
        quotes.push((self.lines, shown));
    }

    /// The summary lines, quoting from the lines `cut` (first and last,
    /// counted from 1) when the reply leaves lines out. With `None` every
    /// quoted line is shown: the byte-cut case, as CLI `run` cuts by bytes.
    pub(crate) fn render(mut self, cut: Option<(u64, u64)>) -> String {
        if !self.over && !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.read += line.len() as u64 + 1;
            self.count(&line);
        }
        let scope = if self.over { format!(" (first {} bytes read)", self.read) } else { String::new() };
        // Errors first; warnings fill only the slots errors leave (#54).
        let mut quoted = spread(self.error_lines, cut, QUOTED);
        let mut warning_lines = spread(self.warning_lines, cut, QUOTED - quoted.len());
        quoted.append(&mut warning_lines);
        quoted.sort_unstable_by_key(|&(number, _)| number);
        let mut out = String::new();
        // One file is enough: a cut output whose lines mostly name a
        // single file (one-file grep, one-file compiler run) still names
        // a file, as the README promises; the half-of-all-lines guard
        // below is what keeps stray file-looking lines out.
        if !self.files.is_empty() && self.named as u64 * 2 >= self.lines {
            let mut most: Vec<(Vec<u8>, (usize, usize))> = self.files.into_iter().collect();
            most.sort_by(|a, b| b.1.1.cmp(&a.1.1).then(a.1.0.cmp(&b.1.0)));
            let list: Vec<String> =
                most.iter().take(NAMED).map(|(name, (_, count))| format!("{} ({count})", String::from_utf8_lossy(name))).collect();
            let more = if most.len() > NAMED { ", …" } else { "" };
            let lines = if self.named == 1 { "line" } else { "lines" };
            let files = if most.len() == 1 { "file" } else { "files" };
            out.push_str(&format!("[summary: {} {lines} name {} {files}: {}{more}{scope}]\n", self.named, most.len(), list.join(", ")));
        }
        let (errors, warnings) = (self.errors, self.warnings);
        if errors + warnings > 0 {
            let count = |n: usize, what: &str| format!("{n} {what} line{}", if n == 1 { "" } else { "s" });
            let kinds = [(errors, "error"), (warnings, "warning")];
            let counts: Vec<String> = kinds.iter().filter(|(n, _)| *n > 0).map(|&(n, w)| count(n, w)).collect();
            out.push_str(&format!("[summary: {}{scope}]\n", counts.join(", ")));
            out.extend(quoted.into_iter().map(|(number, shown)| format!("[line {number}: {shown}]\n")));
        }
        out
    }
}

/// Up to `limit` of `quotes` from the lines `cut` leaves out (all of them
/// when `cut` is `None`, the byte-cut case), spread by line position over
/// that part: the candidate nearest each of the first, quarter, middle,
/// three-quarter and last positions, so a middle error is quoted instead
/// of only the first few cut (#54). Deterministic; ties go to the earlier
/// line. Fewer candidates than the limit are all kept.
fn spread(quotes: Vec<Quote>, cut: Option<(u64, u64)>, limit: usize) -> Vec<Quote> {
    let wanted = |n: u64| cut.is_none_or(|(first, end)| (first..=end).contains(&n));
    let pool: Vec<Quote> = quotes.into_iter().filter(|q| wanted(q.0)).collect();
    if pool.len() <= limit {
        return pool;
    }
    let (first, last) = (pool.first().unwrap().0, pool.last().unwrap().0);
    let mut chosen: Vec<usize> = Vec::new();
    for step in 0..limit {
        // A limit of 1 takes the middle candidate.
        let target = if limit == 1 { first + (last - first) / 2 } else { first + (last - first) * step as u64 / (limit - 1) as u64 };
        let nearest = pool
            .iter()
            .enumerate()
            .filter(|(i, _)| !chosen.contains(i))
            .min_by_key(|&(_, q)| (q.0.abs_diff(target), q.0))
            .map(|(i, _)| i);
        if let Some(i) = nearest {
            chosen.push(i);
        }
    }
    // A target landing on an already-chosen candidate leaves a slot: fill
    // it with the candidate farthest from every chosen line.
    while chosen.len() < limit {
        let farthest = pool
            .iter()
            .enumerate()
            .filter(|(i, _)| !chosen.contains(i))
            .max_by_key(|&(_, q)| (chosen.iter().map(|&c| q.0.abs_diff(pool[c].0)).min().unwrap_or(u64::MAX), std::cmp::Reverse(q.0)))
            .map(|(i, _)| i);
        match farthest {
            Some(i) => chosen.push(i),
            None => break,
        }
    }
    chosen.sort_unstable();
    chosen.into_iter().map(|i| pool[i].clone()).collect()
}

/// Whether `hay` holds `needle`, ASCII case ignored.
fn holds(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle))
}

/// The file a line starts with, as in `src/a.rs:12:…`: a name with no
/// spaces holding a `.` or `/`, before a `:`; a drive letter's colon is
/// part of the name.
///
/// A name whose segment after the last `.` is all ASCII digits is not a
/// file: it is an IP address (`192.168.1.1`), a dotted date (`2026.12.13`)
/// or a version (`1.2.3`). Real files with an all-digit last segment
/// (`data.001`, `libfoo.so.1`) are refused too — rare in grep/compiler
/// output, and far cheaper than summarising every one-server log as
/// "1 file". A hostname still passes (`server01.example.com`, segment
/// `com` is not digits): this rule does not fix hostnames.
fn file_named(line: &[u8]) -> Option<&[u8]> {
    let colon = |from: usize| line[from..].iter().position(|&b| b == b':').map(|i| from + i);
    let mut end = colon(0)?;
    if end == 1 && matches!(line.get(2), Some(b'/' | b'\\')) {
        end = colon(2)?;
    }
    let name = &line[..end];
    let spaced = name.iter().any(|&b| b == b' ' || b == b'\t');
    let plain = !name.is_empty() && !spaced && name.iter().any(|&b| matches!(b, b'.' | b'/' | b'\\'));
    if !plain {
        return None;
    }
    // The segment after the last dot: all digits means an address, a date
    // or a version, not a file.
    let tail = name.rsplit(|&b| b == b'.').next().unwrap_or(name);
    if !tail.is_empty() && tail.iter().all(|&b| b.is_ascii_digit()) {
        return None;
    }
    Some(name)
}

/// Whether `line` holds `level` as a standalone uppercase token, as log
/// lines print it (`ERROR code=…`, `[WARN] …`): bounded by bytes that are
/// not letters, digits or `_`, so `ERRORS`, `HAS_ERROR_FLAG` and
/// `MYERROR` do not count, and a zero counter (`ERROR=0`) does not either.
/// Bare lowercase words are not levels: `error handling completed` and
/// `no errors found` stay uncounted (#54).
fn has_level(line: &[u8], level: &[u8]) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    line.windows(level.len()).enumerate().any(|(i, w)| {
        w == level
            && (i == 0 || !word(line[i - 1]))
            && match line.get(i + level.len()).copied() {
                None => true,
                Some(b) if word(b) => false,
                // A counter reading zero is a count, not a report.
                Some(b'=') => !(line.get(i + level.len() + 1) == Some(&b'0')
                    && line.get(i + level.len() + 2).is_none_or(|&b| !b.is_ascii_digit() && b != b'.')),
                Some(_) => true,
            }
    })
}

/// Whether a line reports an error (`Some(true)`) or a warning
/// (`Some(false)`), as compilers, test runners, tools and logs print them.
/// A line holding both is an error.
fn issue(line: &[u8]) -> Option<bool> {
    const ERRORS: [&[u8]; 4] = [b"error:", b"error[", b"panicked at", b"fatal:"];
    const WARNINGS: [&[u8]; 2] = [b"warning:", b"warning["];
    if ERRORS.iter().any(|e| holds(line, e)) || line.windows(6).any(|w| w == b"FAILED") || has_level(line, b"ERROR") {
        Some(true)
    } else if WARNINGS.iter().any(|w| holds(line, w)) || has_level(line, b"WARN") || has_level(line, b"WARNING") {
        Some(false)
    } else {
        None
    }
}

/// A file holding all of a stream that was cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptFile {
    pub path: PathBuf,
    /// The file holds every byte: it did not reach its cap.
    pub whole: bool,
}

/// `path` with forward slashes, as a reply names it.
pub fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Keeps `text` in a new file under `files`, surviving the server (#54)
/// until a later [`sweep`] bounds it.
pub fn keep_text(files: &OutputFiles, text: &str) -> std::io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(&files.dir)?;
    let path = files.dir.join(format!("{PREFIX}{}-note-{}.txt", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let mut file = create_private(&path)?;
    KEPT.lock().unwrap_or_else(PoisonError::into_inner).push(path.clone());
    file.write_all(text.as_bytes())?;
    keep_under_cap(files);
    Ok(path)
}

/// The line standing for a cut: what was cut, and the command that prints
/// that part from the file holding all of it.
fn marker(cut: &str, raw: &Result<(String, u64, u64), String>, read: impl Fn(&str) -> String) -> String {
    match raw {
        Ok((path, written, total)) if written < total => format!("[... {cut} cut; the first {written} bytes are in \"{path}\" ...]"),
        Ok((path, ..)) => format!("[... {cut} cut: {} ...]", read(path)),
        Err(e) if e.is_empty() => format!("[... {cut} cut ...]"),
        Err(e) => format!("[... {cut} cut; the whole output could not be kept: {e} ...]"),
    }
}

/// Stops tracking a file no reply names, and removes it.
fn forget(path: &Path) {
    KEPT.lock().unwrap_or_else(PoisonError::into_inner).retain(|p| p != path);
    let _ = std::fs::remove_file(path);
}

/// Where the cleaner is inside an escape sequence.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Escape {
    #[default]
    None,
    /// After ESC.
    Start,
    /// A control sequence: ESC `[`, up to a final byte.
    Csi,
    /// ESC and intermediate bytes (as in ESC `(` `B`), up to a final byte.
    Intermediate,
    /// A string: ESC `]`, `P`, `X`, `^` or `_`, up to BEL or ESC `\`.
    Text,
    /// ESC inside a string.
    TextEsc,
}

/// Leaves out escape sequences and overwritten text, a byte at a time.
#[derive(Default)]
struct Cleaner {
    /// The line so far, held back while a carriage return may overwrite it.
    line: Vec<u8>,
    escape: Escape,
    /// A carriage return was the last byte; what follows decides its meaning.
    cr: bool,
}

impl Cleaner {
    fn feed(&mut self, bytes: &[u8], out: &mut impl FnMut(&[u8])) {
        // The common case, plain lines, goes out whole.
        if self.escape == Escape::None && !self.cr && !bytes.iter().any(|&b| b == 0x1b || b == b'\r') {
            match bytes.iter().rposition(|&b| b == b'\n') {
                Some(i) if self.line.is_empty() => out(&bytes[..=i]),
                Some(i) => {
                    self.line.extend_from_slice(&bytes[..=i]);
                    out(&self.line);
                    self.line.clear();
                }
                None => {}
            }
            let rest = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
            self.line.extend_from_slice(&bytes[rest..]);
        } else {
            for &b in bytes {
                self.byte(b, out);
            }
        }
        if self.escape == Escape::None && !self.cr && self.line.len() > LINE_HOLD {
            out(&self.line);
            self.line.clear();
        }
    }

    fn byte(&mut self, b: u8, out: &mut impl FnMut(&[u8])) {
        const ESC: u8 = 0x1b;
        self.escape = match (self.escape, b) {
            (Escape::Start, b'[') => Escape::Csi,
            (Escape::Start, b']' | b'P' | b'X' | b'^' | b'_') => Escape::Text,
            (Escape::Start | Escape::Intermediate, 0x20..=0x2f) => Escape::Intermediate,
            (Escape::Start | Escape::Intermediate, _) | (Escape::Csi, 0x40..=0x7e) | (Escape::Text, 0x07) | (Escape::TextEsc, _) => {
                Escape::None
            }
            (Escape::Csi, _) => Escape::Csi,
            (Escape::Text, ESC) => Escape::TextEsc,
            (Escape::Text, _) => Escape::Text,
            (Escape::None, _) => {
                self.plain(b, out);
                return;
            }
        };
    }

    fn plain(&mut self, b: u8, out: &mut impl FnMut(&[u8])) {
        if self.cr {
            match b {
                b'\n' => {
                    self.cr = false;
                    self.line.extend_from_slice(b"\r\n");
                    out(&self.line);
                    self.line.clear();
                    return;
                }
                b'\r' => return,
                _ => {
                    self.cr = false;
                    self.line.clear();
                }
            }
        }
        match b {
            0x1b => self.escape = Escape::Start,
            b'\r' => self.cr = true,
            b'\n' => {
                self.line.push(b'\n');
                out(&self.line);
                self.line.clear();
            }
            _ => self.line.push(b),
        }
    }

    /// Gives out the last line; a carriage return at the very end
    /// overwrote nothing.
    fn end(&mut self, out: &mut impl FnMut(&[u8])) {
        self.cr = false;
        out(&self.line);
        self.line.clear();
    }
}

fn is_continuation(b: u8) -> bool {
    b & 0xC0 == 0x80
}

/// How many bytes at the end of `b` start a character that is not complete.
fn incomplete_end(b: &[u8]) -> usize {
    for back in 1..=b.len().min(3) {
        let lead = b[b.len() - back];
        if is_continuation(lead) {
            continue;
        }
        let needs = match lead {
            0xF0.. => 4,
            0xE0.. => 3,
            0xC0.. => 2,
            _ => 1,
        };
        return if needs > back { back } else { 0 };
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(cap: usize, pieces: &[&[u8]]) -> Capped {
        let mut c = Capped::new(cap);
        for p in pieces {
            c.push(p);
        }
        c
    }

    #[test]
    fn output_under_the_cap_is_kept_whole() {
        let e = "é".as_bytes();
        let c = feed(16, &[b"ab", &e[..1], &e[1..], b"", b"cd"]);
        assert_eq!(c.total(), 6);
        assert_eq!(c.finish(), "abécd");
        assert_eq!(feed(6, &[b"abcdef"]).finish(), "abcdef");
        assert_eq!(feed(1, &[]).finish(), "");
    }

    #[test]
    fn a_character_across_the_half_way_point_is_not_cut() {
        // cap 4: head holds 2 bytes, tail 2; "aé" + "b" fills it exactly.
        let c = feed(4, &["aé".as_bytes(), b"b"]);
        assert_eq!(c.finish(), "aéb");
    }

    #[test]
    fn output_over_the_cap_keeps_whole_lines_from_both_ends() {
        let c = feed(10, &[b"1\n2\n3\n4\n5\n6\n", b"7\n8\n9\n"]);
        assert_eq!(c.finish(), "1\n2\n[... lines 3-7 of 9 cut ...]\n8\n9\n");
        // An unended last line counts as a line.
        assert_eq!(feed(10, &[b"1\n2\n3\n4\n5\n6\n7\n8\n9"]).finish(), "1\n2\n[... lines 3-7 of 9 cut ...]\n8\n9");
    }

    #[test]
    fn a_line_longer_than_the_cap_is_cut_by_bytes() {
        let c = feed(10, &[b"0123456789", b"abcdefghij"]);
        assert_eq!(c.total(), 20);
        assert_eq!(c.finish(), "01234\n[... bytes 6-15 of 20 cut ...]\nfghij");
    }

    #[test]
    fn cuts_move_to_character_boundaries() {
        // A 6-byte cap over "ééé…" keeps 3 + 3 bytes: the head would end and
        // the tail start inside a character.
        let text = "é".repeat(20);
        let out = feed(6, &[text.as_bytes()]).finish();
        assert!(!out.contains('\u{fffd}'), "{out:?}");
        let (head, rest) = out.split_once("\n[... bytes ").unwrap();
        let (range, tail) = rest.split_once(" of 40 cut ...]\n").unwrap();
        let (first, end) = range.split_once('-').unwrap();
        assert!(head.chars().all(|ch| ch == 'é') && tail.chars().all(|ch| ch == 'é'));
        assert_eq!((first.parse::<usize>().unwrap(), end.parse::<usize>().unwrap()), (head.len() + 1, 40 - tail.len()));
    }

    #[test]
    fn invalid_bytes_become_replacement_characters() {
        assert_eq!(feed(8, &[b"a\xffb"]).finish(), "a\u{fffd}b");
    }

    #[test]
    fn memory_stays_bounded_for_huge_output() {
        let chunk = vec![b'x'; 65_527];
        let mut c = Capped::new(32 * 1024);
        for _ in 0..1600 {
            c.push(&chunk);
            assert!(c.held() <= 32 * 1024);
        }
        assert_eq!(c.total(), 65_527 * 1600);
        let out = c.finish();
        assert!(out.len() < 33 * 1024 && out.ends_with('x'));
    }

    #[test]
    fn escape_sequences_and_overwritten_text_are_left_out() {
        let cases: [(&[&str], &str); 11] = [
            (&["\x1b[31mred\x1b[0m plain\n"], "red plain\n"),
            (&["\x1b[3", "1mred\x1b", "[0m\n"], "red\n"),
            (&["\x1b]0;title\x07x\n"], "x\n"),
            (&["\x1b]0;title\x1b\\x\n"], "x\n"),
            (&["\x1b(Bx\n"], "x\n"),
            (&["get 10%\rget 50%\r", "get 100%\n"], "get 100%\n"),
            (&["abcdef\rxy\n"], "xy\n"),
            (&["abcdef\r\x1b[Kxy\n"], "xy\n"),
            (&["a\r", "\nb\r\n"], "a\r\nb\r\n"),
            (&["a\r\r\n"], "a\r\n"),
            (&["done\r"], "done"),
        ];
        for (pieces, want) in cases {
            let bytes: Vec<&[u8]> = pieces.iter().map(|p| p.as_bytes()).collect();
            assert_eq!(feed(1000, &bytes).finish(), want, "{pieces:?}");
        }
    }

    fn files_in(name: &str) -> OutputFiles {
        let dir = std::env::temp_dir().join(format!("lajush_output_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        OutputFiles { dir, file_cap: 1 << 30, total_cap: 1 << 30 }
    }

    /// The `[summary: …]` and `[line N: …]` lines after a cut's marker.
    fn summary(out: &str) -> Vec<&str> {
        out.lines().filter(|l| l.starts_with("[summary: ") || l.starts_with("[line ")).collect()
    }

    #[test]
    fn a_cut_search_output_is_summarised_by_file() {
        let files = files_in("summary_search");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for (file, n) in [("src/a.rs", 40), ("src/b.rs", 12), ("lib/c.go", 3)] {
            for i in 0..n {
                text.push_str(&format!("{file}:{}:    let x = {i};\n", i + 1));
            }
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert_eq!(summary(&out), ["[summary: 55 lines name 3 files: src/a.rs (40), src/b.rs (12), lib/c.go (3)]"], "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_output_naming_one_file_is_summarised() {
        // One file named by most lines is enough: a single-file grep or
        // compiler run is the common case, and the cut lines do name a file.
        let files = files_in("summary_one_file");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for i in 1..=300 {
            text.push_str(&format!("src/a.rs:{i}:    let x = {i};\n"));
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert_eq!(summary(&out), ["[summary: 300 lines name 1 file: src/a.rs (300)]"], "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_single_long_file_line_is_summarised_in_the_singular() {
        let files = files_in("summary_one_line");
        let mut c = Capped::with_files(10, &files);
        c.push(b"src/a.rs:1: a very long line that is cut\n");
        let out = c.finish();
        assert_eq!(summary(&out), ["[summary: 1 line name 1 file: src/a.rs (1)]"], "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_output_where_file_lines_are_a_minority_has_no_file_summary() {
        // The half-of-all-lines guard stays: a few file-looking lines among
        // other output are not a file summary.
        let files = files_in("summary_minority");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for i in 1..=300 {
            if i % 3 == 0 {
                text.push_str(&format!("src/a.rs:{i}:    let x = {i};\n"));
            } else {
                text.push_str(&format!("step {i}\n"));
            }
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert!(summary(&out).is_empty(), "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    /// A dotted token whose last segment is all digits is not a file: an IP
    /// address, a dotted date or a version must not be summarised as one.
    #[test]
    fn a_cut_log_naming_an_ip_address_has_no_file_summary() {
        let files = files_in("summary_ip");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for _ in 1..=300 {
            text.push_str("192.168.1.1:8080: GET /index\n");
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert!(summary(&out).is_empty(), "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_log_naming_a_second_ip_address_has_no_file_summary() {
        let files = files_in("summary_ip2");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for _ in 1..=300 {
            text.push_str("10.0.0.5:9000: connected\n");
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert!(summary(&out).is_empty(), "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_log_naming_a_dotted_date_has_no_file_summary() {
        let files = files_in("summary_dotted_date");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for _ in 1..=300 {
            text.push_str("2026.12.13: rotation done\n");
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert!(summary(&out).is_empty(), "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_log_naming_a_version_has_no_file_summary() {
        let files = files_in("summary_version");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for _ in 1..=300 {
            text.push_str("1.2.3: release notes\n");
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert!(summary(&out).is_empty(), "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_output_naming_a_bare_filename_is_still_summarised() {
        // Positive control for the all-digit rule: a bare filename with no
        // slash (`main.rs:12:`) is still a file summary, as the one-file
        // fix promises.
        let files = files_in("summary_bare_filename");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for i in 1..=300 {
            text.push_str(&format!("main.rs:{i}:    let x = {i};\n"));
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert_eq!(summary(&out), ["[summary: 300 lines name 1 file: main.rs (300)]"], "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_output_names_its_error_and_warning_lines() {
        let files = files_in("summary_errors");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for i in 1..=300 {
            match i {
                120 => text.push_str("error[E0308]: mismatched types\n"),
                130 => text.push_str("warning: unused variable: `x`\n"),
                200 => text.push_str("test parse::tests::bad ... FAILED\n"),
                _ => text.push_str(&format!("   Compiling crate{i} v0.1.0\n")),
            }
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert_eq!(
            summary(&out),
            [
                "[summary: 2 error lines, 1 warning line]",
                "[line 120: error[E0308]: mismatched types]",
                "[line 130: warning: unused variable: `x`]",
                "[line 200: test parse::tests::bad ... FAILED]",
            ],
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn kept_files_past_the_total_cap_go_oldest_first() {
        let files = OutputFiles { total_cap: 5000, ..files_in("total_cap") };
        let mut paths = Vec::new();
        for _ in 0..4 {
            let mut c = Capped::with_files(100, &files);
            c.push("x\n".repeat(1000).as_bytes());
            paths.push(c.finish_kept().1.unwrap().path);
        }
        let left: Vec<bool> = paths.iter().map(|p| p.exists()).collect();
        assert_eq!(left, [false, false, true, true]);
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_summary_quotes_errors_first_and_only_from_the_part_cut() {
        let files = files_in("summary_cut_part");
        let mut c = Capped::with_files(200, &files);
        let mut text: String = (1..=3).map(|i| format!("warning: w{i}\n")).collect();
        for i in 4..=300 {
            match i {
                100..=106 => text.push_str(&format!("warning: middle {i}\n")),
                150 => text.push_str("error: a\n"),
                151 => text.push_str("error: b\n"),
                _ => text.push_str(&format!("step {i}\n")),
            }
        }
        c.push(text.as_bytes());
        let out = c.finish();
        // Errors first; the three warning slots left spread over the cut
        // warnings (first, middle, last), not the first three.
        let want = [
            "[summary: 2 error lines, 10 warning lines]",
            "[line 100: warning: middle 100]",
            "[line 103: warning: middle 103]",
            "[line 106: warning: middle 106]",
            "[line 150: error: a]",
            "[line 151: error: b]",
        ];
        assert_eq!(summary(&out), want, "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_summary_quotes_cleaned_lines() {
        let files = files_in("summary_clean");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for i in 1..=300 {
            match i {
                150 => text.push_str("\x1b[31merror\x1b[0m: \x1b[1mbad thing\x1b[0m\n"),
                160 => text.push_str("working 10%\rworking 99%\rwarning: slow\n"),
                _ => text.push_str(&format!("step {i}\n")),
            }
        }
        c.push(text.as_bytes());
        let out = c.finish();
        let want = ["[summary: 1 error line, 1 warning line]", "[line 150: error: bad thing]", "[line 160: warning: slow]"];
        assert_eq!(summary(&out), want, "{out:?}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_summary_reads_only_the_start_of_a_huge_output() {
        let files = files_in("summary_huge");
        let mut c = Capped::with_files(200, &files);
        // 14-byte lines: the first 4 MiB end mid-line, which is left out.
        c.push("src/a.rs:1: x\nsrc/b.rs:2: y\n".repeat(200_000).as_bytes());
        let out = c.finish();
        let want = "[summary: 299593 lines name 2 files: src/a.rs (149797), src/b.rs (149796) (first 4194302 bytes read)]";
        assert_eq!(summary(&out), [want]);
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_output_is_still_summarised_when_its_kept_file_name_is_taken() {
        let files = files_in("summary_collision");
        // A stale file left by an earlier server with this pid can squat on
        // the name the next kept file would take: learn that number, then
        // squat on the next 512, so the cut below must skip taken names to
        // keep its file (and its summary).
        let (first, _) = new_kept_file(&files).unwrap();
        let name = first.file_name().unwrap().to_string_lossy().into_owned();
        let taken: u64 = name.rsplit('-').next().unwrap().trim_end_matches(".txt").parse().unwrap();
        let _ = std::fs::remove_file(&first);
        std::fs::create_dir_all(&files.dir).unwrap();
        for n in taken + 1..=taken + 512 {
            let _ = std::fs::write(files.dir.join(format!("lajush-output-{}-{n}.txt", std::process::id())), b"stale\n");
        }
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for i in 1..=300 {
            if i == 150 {
                text.push_str("error: boom\n");
            } else {
                text.push_str(&format!("line {i}\n"));
            }
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert_eq!(summary(&out), ["[summary: 1 error line]", "[line 150: error: boom]"], "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    /// #54: uppercase `ERROR` lines without a colon are error lines, and
    /// the quotes spread over the cut part so a middle error is shown, not
    /// only the first few cut.
    #[test]
    fn a_cut_log_of_uppercase_errors_quotes_a_middle_one() {
        let files = files_in("summary_uppercase");
        let mut c = Capped::with_files(4096, &files);
        let mut text = String::new();
        for i in 1..=5000 {
            if i % 25 == 0 {
                text.push_str(&format!("ERROR code=ERR{i:04} path=/srv/app/file{i}.rs detail=failure-{i}\n"));
            } else {
                text.push_str(&format!("INFO request {i} ok latency_ms={}\n", i % 89));
            }
        }
        text.push_str("summary: 200 errors in 5000 lines\n");
        c.push(text.as_bytes());
        let out = c.finish();
        let shown = summary(&out);
        assert_eq!(shown.first(), Some(&"[summary: 200 error lines]"), "{out}");
        assert!(shown.iter().any(|l| l.contains("ERR2500")), "{shown:?}");
        assert!(shown.len() <= 6, "at most five quotes: {shown:?}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    /// The uppercase level tokens stand alone: counters and names holding
    /// them are not issues, and bare lowercase words are not either.
    #[test]
    fn uppercase_level_tokens_stand_alone() {
        let files = files_in("summary_levels");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for i in 1..=300 {
            match i {
                120 => text.push_str("ERROR code=ERR1 failed\n"),
                121 => text.push_str("[ERROR] request failed\n"),
                122 => text.push_str("12:34:56 ERROR timeout\n"),
                130 => text.push_str("WARN retrying\n"),
                131 => text.push_str("[WARNING] deprecated\n"),
                140 => text.push_str("ERRORS=0\n"),
                141 => text.push_str("ERROR=0 WARN=0\n"),
                142 => text.push_str("HAS_ERROR_FLAG=1 MYERROR x\n"),
                143 => text.push_str("no errors found\n"),
                144 => text.push_str("error handling completed\n"),
                _ => text.push_str(&format!("step {i}\n")),
            }
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert_eq!(summary(&out).first(), Some(&"[summary: 3 error lines, 2 warning lines]"), "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    /// Warnings never take a quote slot an error could use (#54, build.log).
    #[test]
    fn warnings_do_not_take_error_quote_slots() {
        let files = files_in("summary_error_slots");
        let mut c = Capped::with_files(200, &files);
        let mut text = String::new();
        for i in 1..=300 {
            match i {
                100..=109 => text.push_str(&format!("warning: w{i}\n")),
                150..=159 => text.push_str(&format!("error: e{i}\n")),
                _ => text.push_str(&format!("step {i}\n")),
            }
        }
        c.push(text.as_bytes());
        let out = c.finish();
        let shown = summary(&out);
        assert_eq!(shown.first(), Some(&"[summary: 10 error lines, 10 warning lines]"), "{out}");
        assert_eq!(shown.len(), 6, "five quotes: {shown:?}");
        assert!(shown[1..].iter().all(|l| l.contains("error: e")), "{shown:?}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    /// Quote candidates cover a long stream, not only its first errors:
    /// with 2,000 errors cut, one near the middle is quoted.
    #[test]
    fn summary_quotes_cover_a_long_stream() {
        let files = files_in("summary_long");
        let mut c = Capped::with_files(4096, &files);
        let mut text = String::new();
        for i in 1..=20_000 {
            if i % 10 == 0 {
                text.push_str(&format!("ERROR code=ERR{i} failed\n"));
            } else {
                text.push_str(&format!("INFO request {i} ok\n"));
            }
        }
        c.push(text.as_bytes());
        let out = c.finish();
        let shown = summary(&out);
        assert_eq!(shown.first(), Some(&"[summary: 2000 error lines]"), "{shown:?}");
        let numbers: Vec<u64> = shown[1..]
            .iter()
            .filter_map(|l| l.strip_prefix("[line ").and_then(|r| r.split(':').next()).and_then(|n| n.parse().ok()))
            .collect();
        assert!(numbers.iter().any(|n| (9_000..=11_000).contains(n)), "{numbers:?}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    /// #54: kept files survive the server; a later sweep removes ones older
    /// than a day and, past the total cap, the oldest first, but never one
    /// that is not lajush's.
    #[test]
    fn sweep_bounds_kept_files_across_processes() {
        let files = OutputFiles { total_cap: 1000, ..files_in("sweep_cap") };
        std::fs::create_dir_all(&files.dir).unwrap();
        let aged = |name: &str, bytes: usize, hours: u64| {
            let path = files.dir.join(name);
            std::fs::write(&path, vec![b'x'; bytes]).unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(hours * 3600)).unwrap();
            path
        };
        let stale = aged("lajush-output-999999-0.txt", 10, 25);
        let oldest = aged("lajush-output-999999-1.txt", 600, 3);
        let newer = aged("lajush-output-999999-2.txt", 600, 2);
        let unrelated = aged("other.txt", 600, 30);
        sweep(&files);
        assert!(!stale.exists(), "older than a day");
        assert!(!oldest.exists(), "oldest past the total cap");
        assert!(newer.exists(), "under the cap once the oldest goes");
        assert!(unrelated.exists(), "not a kept file");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let files = files_in("private");
        let mut c = Capped::with_files(100, &files);
        c.push("x\n".repeat(1000).as_bytes());
        let path = c.finish_kept().1.unwrap().path;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn plain_or_uncut_output_has_no_summary() {
        let files = files_in("summary_none");
        let mut c = Capped::with_files(200, &files);
        c.push((1..=500).map(|i| format!("{i}\n")).collect::<String>().as_bytes());
        assert!(summary(&c.finish()).is_empty());
        let mut c = Capped::with_files(2000, &files);
        c.push(b"src/a.rs:1:error: x\n");
        assert_eq!(c.finish(), "src/a.rs:1:error: x\n");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn overwritten_text_does_not_count_against_the_cap() {
        let mut c = Capped::new(100);
        for i in 0..10_000 {
            c.push(format!("\rprogress {i}").as_bytes());
        }
        c.push(b"\n");
        assert_eq!(c.finish(), "progress 9999\n");
    }
}
