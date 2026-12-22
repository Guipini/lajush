//! A command's output as the server keeps it for a reply: cleaned of what a terminal would not show (escape sequences, text that a carriage return overwrites), and held to the [`Room`] a reply has for it.
//! What a longer output shows, and what becomes of the file that then holds all of it (#54), is in `docs/mcp.md` ("What a reply shows"). Bytes are decoded only at the end, so a character split across chunks is never broken.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use memchr::{memchr, memchr2, memrchr};

use crate::fold::{Fold, Folder};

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

/// What replaces a secret in output.
const REDACTED: &[u8] = b"[redacted]";

/// Longest value prefix scanned to decide a match; a decided long value is
/// swallowed whole, so scanning stays bounded however long the value is.
const MAX_DECIDE: usize = 128;

/// Longest key or scheme looked back over for an assignment or URL.
const MAX_KEY: usize = 128;

/// Longest run of spaces held or scanned around a separator or scheme.
const MAX_SPACES: usize = 1024;

/// Longest URL userinfo held undecided while waiting for its `@`.
const MAX_USERINFO: usize = 4096;

/// @param b: one byte.
fn key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// @param b: one byte.
fn alnum_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

/// @param b: one byte.
fn alnum_underscore_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// @param b: one byte.
fn token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

/// @param b: one byte.
fn upper_digit_byte(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit()
}

/// @param b: one byte.
fn auth_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'~' || b == b'+' || b == b'/' || b == b'=' || b == b'-'
}

/// @param b: one byte.
fn google_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// @param b: one byte.
fn value_byte(b: u8) -> bool {
    !(b == b' '
        || b == b'\t'
        || b == b'\r'
        || b == b'\n'
        || b == b'"'
        || b == b'\''
        || b == b'`'
        || b == b','
        || b == b';'
        || b == b'}'
        || b == b']'
        || b == b')'
        || b == b'<'
        || b == b'>'
        || b == b'|'
        || b == b'('
        || b == b'['
        || b == b'{')
}

/// @param b: one byte.
fn hash_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'$' || b == b'.' || b == b'/' || b == b'=' || b == b',' || b == b'+' || b == b'-' || b == b'_'
}

/// @param bytes: bytes to count; @param ok: byte test.
fn count_run(bytes: &[u8], ok: fn(u8) -> bool) -> usize {
    count_run_limited(bytes, ok, usize::MAX)
}

/// @param bytes: bytes to count; @param ok: byte test; @param limit: most counted.
fn count_run_limited(bytes: &[u8], ok: fn(u8) -> bool, limit: usize) -> usize {
    let mut n = 0;
    while n < bytes.len() && n < limit && ok(bytes[n]) {
        n += 1;
    }
    n
}

/// One provider prefix: prefix, least run after it, run byte test, exact run.
type Prefix = (&'static [u8], usize, fn(u8) -> bool, bool);

/// How the tokens of known providers start.
const PREFIXES: &[Prefix] = &[
    (b"github_pat_", 20, alnum_underscore_byte, false),
    (b"ghp_", 20, alnum_byte, false),
    (b"gho_", 20, alnum_byte, false),
    (b"ghu_", 20, alnum_byte, false),
    (b"ghs_", 20, alnum_byte, false),
    (b"ghr_", 20, alnum_byte, false),
    (b"glpat-", 20, token_byte, false),
    (b"xoxb-", 10, token_byte, false),
    (b"xoxp-", 10, token_byte, false),
    (b"xoxa-", 10, token_byte, false),
    (b"xoxr-", 10, token_byte, false),
    (b"xoxs-", 10, token_byte, false),
    (b"sk_live_", 16, alnum_byte, false),
    (b"rk_live_", 16, alnum_byte, false),
    (b"sk_test_", 16, alnum_byte, false),
    (b"rk_test_", 16, alnum_byte, false),
    (b"sk-ant-", 20, token_byte, false),
    (b"sk-proj-", 20, token_byte, false),
    (b"hf_", 20, alnum_byte, false),
    (b"npm_", 20, alnum_byte, false),
    (b"ya29.", 20, google_byte, false),
    (b"AKIA", 16, upper_digit_byte, true),
    (b"ASIA", 16, upper_digit_byte, true),
    (b"AIza", 35, token_byte, true),
    (b"sk-", 32, alnum_byte, false),
];

/// Words before a secret, in either case.
const WORDS: &[&[u8]] = &[b"authorization", b"bearer", b"basic"];

/// Which bytes may start a secret or stand before one, by the byte itself and whether a letter or digit is before it:
/// bit N says that one with N as its lowest five bits may follow. Zero is a byte that starts nothing there.
static STARTS: [[u32; 2]; 256] = starts();

const fn starts() -> [[u32; 2]; 256] {
    let mut table = [[0; 2]; 256];
    table[b'=' as usize] = [u32::MAX; 2];
    table[b':' as usize] = [u32::MAX; 2];
    table[b'<' as usize] = [u32::MAX; 2];
    table[b'/' as usize] = [bit(b'/'); 2];
    table[b'-' as usize][0] = bit(b'-');
    let mut n = 0;
    while n < PREFIXES.len() {
        let prefix = PREFIXES[n].0;
        table[prefix[0] as usize][0] |= bit(prefix[1]);
        n += 1;
    }
    n = 0;
    while n < WORDS.len() {
        let word = WORDS[n];
        table[word[0] as usize][0] |= bit(word[1]);
        table[word[0].to_ascii_uppercase() as usize][0] |= bit(word[1]);
        n += 1;
    }
    table
}

/// 1 for each letter and digit, to index [`STARTS`].
static ALNUM: [u8; 256] = {
    let mut table = [0; 256];
    let mut b = 0;
    while b < table.len() {
        table[b] = (b as u8).is_ascii_alphanumeric() as u8;
        b += 1;
    }
    table
};

/// @param b: a byte. @returns the bit for it in [`STARTS`] and [`ENDS`], the same for both cases of a letter.
const fn bit(b: u8) -> u32 {
    1 << (b & 31)
}

/// Where the redactor is in a stream.
#[derive(Clone, Copy, Default)]
enum State {
    #[default]
    Normal,
    PrivateKey,
    Swallow(fn(u8) -> bool),
    SwallowQuote(u8, bool, u8),
}

/// How a value was introduced, for false-positive exceptions.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ValueContext {
    Strict,
    Typed,
    SpacedEquals,
}

/// One authority scan already done, in stream coordinates.
#[derive(Clone, Copy)]
struct AuthorityScan {
    from: usize,
    end: usize,
    last_at: Option<usize>,
    first_colon: Option<usize>,
    value_len: usize,
    value_digits: bool,
}

/// Host validity after an `@`, updated one byte at a time.
#[derive(Clone, Copy)]
struct HostState {
    name_len: usize,
    name_ok: bool,
    has_dot: bool,
    local_ok: bool,
    in_port: bool,
    port_len: usize,
    port_ok: bool,
}

impl Default for HostState {
    fn default() -> Self {
        Self { name_len: 0, name_ok: true, has_dot: false, local_ok: true, in_port: false, port_len: 0, port_ok: true }
    }
}

impl HostState {
    /// @param b: one host byte, not `@`, `/` or a delimiter.
    fn note(&mut self, b: u8) {
        if self.in_port {
            self.port_len += 1;
            self.port_ok &= b.is_ascii_digit();
        } else if b == b':' {
            self.in_port = true;
        } else {
            self.name_ok &= b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
            self.has_dot |= b == b'.';
            self.local_ok &= self.name_len < 9 && b.eq_ignore_ascii_case(&b"localhost"[self.name_len]);
            self.name_len += 1;
        }
    }

    fn valid(&self) -> bool {
        if self.name_len == 0 || !self.name_ok {
            return false;
        }
        if self.in_port && (self.port_len == 0 || !self.port_ok) {
            return false;
        }
        if self.has_dot || self.in_port {
            return true;
        }
        self.name_len == 9 && self.local_ok
    }
}

/// The `@` search after a slash in a URL password, in stream coordinates.
/// Bytes before `end` were examined once; `valid` holds finalized hosts.
#[derive(Default)]
struct UserinfoScan {
    start: usize,
    end: usize,
    valid: Vec<usize>,
    valid_from: usize,
    seg_at: Option<usize>,
    host: HostState,
    active: bool,
}

impl UserinfoScan {
    /// @param pos: stream position of the byte; @param b: one scanned byte.
    fn note(&mut self, pos: usize, b: u8) {
        match b {
            b'@' => {
                self.seg_at = Some(pos);
                self.host = HostState::default();
            }
            b'/' => self.finish_segment(),
            _ => {
                if self.seg_at.is_some() {
                    self.host.note(b);
                }
            }
        }
    }

    fn finish_segment(&mut self) {
        if let Some(at) = self.seg_at.take()
            && self.host.valid()
        {
            self.valid.push(at);
        }
        self.host = HostState::default();
    }

    /// @param from: authority start; @param end: slash before the search.
    fn chosen(&mut self, from: usize, end: usize) -> Option<usize> {
        while self.valid_from < self.valid.len() && self.valid[self.valid_from] <= end + 1 {
            self.valid_from += 1;
        }
        if self.valid_from > 1024 && self.valid_from * 2 >= self.valid.len() {
            self.valid.drain(..self.valid_from);
            self.valid_from = 0;
        }
        let limit = from + MAX_USERINFO;
        if let Some(at) = self.seg_at
            && at > end + 1
            && at <= limit
            && self.host.valid()
        {
            return Some(at);
        }
        let slice = &self.valid[self.valid_from..];
        let (mut lo, mut hi) = (0, slice.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if slice[mid] <= limit {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo > 0 && slice[lo - 1] > end + 1 { Some(slice[lo - 1]) } else { None }
    }
}

/// One match decision at a position in the pending bytes.
enum Hit {
    No,
    Maybe(usize),
    Yes { keep_until: usize, end: usize, extra: &'static [u8], then: State },
}

/// One key marker decision: no marker, a marker that more bytes may
/// complete, or a marker ending at the given offset.
enum Marker {
    No,
    Maybe,
    Yes(usize),
}

/// @param text: text to redact; @param redact: whether redaction is on.
pub(crate) fn redact_text(text: &str, redact: bool) -> String {
    if !redact {
        return text.to_owned();
    }
    let mut redactor = Redactor::default();
    let mut out = redactor.feed(text.as_bytes());
    out.extend_from_slice(&redactor.end());
    String::from_utf8_lossy(&out).into_owned()
}

/// A streaming redactor for high-confidence credential shapes in one stream.
/// A tail more bytes could complete into a shape is held back, bounded above.
#[derive(Default)]
pub(crate) struct Redactor {
    pending: Vec<u8>,
    prev: Option<u8>,
    state: State,
    base: usize,
    /// Colour sequences held for reinsertion, by stripped-stream offset.
    escapes: std::collections::VecDeque<(usize, Vec<u8>)>,
    /// Where the stripper is inside an escape sequence.
    escape: Escape,
    /// The colour sequence being read, when it may be kept.
    csi: Vec<u8>,
    authority_scan: Option<AuthorityScan>,
    userinfo_scan: UserinfoScan,
}

impl Redactor {
    /// @param bytes: the next output bytes.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        if self.escape == Escape::None && memchr(0x1b, bytes).is_none() {
            return self.feed_stripped(bytes);
        }
        let mut stripped = Vec::with_capacity(bytes.len());
        self.strip_escapes(bytes, &mut stripped);
        self.feed_stripped(&stripped)
    }

    /// @param bytes: output bytes. @param stripped: bytes with escape sequences left out.
    fn strip_escapes(&mut self, mut bytes: &[u8], stripped: &mut Vec<u8>) {
        loop {
            if self.escape == Escape::None {
                let plain = memchr(0x1b, bytes).unwrap_or(bytes.len());
                stripped.extend_from_slice(&bytes[..plain]);
                bytes = &bytes[plain..];
            }
            let Some((&byte, rest)) = bytes.split_first() else { return };
            bytes = rest;
            self.escape = match (self.escape, byte) {
                (Escape::Start, b'[') => {
                    self.csi = vec![0x1b, b'['];
                    Escape::Csi
                }
                (Escape::Start, b']') => Escape::Text,
                (Escape::Start, b'P') => Escape::Text,
                (Escape::Start, b'X') => Escape::Text,
                (Escape::Start, b'^') => Escape::Text,
                (Escape::Start, b'_') => Escape::Text,
                (Escape::Start | Escape::Intermediate, 0x20..=0x2f) => Escape::Intermediate,
                (Escape::Csi, 0x40..=0x7e) => {
                    let mut params_ok = true;
                    for param in &self.csi[2..] {
                        params_ok = params_ok && (param.is_ascii_digit() || *param == b';');
                    }
                    let keep = (byte == b'm' || byte == b'K') && self.csi.len() <= 131072 && params_ok;
                    if keep {
                        self.csi.push(byte);
                        let at = self.base + self.pending.len() + stripped.len();
                        let sequence = std::mem::take(&mut self.csi);
                        self.escapes.push_back((at, sequence));
                    } else {
                        self.csi.clear();
                    }
                    Escape::None
                }
                (Escape::Csi, _) => {
                    if self.csi.len() <= 131072 {
                        self.csi.push(byte);
                    }
                    Escape::Csi
                }
                (Escape::Text, 0x07) | (Escape::TextEsc, _) => Escape::None,
                (Escape::Text, 0x1b) => Escape::TextEsc,
                (Escape::Text, _) => Escape::Text,
                (Escape::Start | Escape::Intermediate, _) => Escape::None,
                (Escape::None, 0x1b) => Escape::Start,
                (Escape::None, _) => {
                    stripped.push(byte);
                    Escape::None
                }
            };
        }
    }

    /// @param upto: stripped offset. @param out: receives kept sequences at or before it.
    fn take_escapes(&mut self, upto: usize, out: &mut Vec<u8>) {
        while let Some(&(at, _)) = self.escapes.front() {
            if at > upto {
                break;
            }
            if let Some((_, sequence)) = self.escapes.pop_front() {
                out.extend_from_slice(&sequence);
            }
        }
    }

    /// @param before: stripped offset; sequences before it are dropped.
    fn drop_escapes(&mut self, before: usize) {
        while let Some(&(at, _)) = self.escapes.front() {
            if at >= before {
                break;
            }
            self.escapes.pop_front();
        }
    }

    /// @param bytes: the next output bytes, escape sequences already left out.
    fn feed_stripped(&mut self, bytes: &[u8]) -> Vec<u8> {
        if matches!(self.state, State::Normal)
            && self.escapes.is_empty()
            && self.pending.is_empty()
            && !bytes
                .chunks(1024)
                .any(|part| part.iter().fold(false, |found, b| found | b.is_ascii_alphabetic() | matches!(b, b'-' | b'/' | b'<')))
        {
            if let Some(last) = bytes.last() {
                self.prev = Some(*last);
            }
            self.base += bytes.len();
            return bytes.to_vec();
        }
        let mut out = Vec::new();
        let mut bytes = bytes;
        if let State::Swallow(ok) = self.state {
            let n = count_run(bytes, ok);
            self.base += n;
            self.drop_escapes(self.base);
            if n == bytes.len() {
                if n > 0 {
                    self.prev = Some(b'0');
                }
                return out;
            }
            self.state = State::Normal;
            self.prev = Some(b'0');
            bytes = &bytes[n..];
        }
        if let State::SwallowQuote(quote, escaped, tail) = self.state {
            match find_closing(bytes, quote, escaped, tail) {
                None => {
                    if !bytes.is_empty() {
                        self.prev = Some(b'0');
                    }
                    self.state = State::SwallowQuote(quote, escaped, tail_run(bytes, tail));
                    self.base += bytes.len();
                    self.drop_escapes(self.base);
                    return out;
                }
                Some((_, resume)) => {
                    self.base += resume;
                    self.drop_escapes(self.base);
                    if escaped {
                        out.push(b'\\');
                    }
                    out.push(quote);
                    self.prev = Some(quote);
                    self.state = State::Normal;
                    bytes = &bytes[resume..];
                }
            }
        }
        self.pending.extend_from_slice(bytes);
        if matches!(self.state, State::PrivateKey) {
            self.process_key(&mut out);
        } else {
            self.scan(&mut out, false);
        }
        out
    }

    pub(crate) fn end(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        match self.state {
            State::Swallow(_) | State::SwallowQuote(..) => self.state = State::Normal,
            State::PrivateKey => {
                self.clear_pending();
                self.state = State::Normal;
            }
            State::Normal => self.scan(&mut out, true),
        }
        self.take_escapes(usize::MAX, &mut out);
        let mut params_ok = true;
        for param in self.csi.get(2..).unwrap_or(&[]) {
            params_ok = params_ok && (param.is_ascii_digit() || *param == b';');
        }
        if self.escape == Escape::Csi && self.csi.len() <= 131072 && params_ok {
            out.extend_from_slice(&self.csi);
        }
        self.escape = Escape::None;
        self.csi.clear();
        out
    }

    /// @param out: receives redacted bytes; @param to: pending bytes before this offset go out.
    fn emit(&mut self, out: &mut Vec<u8>, to: usize) {
        let mut pos = 0;
        while let Some(&(at, _)) = self.escapes.front() {
            if at > self.base + to {
                break;
            }
            let Some((at, sequence)) = self.escapes.pop_front() else { break };
            let rel = at.saturating_sub(self.base).min(to);
            if rel > pos {
                out.extend_from_slice(&self.pending[pos..rel]);
                pos = rel;
            }
            out.extend_from_slice(&sequence);
        }
        if to > pos {
            out.extend_from_slice(&self.pending[pos..to]);
        }
        if to > 0 {
            self.prev = Some(self.pending[to - 1]);
        }
    }

    /// @param n: pending bytes to drop from the front.
    fn drain_pending(&mut self, n: usize) {
        self.pending.drain(..n);
        self.base += n;
        self.drop_escapes(self.base);
    }

    fn clear_pending(&mut self) {
        self.base += self.pending.len();
        self.pending.clear();
        self.drop_escapes(self.base);
    }

    /// @param out: receives redacted bytes; @param last: no more bytes will come.
    fn scan(&mut self, out: &mut Vec<u8>, last: bool) {
        while self.scan_once(out, last) {}
    }

    /// @param out: receives redacted bytes; @param last: no more bytes will come; returns whether to scan again.
    fn scan_once(&mut self, out: &mut Vec<u8>, last: bool) -> bool {
        let limit = if last { self.pending.len() } else { tail_hold(&self.pending).unwrap_or(self.pending.len()) };
        let mut i = 0;
        while i < limit {
            i = next_start(&self.pending, self.prev, i, limit);
            if i >= limit {
                break;
            }
            match self.hit(i, last) {
                Hit::No => i += 1,
                Hit::Maybe(hold) => {
                    self.emit(out, hold);
                    self.drain_pending(hold);
                    return false;
                }
                Hit::Yes { keep_until, end, extra, then } => {
                    self.emit(out, keep_until);
                    out.extend_from_slice(REDACTED);
                    self.prev = Some(b']');
                    if !extra.is_empty() {
                        out.extend_from_slice(extra);
                        self.prev = extra.last().copied();
                    }
                    self.drain_pending(end);
                    self.state = then;
                    match then {
                        State::Normal => return true,
                        State::PrivateKey => {
                            self.process_key(out);
                            return false;
                        }
                        State::Swallow(ok) => {
                            let n = count_run(&self.pending, ok);
                            if n == self.pending.len() {
                                self.clear_pending();
                                self.prev = Some(b'0');
                                return false;
                            }
                            self.drain_pending(n);
                            self.state = State::Normal;
                            self.prev = Some(b'0');
                            return true;
                        }
                        State::SwallowQuote(quote, escaped, tail) => match find_closing(&self.pending, quote, escaped, tail) {
                            None => {
                                self.state = State::SwallowQuote(quote, escaped, tail_run(&self.pending, tail));
                                self.clear_pending();
                                self.prev = Some(b'0');
                                return false;
                            }
                            Some((_, resume)) => {
                                self.drain_pending(resume);
                                if escaped {
                                    out.push(b'\\');
                                }
                                out.push(quote);
                                self.prev = Some(quote);
                                self.state = State::Normal;
                                return true;
                            }
                        },
                    }
                }
            }
        }
        self.emit(out, limit);
        self.drain_pending(limit);
        false
    }

    /// @param out: receives the private-key end line and what follows it.
    fn process_key(&mut self, out: &mut Vec<u8>) {
        let mut from = 0;
        while let Some(rel) = find_ci(&self.pending[from..], b"-----end ") {
            let start = from + rel;
            match key_marker(&self.pending[start..], b"end") {
                Marker::Yes(end) => {
                    let line: Vec<u8> = self.pending[start..start + end].to_vec();
                    self.drop_escapes(self.base + start);
                    self.take_escapes(self.base + start, out);
                    self.drain_pending(start + end);
                    out.extend_from_slice(&line);
                    self.prev = line.last().copied();
                    self.state = State::Normal;
                    self.scan(out, false);
                    return;
                }
                Marker::Maybe => {
                    self.drain_pending(start);
                    return;
                }
                Marker::No => from = start + 1,
            }
        }
        let mut hold = 0;
        for n in (1..=8.min(self.pending.len())).rev() {
            if b"-----end ".starts_with(&lower(&self.pending[self.pending.len() - n..])) {
                hold = n;
                break;
            }
        }
        self.drain_pending(self.pending.len() - hold);
    }

    /// @param i: position to test; @param last: no more bytes will come.
    fn hit(&mut self, i: usize, last: bool) -> Hit {
        match self.pending[i] {
            b'-' => match self.flag_value(i, last) {
                Hit::No => self.private_begin(i, last),
                hit => hit,
            },
            b'<' => self.xml_value(i, last),
            b'/' => self.protocol_relative(i, last),
            b'=' | b':' => self.assignment_or_url(i, last),
            b'a' | b'A' => match self.authorization(i, last) {
                Hit::No if self.pending[i] == b'A' => self.provider(i, last),
                hit => hit,
            },
            b'b' | b'B' => self.bare_auth(i, last),
            b'g' => self.provider(i, last),
            b'h' => self.provider(i, last),
            b'n' => self.provider(i, last),
            b'r' => self.provider(i, last),
            b's' => self.provider(i, last),
            b'x' => self.provider(i, last),
            b'y' => self.provider(i, last),
            _ => Hit::No,
        }
    }

    /// @param i: position to test.
    fn boundary(&self, i: usize) -> bool {
        let prev = if i > 0 { Some(self.pending[i - 1]) } else { self.prev };
        match prev {
            None => true,
            Some(p) => !p.is_ascii_alphanumeric() && p != b'_' && p != b'-',
        }
    }

    /// @param i: position to test.
    fn loose_boundary(&self, i: usize) -> bool {
        let prev = if i > 0 { Some(self.pending[i - 1]) } else { self.prev };
        match prev {
            None => true,
            Some(p) => !p.is_ascii_alphanumeric(),
        }
    }

    /// @param i: position of the marker; @param last: no more bytes will come.
    fn private_begin(&self, i: usize, last: bool) -> Hit {
        if !self.loose_boundary(i) {
            return Hit::No;
        }
        match key_marker(&self.pending[i..], b"begin") {
            Marker::Yes(end) => Hit::Yes { keep_until: i + end, end: i + end, extra: b"\n", then: State::PrivateKey },
            Marker::Maybe if !last => Hit::Maybe(i),
            _ => Hit::No,
        }
    }

    /// @param i: position of the prefix; @param last: no more bytes will come.
    fn provider(&self, i: usize, last: bool) -> Hit {
        if !self.loose_boundary(i) {
            return Hit::No;
        }
        let rest = &self.pending[i..];
        for &(prefix, min, ok, exact) in PREFIXES {
            if prefix[0] != rest[0] {
                continue;
            }
            if rest.len() < prefix.len() {
                if prefix.starts_with(rest) && !last {
                    return Hit::Maybe(i);
                }
                continue;
            }
            if !rest.starts_with(prefix) {
                continue;
            }
            let run = count_run_limited(&rest[prefix.len()..], ok, min + 1);
            let at_end = i + prefix.len() + run == self.pending.len();
            if exact {
                if run >= min {
                    return Hit::Yes { keep_until: i, end: i + prefix.len() + min, extra: b"", then: State::Swallow(ok) };
                }
                return if at_end && !last { Hit::Maybe(i) } else { Hit::No };
            }
            if run >= min {
                let then = if at_end || run > min { State::Swallow(ok) } else { State::Normal };
                return Hit::Yes { keep_until: i, end: i + prefix.len() + run, extra: b"", then };
            }
            return if at_end && !last { Hit::Maybe(i) } else { Hit::No };
        }
        Hit::No
    }

    /// @param i: position of the header name; @param last: no more bytes will come.
    fn authorization(&self, i: usize, last: bool) -> Hit {
        if !self.boundary(i) {
            return Hit::No;
        }
        let word = b"authorization";
        let rest = &self.pending[i..];
        if rest.len() < word.len() {
            return if word.starts_with(&lower(rest)) && !last { Hit::Maybe(i) } else { Hit::No };
        }
        if !rest[..word.len()].eq_ignore_ascii_case(word) {
            return Hit::No;
        }
        let mut pos = i + word.len();
        let spaces = count_spaces(&self.pending[pos..]);
        if spaces > MAX_SPACES {
            return Hit::No;
        }
        pos += spaces;
        match self.pending.get(pos) {
            None => return if last { Hit::No } else { Hit::Maybe(i) },
            Some(b':') => pos += 1,
            Some(_) => return Hit::No,
        }
        let spaces = count_spaces(&self.pending[pos..]);
        if spaces > MAX_SPACES {
            return Hit::No;
        }
        pos += spaces;
        let Some((scheme, after)) = self.scheme(pos, true) else {
            return if !last && self.scheme_prefix(pos, true) { Hit::Maybe(i) } else { Hit::No };
        };
        if scheme == b"digest" {
            return self.digest_value(i, after, last);
        }
        self.auth_value(i, after, last, 8, false, scheme)
    }

    /// @param i: position of the scheme; @param last: no more bytes will come.
    fn bare_auth(&self, i: usize, last: bool) -> Hit {
        if !self.boundary(i) {
            return Hit::No;
        }
        let Some((scheme, after)) = self.scheme(i, false) else {
            return if !last && self.scheme_prefix(i, false) { Hit::Maybe(i) } else { Hit::No };
        };
        self.auth_value(i, after, last, if scheme == b"basic" { 8 } else { 16 }, true, scheme)
    }

    /// @param pos: position of the scheme; @param token_scheme: also accept the `token` scheme.
    fn scheme(&self, pos: usize, token_scheme: bool) -> Option<(&'static [u8], usize)> {
        let schemes: &[&[u8]] =
            if token_scheme { &[b"bearer", b"basic", b"token", b"apikey", b"api-key", b"digest"] } else { &[b"bearer", b"basic"] };
        for &scheme in schemes {
            let end = pos + scheme.len();
            if end <= self.pending.len() && self.pending[pos..end].eq_ignore_ascii_case(scheme) {
                return Some((scheme, end));
            }
        }
        None
    }

    /// @param pos: position of the scheme; @param token_scheme: also accept the `token` scheme.
    fn scheme_prefix(&self, pos: usize, token_scheme: bool) -> bool {
        let schemes: &[&[u8]] =
            if token_scheme { &[b"bearer", b"basic", b"token", b"apikey", b"api-key", b"digest"] } else { &[b"bearer", b"basic"] };
        let rest = &self.pending[pos..];
        if rest.len() >= 7 {
            return false;
        }
        let lowered = lower(rest);
        for scheme in schemes {
            if scheme.starts_with(&lowered) {
                return true;
            }
        }
        false
    }

    /// @param start: match start for holding; @param after: just past the scheme; @param last: no more bytes; @param min: least value length; @param strict: prose-safe value shape; @param scheme: the auth scheme.
    fn auth_value(&self, start: usize, after: usize, last: bool, min: usize, strict: bool, scheme: &[u8]) -> Hit {
        match self.pending.get(after) {
            None => return if last { Hit::No } else { Hit::Maybe(start) },
            Some(b' ' | b'\t') => {}
            Some(_) => return Hit::No,
        }
        let spaces = count_spaces(&self.pending[after..]);
        if spaces > MAX_SPACES {
            return Hit::No;
        }
        let pos = after + spaces;
        let run = count_run_limited(&self.pending[pos..], auth_byte, MAX_DECIDE + 1);
        let value = &self.pending[pos..pos + run];
        let at_end = pos + run == self.pending.len();
        let truncated = run > MAX_DECIDE;
        let ok = run >= min && !prose_word(value) && (!strict || auth_shape(value, scheme));
        if ok {
            let then = if at_end || truncated { State::Swallow(auth_byte) } else { State::Normal };
            return Hit::Yes { keep_until: pos, end: pos + run, extra: b"", then };
        }
        if at_end && !last && run <= MAX_DECIDE { Hit::Maybe(start) } else { Hit::No }
    }

    /// @param start: match start for holding; @param after: just past `Digest`; @param last: no more bytes will come.
    fn digest_value(&self, start: usize, after: usize, last: bool) -> Hit {
        match self.pending.get(after) {
            None => return if last { Hit::No } else { Hit::Maybe(start) },
            Some(b' ' | b'\t') => {}
            Some(_) => return Hit::No,
        }
        let mut pos = after + count_spaces(&self.pending[after..]);
        loop {
            if pos - start > MAX_USERINFO {
                return Hit::No;
            }
            pos += count_spaces(&self.pending[pos..]);
            match self.pending.get(pos) {
                None => return if last { Hit::No } else { Hit::Maybe(start) },
                Some(b'\n' | b'\r') => return Hit::No,
                Some(_) => {}
            }
            let name_start = pos;
            while pos < self.pending.len() && pos - name_start < 64 && (key_byte(self.pending[pos]) && self.pending[pos] != b'.') {
                pos += 1;
            }
            if pos == name_start {
                return Hit::No;
            }
            let name = &self.pending[name_start..pos];
            pos += count_spaces(&self.pending[pos..]);
            match self.pending.get(pos) {
                None => return if last { Hit::No } else { Hit::Maybe(start) },
                Some(b'=') => pos += 1,
                Some(_) => return Hit::No,
            }
            pos += count_spaces(&self.pending[pos..]);
            if pos == self.pending.len() && !last {
                return Hit::Maybe(start);
            }
            let quoted = matches!(self.pending.get(pos), Some(b'"' | b'\''));
            let (value_start, value_end, next_pos) = if quoted {
                let quote = self.pending[pos];
                let limit = (pos + 1 + MAX_USERINFO).min(self.pending.len());
                match find_closing(&self.pending[pos + 1..limit], quote, false, 0) {
                    Some((at, _)) => (pos + 1, pos + 1 + at, pos + 1 + at + 1),
                    None => return if !last && limit == self.pending.len() { Hit::Maybe(start) } else { Hit::No },
                }
            } else {
                let run = count_run_limited(&self.pending[pos..], value_byte, MAX_DECIDE + 1);
                (pos, pos + run, pos + run)
            };
            if name.eq_ignore_ascii_case(b"response") {
                let run = (value_end - value_start).min(MAX_DECIDE + 1);
                let value = &self.pending[value_start..value_start + run];
                let truncated = value_end - value_start > MAX_DECIDE;
                if value_ok(value, truncated, false, quoted, ValueContext::Strict, None) {
                    let then = if quoted {
                        if truncated {
                            State::SwallowQuote(
                                self.pending[value_start - 1],
                                false,
                                tail_run(&self.pending[value_start..value_start + run], 0),
                            )
                        } else {
                            State::Normal
                        }
                    } else if value_end == self.pending.len() || truncated {
                        State::Swallow(value_byte)
                    } else {
                        State::Normal
                    };
                    let end = if quoted && truncated { value_start + run } else { value_end };
                    return Hit::Yes { keep_until: value_start, end, extra: b"", then };
                }
                if value_end == self.pending.len() && !last && run <= MAX_DECIDE {
                    return Hit::Maybe(start);
                }
                return Hit::No;
            }
            if !quoted && value_end == self.pending.len() && !last {
                return Hit::Maybe(start);
            }
            pos = next_pos + count_spaces(&self.pending[next_pos..]);
            match self.pending.get(pos) {
                None => return if last { Hit::No } else { Hit::Maybe(start) },
                Some(b',') => pos += 1,
                Some(b'\n' | b'\r') => return Hit::No,
                Some(_) => return Hit::No,
            }
        }
    }

    /// @param i: position of the separator; @param last: no more bytes will come.
    fn assignment_or_url(&mut self, i: usize, last: bool) -> Hit {
        match self.assignment(i, last) {
            Hit::No if self.pending[i] == b':' => {
                let rest = &self.pending[i + 1..];
                if rest.starts_with(b"//") {
                    return self.url(i, last);
                }
                if rest.is_empty() {
                    return self.url(i, last);
                }
                if rest == b"/" {
                    return self.url(i, last);
                }
                Hit::No
            }
            hit => hit,
        }
    }

    /// @param i: position of the `:` in `://`; @param last: no more bytes will come.
    fn url(&mut self, i: usize, last: bool) -> Hit {
        let mut start = i;
        while start > 0 && i - start < 64 && scheme_byte(self.pending[start - 1]) {
            start -= 1;
        }
        let scheme = &self.pending[start..i];
        if scheme.len() < 2 || !scheme[0].is_ascii_alphabetic() || (start > 0 && scheme_byte(self.pending[start - 1])) {
            return Hit::No;
        }
        if i + 3 > self.pending.len() {
            return if last { Hit::No } else { Hit::Maybe(start) };
        }
        self.authority(start, i + 3, last)
    }

    /// @param i: position of the first `/`; @param last: no more bytes will come.
    fn protocol_relative(&mut self, i: usize, last: bool) -> Hit {
        let prev = if i > 0 { Some(self.pending[i - 1]) } else { self.prev };
        let open = match prev {
            None => true,
            Some(p) => {
                p == b' '
                    || p == b'\t'
                    || p == b'\r'
                    || p == b'\n'
                    || p == b'"'
                    || p == b'\''
                    || p == b'('
                    || p == b'['
                    || p == b'{'
                    || p == b'='
                    || p == b';'
                    || p == b','
                    || p == b'<'
            }
        };
        if !open {
            return Hit::No;
        }
        match self.pending.get(i + 1) {
            None => {
                if last {
                    Hit::No
                } else {
                    Hit::Maybe(i)
                }
            }
            Some(b'/') => self.authority(i, i + 2, last),
            Some(_) => Hit::No,
        }
    }

    /// @param start: match start for holding; @param from: first authority byte; @param last: no more bytes will come.
    fn authority(&mut self, start: usize, from: usize, last: bool) -> Hit {
        let base = self.base;
        let from_s = base + from;
        let mut scan = match self.authority_scan {
            Some(scan) if scan.from == from_s => scan,
            _ => AuthorityScan { from: from_s, end: from_s, last_at: None, first_colon: None, value_len: 0, value_digits: true },
        };
        while scan.end < base + self.pending.len()
            && scan.end - from_s <= MAX_USERINFO + 320
            && !authority_delimiter(self.pending[scan.end - base])
        {
            let b = self.pending[scan.end - base];
            if b == b'@' {
                scan.last_at = Some(scan.end);
            }
            match scan.first_colon {
                None if b == b':' => scan.first_colon = Some(scan.end),
                Some(colon) if scan.end > colon => {
                    scan.value_len += 1;
                    scan.value_digits &= b.is_ascii_digit();
                }
                _ => {}
            }
            scan.end += 1;
        }
        self.authority_scan = Some(scan);
        let end = scan.end - base;
        if end == self.pending.len() && !last && end - from <= MAX_USERINFO + 320 {
            return Hit::Maybe(start);
        }
        if let Some(at_s) = scan.last_at {
            return match scan.first_colon {
                Some(colon_s) if colon_s < at_s && colon_s + 1 < at_s && at_s - from_s <= MAX_USERINFO => {
                    Hit::Yes { keep_until: colon_s - base + 1, end: at_s - base, extra: b"", then: State::Normal }
                }
                _ => Hit::No,
            };
        }
        if end == self.pending.len() || end - from > MAX_USERINFO + 320 || self.pending[end] != b'/' {
            return Hit::No;
        }
        let Some(colon_s) = scan.first_colon else {
            return Hit::No;
        };
        if colon_s == from_s || scan.value_len == 0 || scan.value_digits {
            return Hit::No;
        }
        let scan_start_s = base + end + 1;
        let reuse = self.userinfo_scan.active && self.userinfo_scan.start <= scan_start_s && scan_start_s <= self.userinfo_scan.end;
        if !reuse {
            let mut valid = std::mem::take(&mut self.userinfo_scan.valid);
            valid.clear();
            self.userinfo_scan = UserinfoScan { start: scan_start_s, end: scan_start_s, valid, ..UserinfoScan::default() };
            self.userinfo_scan.active = true;
        }
        while self.userinfo_scan.end < base + self.pending.len()
            && self.userinfo_scan.end - from_s <= MAX_USERINFO + 320
            && !userinfo_delimiter(self.pending[self.userinfo_scan.end - base])
        {
            let pos = self.userinfo_scan.end;
            let b = self.pending[pos - base];
            self.userinfo_scan.note(pos, b);
            self.userinfo_scan.end += 1;
        }
        if self.userinfo_scan.end < base + self.pending.len() && userinfo_delimiter(self.pending[self.userinfo_scan.end - base]) {
            self.userinfo_scan.finish_segment();
        }
        let scan_end_s = self.userinfo_scan.end;
        if scan_end_s == base + self.pending.len() && !last && scan_end_s - from_s <= MAX_USERINFO + 320 {
            return Hit::Maybe(start);
        }
        let Some(at_s) = self.userinfo_scan.chosen(from_s, base + end) else {
            return Hit::No;
        };
        Hit::Yes { keep_until: colon_s - base + 1, end: at_s - base, extra: b"", then: State::Normal }
    }

    /// @param i: position of the separator; @param last: no more bytes will come.
    fn assignment(&self, i: usize, last: bool) -> Hit {
        if self.pending[i] == b'=' && self.pending.get(i + 1) == Some(&b'=') {
            return Hit::No;
        }
        if self.pending[i] == b'='
            && i > 0
            && (self.pending[i - 1] == b'=' || self.pending[i - 1] == b'!' || self.pending[i - 1] == b'<' || self.pending[i - 1] == b'>')
        {
            return Hit::No;
        }
        if self.pending[i] == b':' && self.pending.get(i + 1) == Some(&b':') {
            return Hit::No;
        }
        let sep_len = if (self.pending[i] == b'=' && self.pending.get(i + 1) == Some(&b'>'))
            || (self.pending[i] == b':' && self.pending.get(i + 1) == Some(&b'='))
        {
            2
        } else {
            1
        };
        let mut key_end = i;
        let mut spaces_before = 0;
        while key_end > 0 && matches!(self.pending[key_end - 1], b' ' | b'\t') && spaces_before <= MAX_SPACES {
            key_end -= 1;
            spaces_before += 1;
        }
        if spaces_before > MAX_SPACES {
            return Hit::No;
        }
        if key_end > 0 && matches!(self.pending[key_end - 1], b'"' | b'\'') {
            key_end -= 1;
            if key_end > 0 && self.pending[key_end - 1] == b'\\' {
                key_end -= 1;
            }
        }
        if !ends_as_secret(&self.pending[..key_end]) {
            return Hit::No;
        }
        let mut key_start = key_end;
        while key_start > 0 && key_end - key_start < MAX_KEY && key_byte(self.pending[key_start - 1]) {
            key_start -= 1;
        }
        if key_start == key_end {
            return Hit::No;
        }
        let Some(explicit) = secret_key(&self.pending[key_start..key_end]) else {
            return Hit::No;
        };
        let mut pos = i + sep_len;
        let spaces = count_spaces(&self.pending[pos..]);
        if spaces > MAX_SPACES {
            return Hit::No;
        }
        pos += spaces;
        let context = if self.pending[i] == b':' && sep_len == 1 {
            if spaces > 0 { ValueContext::Typed } else { ValueContext::Strict }
        } else if spaces_before > 0 || spaces > 0 {
            ValueContext::SpacedEquals
        } else {
            ValueContext::Strict
        };
        self.value_at(key_start, pos, explicit, context, last)
    }

    /// @param key_start: match start for holding; @param pos: first value byte; @param explicit: password-named key; @param context: how the value was introduced; @param last: no more bytes will come.
    fn value_at(&self, key_start: usize, mut pos: usize, explicit: bool, context: ValueContext, last: bool) -> Hit {
        let escaped = self.pending.get(pos) == Some(&b'\\') && matches!(self.pending.get(pos + 1), Some(b'"' | b'\''));
        if escaped {
            pos += 1;
        }
        if let Some(&quote) = self.pending.get(pos)
            && (quote == b'"' || quote == b'\'')
        {
            return self.quoted_value(key_start, pos + 1, quote, escaped, explicit, last);
        }
        let run = count_run_limited(&self.pending[pos..], value_byte, MAX_DECIDE + 1);
        let value = &self.pending[pos..pos + run];
        let at_end = pos + run == self.pending.len();
        if at_end && !last && !value.is_empty() && value.len() < 7 && b"$argon2".starts_with(value) {
            return Hit::Maybe(key_start);
        }
        let truncated = run > MAX_DECIDE;
        let next = self.pending.get(pos + run).copied();
        if value_ok(value, truncated, explicit, false, context, next) {
            let argon = value.len() >= 7 && value[..7].eq_ignore_ascii_case(b"$argon2");
            let then = if argon {
                State::Swallow(hash_byte)
            } else if at_end || truncated {
                State::Swallow(value_byte)
            } else {
                State::Normal
            };
            return Hit::Yes { keep_until: pos, end: pos + run, extra: b"", then };
        }
        if at_end && !last && run <= MAX_DECIDE { Hit::Maybe(key_start) } else { Hit::No }
    }

    /// @param key_start: match start for holding; @param pos: first value byte; @param quote: closing quote; @param escaped: closing quote is backslash-escaped; @param explicit: password-named key; @param last: no more bytes will come.
    fn quoted_value(&self, key_start: usize, pos: usize, quote: u8, escaped: bool, explicit: bool, last: bool) -> Hit {
        let limit = (pos + MAX_USERINFO).min(self.pending.len());
        let (closing, value_end) = match find_closing(&self.pending[pos..limit], quote, escaped, 0) {
            Some((at, _)) => (Some(pos + at), pos + at),
            None => (None, limit),
        };
        let run = (value_end - pos).min(MAX_DECIDE + 1);
        let value = &self.pending[pos..pos + run];
        let truncated = value_end - pos > MAX_DECIDE;
        if value_ok(value, truncated, explicit, true, ValueContext::Strict, None) {
            return match closing {
                Some(at) => Hit::Yes { keep_until: pos, end: at, extra: b"", then: State::Normal },
                None => Hit::Yes {
                    keep_until: pos,
                    end: pos + run,
                    extra: b"",
                    then: State::SwallowQuote(quote, escaped, tail_run(&self.pending[pos..pos + run], 0)),
                },
            };
        }
        if closing.is_none() && !last && value_end == self.pending.len() && run <= MAX_DECIDE { Hit::Maybe(key_start) } else { Hit::No }
    }

    /// @param i: position of the first `-`; @param last: no more bytes will come.
    fn flag_value(&self, i: usize, last: bool) -> Hit {
        if self.pending.get(i + 1) != Some(&b'-') || !self.boundary(i) {
            return Hit::No;
        }
        let name_start = i + 2;
        let mut pos = name_start;
        while pos < self.pending.len() && pos - name_start < MAX_KEY && key_byte(self.pending[pos]) && self.pending[pos] != b'.' {
            pos += 1;
        }
        if pos == name_start {
            return if pos == self.pending.len() && !last { Hit::Maybe(i) } else { Hit::No };
        }
        let name = &self.pending[name_start..pos];
        let Some(explicit) = secret_key(name) else {
            return if pos == self.pending.len() && !last { Hit::Maybe(i) } else { Hit::No };
        };
        match self.pending.get(pos) {
            None => return if last { Hit::No } else { Hit::Maybe(i) },
            Some(b'=') => return Hit::No,
            Some(b' ' | b'\t') => {}
            Some(_) => return Hit::No,
        }
        let spaces = count_spaces(&self.pending[pos..]);
        if spaces > MAX_SPACES {
            return Hit::No;
        }
        pos += spaces;
        if pos == self.pending.len() {
            return if last { Hit::No } else { Hit::Maybe(i) };
        }
        if self.pending[pos..].starts_with(b"--") && self.pending.get(pos + 2).is_some_and(u8::is_ascii_alphabetic) {
            return Hit::No;
        }
        self.value_at(i, pos, explicit, ValueContext::Typed, last)
    }

    /// @param i: position of the `<`; @param last: no more bytes will come.
    fn xml_value(&self, i: usize, last: bool) -> Hit {
        match self.pending.get(i + 1) {
            None => return if last { Hit::No } else { Hit::Maybe(i) },
            Some(&b) if b.is_ascii_alphabetic() || b == b'_' => {}
            Some(_) => return Hit::No,
        }
        let name_start = i + 1;
        let mut pos = name_start;
        while pos < self.pending.len() && pos - name_start < MAX_KEY && (key_byte(self.pending[pos]) || self.pending[pos] == b':') {
            pos += 1;
        }
        let name = &self.pending[name_start..pos];
        let segment = match find_byte_rev(name, b':') {
            Some(at) => &name[at + 1..],
            None => name,
        };
        if pos == self.pending.len() && !last {
            return Hit::Maybe(i);
        }
        let Some(explicit) = secret_key(segment) else {
            return Hit::No;
        };
        let mut p = pos;
        while p < self.pending.len()
            && (self.pending[p] == b' ' || self.pending[p] == b'\t' || self.pending[p] == b'\r' || self.pending[p] == b'\n')
            && p - pos <= MAX_SPACES
        {
            p += 1;
        }
        match self.pending.get(p) {
            None => return if last { Hit::No } else { Hit::Maybe(i) },
            Some(b'>') => {}
            Some(_) => return Hit::No,
        }
        let value_start = p + 1;
        let limit = (value_start + MAX_USERINFO + 1).min(self.pending.len());
        let closing = match find_byte(&self.pending[value_start..limit], b'<') {
            Some(at) => value_start + at,
            None => return if !last && limit == self.pending.len() { Hit::Maybe(i) } else { Hit::No },
        };
        let mut q = closing + 1;
        if self.pending.get(q) != Some(&b'/') {
            let incomplete = q == self.pending.len() && !last;
            return if incomplete { Hit::Maybe(i) } else { Hit::No };
        }
        q += 1;
        let close_start = q;
        while q < self.pending.len() && q - close_start < MAX_KEY && (key_byte(self.pending[q]) || self.pending[q] == b':') {
            q += 1;
        }
        if q == self.pending.len() && !last {
            return Hit::Maybe(i);
        }
        let close_name = &self.pending[close_start..q];
        let close_segment = match find_byte_rev(close_name, b':') {
            Some(at) => &close_name[at + 1..],
            None => close_name,
        };
        if !close_segment.eq_ignore_ascii_case(segment) {
            return Hit::No;
        }
        while q < self.pending.len()
            && (self.pending[q] == b' ' || self.pending[q] == b'\t' || self.pending[q] == b'\r' || self.pending[q] == b'\n')
        {
            q += 1;
        }
        match self.pending.get(q) {
            None if !last => return Hit::Maybe(i),
            Some(b'>') => {}
            _ => return Hit::No,
        }
        let run = (closing - value_start).min(MAX_DECIDE + 1);
        let value = &self.pending[value_start..value_start + run];
        let truncated = closing - value_start > MAX_DECIDE;
        if value_ok(value, truncated, explicit, false, ValueContext::Typed, None) {
            Hit::Yes { keep_until: value_start, end: closing, extra: b"", then: State::Normal }
        } else {
            Hit::No
        }
    }
}

/// @param bytes: bytes to lower-case.
fn lower(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        out.push(b.to_ascii_lowercase());
    }
    out
}

/// @param bytes: bytes to search for spaces and tabs.
fn count_spaces(bytes: &[u8]) -> usize {
    let mut n = 0;
    while n < bytes.len() && n <= MAX_SPACES && matches!(bytes[n], b' ' | b'\t') {
        n += 1;
    }
    n
}

/// @param bytes: bytes to search; @param want: byte to find.
fn find_byte(bytes: &[u8], want: u8) -> Option<usize> {
    for (idx, &b) in bytes.iter().enumerate() {
        if b == want {
            return Some(idx);
        }
    }
    None
}

/// @param bytes: bytes to search; @param want: byte to find from the end.
fn find_byte_rev(bytes: &[u8], want: u8) -> Option<usize> {
    let mut idx = bytes.len();
    while idx > 0 {
        idx -= 1;
        if bytes[idx] == want {
            return Some(idx);
        }
    }
    None
}

/// @param bytes: bytes to search; @param quote: quote byte; @param escaped: closing quote carries one backslash; @param tail: backslash run before `bytes`, capped at two; returns value end and resume offsets.
fn find_closing(bytes: &[u8], quote: u8, escaped: bool, tail: u8) -> Option<(usize, usize)> {
    for i in 0..bytes.len() {
        if bytes[i] != quote {
            continue;
        }
        let mut run = 0;
        while run < i && bytes[i - run - 1] == b'\\' {
            run += 1;
        }
        let total = run + if run == i { usize::from(tail) } else { 0 };
        if escaped && total == 1 {
            return Some((i - run, i + 1));
        }
        if !escaped && total == 0 {
            return Some((i, i + 1));
        }
    }
    None
}

/// @param bytes: bytes just swallowed; @param tail: backslash run before them, capped at two.
fn tail_run(bytes: &[u8], tail: u8) -> u8 {
    let mut run = 0usize;
    while run < bytes.len() && bytes[bytes.len() - run - 1] == b'\\' {
        run += 1;
    }
    if run == bytes.len() {
        run += usize::from(tail);
    }
    run.min(2) as u8
}

/// @param hay: bytes to search; @param needle: lower-case bytes to find.
fn find_ci(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    for i in 0..=hay.len() - needle.len() {
        if hay[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            return Some(i);
        }
    }
    None
}

/// @param b: one byte.
fn scheme_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
}

/// @param pending: pending output bytes.
fn tail_hold(pending: &[u8]) -> Option<usize> {
    let mut end = pending.len();
    let mut spaces = 0;
    while end > 0 && matches!(pending[end - 1], b' ' | b'\t') && spaces <= MAX_SPACES {
        end -= 1;
        spaces += 1;
    }
    if spaces > MAX_SPACES {
        return None;
    }
    if end > 0 && pending[end - 1] == b'\\' {
        end -= 1;
    }
    if end > 0 && matches!(pending[end - 1], b'"' | b'\'') {
        end -= 1;
        if end > 0 && pending[end - 1] == b'\\' {
            end -= 1;
        }
    }
    let mut start = end;
    while start > 0 && end - start < MAX_KEY && key_byte(pending[start - 1]) {
        start -= 1;
    }
    if start == end {
        return None;
    }
    if start > 0 && matches!(pending[start - 1], b'"' | b'\'') {
        start -= 1;
        if start > 0 && pending[start - 1] == b'\\' {
            start -= 1;
        }
    }
    Some(start)
}

/// @param bytes: from the marker start; @param word: `begin` or `end`.
fn key_marker(bytes: &[u8], word: &[u8]) -> Marker {
    let head = 5 + word.len() + 1;
    for (idx, want) in b"-----".iter().chain(word).chain(b" ").enumerate() {
        match bytes.get(idx) {
            None => return Marker::Maybe,
            Some(got) if got.eq_ignore_ascii_case(want) => {}
            Some(_) => return Marker::No,
        }
    }
    let rest = &bytes[head..];
    let searched = &rest[..rest.len().min(48)];
    let Some(rel) = find_ci(searched, b"private key") else {
        let labelish = rest.len() <= 48 && label_bytes(rest);
        return if labelish { Marker::Maybe } else { Marker::No };
    };
    if rel > 32 || !label_bytes(&rest[..rel]) || (rel > 0 && rest[rel - 1] != b' ') {
        return Marker::No;
    }
    let mut pos = head + rel + b"private key".len();
    if bytes[pos..].len() >= 6 && bytes[pos..pos + 6].eq_ignore_ascii_case(b" block") {
        pos += 6;
    } else if b" block".starts_with(&lower(&bytes[pos..])) && !bytes[pos..].is_empty() {
        return Marker::Maybe;
    }
    if bytes[pos..].starts_with(b"-----") {
        pos += 5;
    } else if b"-----".starts_with(&bytes[pos..]) {
        return Marker::Maybe;
    } else {
        return Marker::No;
    }
    if bytes[pos..].starts_with(b"\r\n") {
        pos += 2;
    } else if bytes[pos..].starts_with(b"\n") {
        pos += 1;
    }
    Marker::Yes(pos)
}

/// @param bytes: label bytes to test.
fn label_bytes(bytes: &[u8]) -> bool {
    for &b in bytes {
        if !b.is_ascii_alphabetic() && !b.is_ascii_digit() && b != b' ' {
            return false;
        }
    }
    true
}

/// @param bytes: pending output. @param prev: the byte before it. @param from: first offset to test. @param limit: where to stop.
/// @returns the first offset where a secret, or what stands before one, may start; else `limit`.
fn next_start(bytes: &[u8], prev: Option<u8>, from: usize, limit: usize) -> usize {
    let mut before = if from > 0 { Some(bytes[from - 1]) } else { prev }.map_or(0, |b| ALNUM[b as usize]);
    for (i, pair) in bytes[from..].windows(2).take(limit - from).enumerate() {
        if STARTS[pair[0] as usize][before as usize & 1] & bit(pair[1]) != 0 {
            return from + i;
        }
        before = ALNUM[pair[0] as usize];
    }
    let last = bytes.len().max(1) - 1;
    if last >= from && last < limit && STARTS[bytes[last] as usize][before as usize & 1] != 0 { last } else { limit }
}

/// @param b: one byte.
fn authority_delimiter(b: u8) -> bool {
    b == b' '
        || b == b'\t'
        || b == b'\r'
        || b == b'\n'
        || b == b'/'
        || b == b'?'
        || b == b'#'
        || b == b'"'
        || b == b'\''
        || b == b'<'
        || b == b'>'
        || b == b'`'
        || b == b'|'
        || b == b')'
        || b == b']'
        || b == b'}'
        || b == b';'
        || b == b','
}

/// @param b: one byte.
fn userinfo_delimiter(b: u8) -> bool {
    b == b' '
        || b == b'\t'
        || b == b'\r'
        || b == b'\n'
        || b == b'?'
        || b == b'#'
        || b == b'"'
        || b == b'\''
        || b == b'<'
        || b == b'>'
        || b == b'`'
        || b == b'|'
        || b == b')'
        || b == b']'
        || b == b'}'
        || b == b';'
        || b == b','
}

/// Password-named assignment keywords, normalized with `_` separators.
const PASSWORD_KEYWORDS: &[&[u8]] = &[
    b"password",
    b"passwd",
    b"passphrase",
    b"pwd",
    b"password_hash",
    b"passwd_hash",
    b"passphrase_hash",
    b"pwd_hash",
    b"password_value",
    b"passwd_value",
    b"passphrase_value",
    b"passwordvalue",
];

/// Other secret-named assignment keywords, normalized with `_` separators.
const SECRET_KEYWORDS: &[&[u8]] = &[
    b"secret",
    b"token",
    b"api_key",
    b"apikey",
    b"access_key",
    b"private_key",
    b"secret_key",
    b"signing_key",
    b"encryption_key",
    b"master_key",
    b"auth_key",
    b"credential",
    b"credentials",
    b"authorization",
    b"session",
    b"session_id",
    b"sessionid",
    b"jwt",
    b"client_secret",
    b"access_token",
    b"auth_token",
    b"refresh_token",
    b"id_token",
    b"token_value",
    b"secret_value",
    b"api_key_value",
    b"private_key_value",
    b"access_key_value",
    b"secret_key_value",
    b"signing_key_value",
    b"encryption_key_value",
    b"master_key_value",
    b"auth_key_value",
    b"credential_value",
    b"tokenvalue",
    b"secretvalue",
    b"apikeyvalue",
];

/// The last two letters of the keywords, by the first of the two: bit N says that a letter with N as its lowest five bits may follow.
static ENDS: [u32; 256] = ends();

const fn ends() -> [u32; 256] {
    let mut table = [0; 256];
    let lists = [PASSWORD_KEYWORDS, SECRET_KEYWORDS];
    let mut list = 0;
    while list < lists.len() {
        let mut n = 0;
        while n < lists[list].len() {
            let word = lists[list][n];
            let (first, last) = (word[word.len() - 2], word[word.len() - 1]);
            table[first as usize] |= bit(last);
            table[first.to_ascii_uppercase() as usize] |= bit(last);
            n += 1;
        }
        list += 1;
    }
    table
}

/// @param key: what ends with an assignment key. @returns whether the key may be one of the keywords: nearly all others are told by two bytes.
fn ends_as_secret(key: &[u8]) -> bool {
    key.last_chunk().is_some_and(|&[first, last]| ENDS[first as usize] & bit(last) != 0)
}

/// @param key: an assignment key.
fn normalize_key(key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len() + 4);
    for (idx, &b) in key.iter().enumerate() {
        if b == b'-' || b == b'.' {
            out.push(b'_');
            continue;
        }
        if b.is_ascii_uppercase() && idx > 0 {
            let prev = key[idx - 1];
            let next_lower = key.get(idx + 1).is_some_and(u8::is_ascii_lowercase);
            let mut boundary_case = prev.is_ascii_lowercase();
            boundary_case = boundary_case || prev.is_ascii_digit();
            boundary_case = boundary_case || (prev.is_ascii_uppercase() && next_lower);
            if boundary_case && out.last() != Some(&b'_') {
                out.push(b'_');
            }
        }
        out.push(b.to_ascii_lowercase());
    }
    out
}

/// @param key: an assignment key; returns whether it names a password.
fn secret_key(key: &[u8]) -> Option<bool> {
    if !ends_as_secret(key) {
        return None;
    }
    secret_key_normalized(&normalize_key(key))
}

/// @param normalized: a normalized assignment key; returns whether it names a password.
fn secret_key_normalized(normalized: &[u8]) -> Option<bool> {
    for (keywords, explicit) in [(PASSWORD_KEYWORDS, true), (SECRET_KEYWORDS, false)] {
        for keyword in keywords {
            if normalized == *keyword {
                return Some(explicit);
            }
            if normalized.len() > keyword.len() && normalized.ends_with(keyword) {
                let before = normalized[normalized.len() - keyword.len() - 1];
                const BARE: &[&[u8]] = &[
                    b"password",
                    b"passwd",
                    b"passphrase",
                    b"secret",
                    b"token",
                    b"session",
                    b"credential",
                    b"credentials",
                    b"authorization",
                    b"apikey",
                ];
                let bare = BARE.contains(keyword);
                if before == b'_' || (bare && normalized.len() - keyword.len() >= 2) {
                    return Some(explicit);
                }
            }
        }
    }
    None
}

/// @param value: an authorization or assignment value.
fn prose_word(value: &[u8]) -> bool {
    const WORDS: &[&[u8]] = &[b"authentication", b"authorization", b"credentials", b"credential", b"password", b"token", b"secret"];
    if type_word(value) {
        return true;
    }
    for word in WORDS {
        if value.eq_ignore_ascii_case(word) {
            return true;
        }
    }
    false
}

/// @param value: a type or status word, not a credential.
fn type_word(value: &[u8]) -> bool {
    const WORDS: &[&[u8]] = &[
        b"string",
        b"str",
        b"text",
        b"boolean",
        b"bool",
        b"number",
        b"integer",
        b"int",
        b"float",
        b"double",
        b"object",
        b"array",
        b"required",
        b"optional",
        b"none",
        b"null",
        b"true",
        b"false",
        b"undefined",
        b"hidden",
        b"masked",
        b"unknown",
        b"default",
        b"enabled",
        b"disabled",
        b"present",
        b"missing",
        b"empty",
        b"valid",
        b"invalid",
        b"expired",
        b"revoked",
        b"active",
        b"inactive",
        b"pending",
        b"approved",
        b"rejected",
        b"success",
        b"failed",
        b"failure",
        b"error",
        b"warning",
        b"info",
        b"debug",
        b"trace",
        b"public",
        b"private",
        b"protected",
        b"internal",
        b"external",
        b"primary",
        b"secondary",
        b"current",
        b"previous",
        b"next",
        b"first",
        b"second",
        b"third",
    ];
    for word in WORDS {
        if value.eq_ignore_ascii_case(word) {
            return true;
        }
    }
    false
}

/// @param value: a value that names code, not a credential.
fn code_ref_prefix(value: &[u8]) -> bool {
    const PREFIXES: &[&[u8]] = &[b"process.", b"config.", b"settings.", b"env.", b"os.environ", b"self.", b"this."];
    let lowered = lower(value);
    for prefix in PREFIXES {
        if lowered.starts_with(prefix) {
            return true;
        }
    }
    false
}

/// @param value: a placeholder or code-reference value.
fn placeholder_prefix(value: &[u8]) -> bool {
    const PREFIXES: &[&[u8]] = &[b"example", b"sample", b"changeme", b"placeholder", b"your-", b"your_", b"xxxx", b"redacted"];
    let lowered = lower(value);
    if code_ref_prefix(value) {
        return true;
    }
    for prefix in PREFIXES {
        if lowered.starts_with(prefix) {
            return true;
        }
    }
    false
}

/// @param value: a crypt-style password hash, such as bcrypt or argon2id.
fn hash_form(value: &[u8]) -> bool {
    if value.len() < 16 || value[0] != b'$' || !value[1].is_ascii_alphanumeric() {
        return false;
    }
    let mut dollars = 0;
    for &b in value {
        if b == b'$' {
            dollars += 1;
        }
    }
    dollars >= 3
}

/// @param value: an upper-case shell variable reference, such as `$DB_PASSWORD`.
fn dollar_var(value: &[u8]) -> bool {
    if value.len() < 2 || value[0] != b'$' || !(value[1].is_ascii_uppercase() || value[1] == b'_') {
        return false;
    }
    for &b in &value[1..] {
        if !b.is_ascii_uppercase() && !b.is_ascii_digit() && b != b'_' {
            return false;
        }
    }
    true
}

/// @param value: an authorization value; @param scheme: the auth scheme.
fn auth_shape(value: &[u8], scheme: &[u8]) -> bool {
    let (mut upper, mut lower_count, mut digit, mut punct) = (0usize, 0usize, false, false);
    for &b in value {
        upper += usize::from(b.is_ascii_uppercase());
        lower_count += usize::from(b.is_ascii_lowercase());
        digit |= b.is_ascii_digit();
        punct |= !b.is_ascii_alphanumeric() && auth_byte(b);
    }
    if scheme == b"basic" {
        let mut base64 = true;
        for &b in value {
            if !b.is_ascii_alphanumeric() && b != b'+' && b != b'/' && b != b'=' {
                base64 = false;
            }
        }
        if !base64 {
            return false;
        }
        if value.len() >= 20 {
            return true;
        }
        if digit {
            return true;
        }
        if punct {
            return true;
        }
        return upper >= 2 && lower_count >= 2;
    }
    if value.len() >= 20 {
        return true;
    }
    if digit {
        return true;
    }
    if punct {
        return true;
    }
    upper >= 2 && lower_count >= 2
}

/// @param value: an assignment value prefix; @param truncated: value continues past the prefix; @param explicit: password-named key; @param quoted: value was quoted; @param context: how the value was introduced; @param next: byte after the value.
fn value_ok(value: &[u8], truncated: bool, explicit: bool, quoted: bool, context: ValueContext, next: Option<u8>) -> bool {
    if value.is_empty() {
        return false;
    }
    let mut masked = true;
    for &b in value {
        masked &= b == b'*';
    }
    if masked {
        return false;
    }
    if hash_form(value) {
        return true;
    }
    if !truncated && dollar_var(value) {
        return false;
    }
    if !quoted && next == Some(b'(') && ((identifier_like(value) && value.contains(&b'_')) || dotted_name(value)) {
        return false;
    }
    let (mut letter, mut digit, mut upper, mut lower_count, mut punct, mut same) = (false, false, false, false, false, true);
    for &b in value {
        letter |= b.is_ascii_alphabetic();
        digit |= b.is_ascii_digit();
        upper |= b.is_ascii_uppercase();
        lower_count |= b.is_ascii_lowercase();
        punct |= !b.is_ascii_alphanumeric() && b != b'_';
        same &= b == value[0];
    }
    if explicit {
        match context {
            ValueContext::Strict => {}
            ValueContext::Typed => {
                if !truncated && type_word(value) {
                    return false;
                }
                if code_ref_prefix(value) {
                    return false;
                }
            }
            ValueContext::SpacedEquals => {
                if !truncated && (prose_word(value) || same) {
                    return false;
                }
                if placeholder_prefix(value) || dotted_name(value) {
                    return false;
                }
                if !quoted && identifier_like(value) && value.contains(&b'_') {
                    return false;
                }
            }
        }
        if value.len() >= 8 {
            return true;
        }
        if value.len() >= 4 {
            return punct || (digit && letter) || (upper && lower_count);
        }
        return value.len() == 3 && punct && (digit || letter);
    }
    if !truncated && (prose_word(value) || same) {
        return false;
    }
    if placeholder_prefix(value) {
        return false;
    }
    if context == ValueContext::SpacedEquals && !quoted && identifier_like(value) && value.contains(&b'_') {
        return false;
    }
    if dotted_name(value) && !(context != ValueContext::SpacedEquals && value.len() >= 20) {
        return false;
    }
    if value.len() < 10 {
        return false;
    }
    if !letter {
        return digit && value.len() >= 16;
    }
    if digit {
        if value.len() >= 12 {
            return true;
        }
        if upper {
            return true;
        }
        return punct;
    }
    if value.len() >= 32 {
        return true;
    }
    if value.len() >= 20 {
        if upper && lower_count {
            return true;
        }
        if punct {
            return true;
        }
        if context != ValueContext::SpacedEquals {
            return true;
        }
    }
    if quoted && value.len() >= 16 {
        return true;
    }
    quoted && value.len() >= 12 && ((upper && lower_count) || punct)
}

/// @param value: an assignment value.
fn identifier_like(value: &[u8]) -> bool {
    if value.is_empty() || !(value[0].is_ascii_alphabetic() || value[0] == b'_') {
        return false;
    }
    for &b in value {
        if !b.is_ascii_alphanumeric() && b != b'_' {
            return false;
        }
    }
    true
}

/// @param value: an assignment value.
fn dotted_name(value: &[u8]) -> bool {
    if !value.contains(&b'.') {
        return false;
    }
    let mut parts = Vec::new();
    let mut from = 0;
    for (idx, &b) in value.iter().enumerate() {
        if b == b'.' {
            parts.push(&value[from..idx]);
            from = idx + 1;
        }
    }
    parts.push(&value[from..]);
    for part in parts {
        if part.is_empty() || !(part[0].is_ascii_alphabetic() || part[0] == b'_') {
            return false;
        }
        for &b in part {
            if !b.is_ascii_alphanumeric() && b != b'_' {
                return false;
            }
        }
    }
    true
}

/// How much of one output stream a reply shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Room {
    /// Most bytes of a stream shown whole.
    pub whole: usize,
    /// Most bytes shown of a longer one: its first and its last lines.
    pub cut: usize,
    /// Most bytes the command that a cut names prints: a reply to it is shown whole.
    pub part: usize,
    /// Whether runs of routine lines are folded ([`crate::fold`]).
    pub fold: bool,
}

/// Most bytes a reply shows of a stream too long to be shown whole.
pub const CUT: usize = 8000;

/// Most bytes of a stream shown just as it is; past it, runs of routine lines are folded ([`crate::fold`]).
const PLAIN: usize = 4096;

/// The share of a reply left free in the part of a cut that the marker's command prints, so that it comes back whole.
const SPARE: usize = 50;

impl Room {
    /// @param whole: most bytes of a stream shown whole.
    pub fn new(whole: usize) -> Self {
        let whole = whole.max(1);
        Self { whole, cut: whole.min(CUT), part: whole - whole / SPARE, fold: true }
    }
}

/// One output stream, cleaned and held to the room a reply has for it.
pub struct Capped {
    room: Room,
    /// The stream as it came, while it is short enough to be shown just so.
    plain: Vec<u8>,
    /// What a reply shows, routine runs folded; of a cut stream, its start.
    shown: Vec<u8>,
    /// The lines of `shown` that stand for others.
    folds: Vec<Fold>,
    /// Folds what comes, until the stream is cut.
    folder: Option<Folder>,
    /// What stands after `shown` in a cut stream, once it is one.
    cut: Option<Cut>,
    /// Bytes after cleaning, shown or not.
    total: u64,
    /// Line ends after cleaning.
    newlines: u64,
    last: Option<u8>,
    clean: Cleaner,
    redact: Option<Redactor>,
    raw: Raw,
    /// The summary of a cut output, started once the output outgrows what is shown plainly (when there is a file to name).
    summary: Option<Summary>,
}

/// The end of a stream too long to be shown whole.
struct Cut {
    /// Its last bytes.
    tail: VecDeque<u8>,
    /// How many of the stream's lines stand before the end of the whole lines in `shown`.
    before: u64,
    /// The last line of the first part cut that fits a reply.
    next: u64,
    /// The lines that stand for others in the tail: how many bytes of the text shown came after each, and how many lines it stands for.
    folds: Vec<(u64, u64)>,
    /// Bytes that came since the cut began.
    since: u64,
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
    /// @param room: how much of the stream is shown.
    pub fn new(room: Room) -> Self {
        Self {
            room,
            plain: Vec::new(),
            shown: Vec::new(),
            folds: Vec::new(),
            folder: None,
            cut: None,
            total: 0,
            newlines: 0,
            last: None,
            clean: Cleaner::default(),
            redact: Some(Redactor::default()),
            raw: Raw::Off,
            summary: None,
        }
    }

    /// Keeps all the raw bytes in a file once some are cut or folded. @param room: how much of the stream is shown. @param files: where the file goes.
    pub fn with_files(room: Room, files: &OutputFiles) -> Self {
        Self { raw: Raw::Held(Vec::new(), files.clone()), ..Self::new(room) }
    }

    /// @param redact: whether secret-shaped output is redacted (the default).
    pub fn redacting(mut self, redact: bool) -> Self {
        if !redact {
            self.redact = None;
        }
        self
    }

    /// @param bytes: bytes the command wrote.
    pub fn push(&mut self, bytes: &[u8]) {
        let mut clean = std::mem::take(&mut self.clean);
        if let Some(mut redact) = self.redact.take() {
            let cleaned = clean.feed(bytes);
            let keep_raw = !matches!(self.raw, Raw::Off);
            let emitted = redact.feed(&cleaned);
            self.keep(&emitted);
            let emitted = if keep_raw { emitted } else { Vec::new() };
            self.redact = Some(redact);
            self.clean = clean;
            self.raw_push(&emitted);
            return;
        }
        let cleaned = clean.feed(bytes);
        self.keep(&cleaned);
        self.clean = clean;
        self.raw_push(bytes);
    }

    /// @param bytes: bytes for the kept file, raw or redacted as configured.
    fn raw_push(&mut self, bytes: &[u8]) {
        let over = self.cut.is_some();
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

    /// Adds cleaned bytes. @param bytes: the bytes.
    fn keep(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.total += bytes.len() as u64;
        self.newlines += memchr::memchr_iter(b'\n', bytes).count() as u64;
        self.last = bytes.last().copied();
        if self.folder.is_none() && self.cut.is_none() {
            if self.plain.len() + bytes.len() <= self.room.whole.min(PLAIN) {
                self.plain.extend_from_slice(bytes);
                return;
            }
            let plain = std::mem::take(&mut self.plain);
            self.folder = Some(Folder::new(self.room.fold));
            if !matches!(self.raw, Raw::Off) {
                self.summary = Some(Summary::new());
            }
            self.show(&plain);
        }
        self.show(bytes);
    }

    /// @param bytes: the next cleaned bytes of a stream too long to be shown plainly.
    fn show(&mut self, bytes: &[u8]) {
        if let Some(summary) = &mut self.summary {
            summary.feed(bytes);
        }
        for piece in bytes.chunks(LINE_HOLD) {
            if let Some(folder) = &mut self.folder {
                folder.feed(piece, &mut self.shown, &mut self.folds);
                if self.shown.len() > self.room.whole {
                    self.begin_cut();
                }
            } else {
                self.keep_tail(piece);
            }
        }
    }

    /// @param bytes: bytes that come after the start of a cut stream.
    fn keep_tail(&mut self, bytes: &[u8]) {
        let most = self.room.cut - self.room.cut.div_ceil(2);
        let Some(cut) = &mut self.cut else { return };
        cut.since += bytes.len() as u64;
        let kept = &bytes[bytes.len().saturating_sub(most)..];
        cut.tail.drain(..(cut.tail.len() + kept.len()).saturating_sub(most).min(cut.tail.len()));
        cut.tail.extend(kept);
    }

    /// How many of the stream's lines end in the first `end` bytes of what is shown. @param end: where to stop.
    fn lines_to(&self, end: usize) -> u64 {
        let ends = memchr::memchr_iter(b'\n', &self.shown[..end]).count() as u64;
        let folded: u64 = self.folds.iter().filter(|(at, _)| *at <= end).map(|(_, lines)| lines - 1).sum();
        ends + folded
    }

    /// Cuts the stream: what is shown keeps its first bytes, and the last of what came so far start the tail.
    fn begin_cut(&mut self) {
        if let Some(mut folder) = self.folder.take() {
            folder.end(&mut self.shown, &mut self.folds);
        }
        let half = self.room.cut.div_ceil(2);
        // @param text: where to look for the end of the last whole line.
        let whole_lines = |text: &[u8]| memrchr(b'\n', text).map_or(0, |i| i + 1);
        let before = self.lines_to(whole_lines(&self.shown[..half]));
        let next = self.lines_to(whole_lines(&self.shown[..self.room.part.max(half).min(self.shown.len())]));
        let rest = self.shown.split_off(half);
        let end = half + rest.len();
        let folds = self.folds.iter().filter(|(at, _)| *at > half).map(|&(at, lines)| ((end - at) as u64, lines)).collect();
        self.cut = Some(Cut { tail: VecDeque::new(), before, next, folds, since: 0 });
        self.keep_tail(&rest);
        if let Some(cut) = &mut self.cut {
            cut.since = 0;
        }
    }

    /// Bytes after cleaning so far, cut or not, counting a line still held
    /// back for a carriage return that may overwrite it.
    pub fn total(&self) -> u64 {
        let pending = match &self.redact {
            Some(redact) => redact.pending.len(),
            None => 0,
        };
        self.total + self.clean.line.len() as u64 + pending as u64
    }

    /// Cleaned bytes held now; never more than the room for a whole stream.
    pub fn held(&self) -> usize {
        self.plain.len() + self.shown.len() + self.cut.as_ref().map_or(0, |cut| cut.tail.len())
    }

    /// What a reply shows, as text. Invalid UTF-8 becomes U+FFFD. Where lines
    /// were cut, a line names them and the command that prints them.
    pub fn finish(self) -> String {
        self.finish_kept().0
    }

    /// [`Capped::finish`], and the file holding the raw output when some was
    /// cut or folded and the file could be made.
    pub fn finish_kept(mut self) -> (String, Option<KeptFile>) {
        let mut clean = std::mem::take(&mut self.clean);
        if let Some(mut redact) = self.redact.take() {
            let cleaned = clean.end();
            let keep_raw = !matches!(self.raw, Raw::Off);
            let mut emitted = redact.feed(&cleaned);
            emitted.extend_from_slice(&redact.end());
            self.keep(&emitted);
            if keep_raw {
                self.raw_push(&emitted);
            }
        } else {
            let cleaned = clean.end();
            self.keep(&cleaned);
        }
        if let Some(folder) = &mut self.folder {
            folder.end(&mut self.shown, &mut self.folds);
            if self.shown.len() > self.room.whole {
                self.begin_cut();
            }
        }
        if self.cut.is_some() || !self.folds.is_empty() {
            self.start_file();
        }
        let raw = std::mem::replace(&mut self.raw, Raw::Off);
        if self.cut.is_none() && self.folds.is_empty() {
            if let Raw::File { path, .. } = raw {
                forget(&path);
            }
            self.plain.append(&mut self.shown);
            return (String::from_utf8_lossy(&self.plain).into_owned(), None);
        }
        let mut kept = None;
        let raw = match raw {
            Raw::File { mut file, path, written, total, .. } => {
                let _ = file.flush();
                let text = slashed(&path);
                kept = Some(KeptFile { path, whole: written == total, cut: self.cut.is_some() });
                Ok((text, written, total))
            }
            Raw::Failed(e) => Err(e),
            Raw::Off | Raw::Held(..) => Err(String::new()),
        };
        let text = match self.cut.take() {
            Some(cut) => self.cut_text(cut, &raw, kept.is_some()),
            None => {
                if let (Some(&(end, _)), Ok((path, written, total))) = (self.folds.first(), &raw) {
                    let at = end - " ...]\n".len();
                    let held = if written == total { "all output in".to_owned() } else { format!("the first {written} bytes are in") };
                    self.shown.splice(at..at, format!("; {held} \"{path}\"").into_bytes());
                }
                String::from_utf8_lossy(&self.shown).into_owned()
            }
        };
        (text, kept)
    }

    /// The reply's text for a cut stream: its first and last lines, and between them what was cut and how to read it. A line too long for its end of the text shows as much as fits, with `…`.
    /// @param cut: the end of the stream. @param raw: the file holding all of it, or why there is none. @param sums: whether to sum up what was cut.
    fn cut_text(mut self, cut: Cut, raw: &Result<(String, u64, u64), String>, sums: bool) -> String {
        let summary = self.summary.take().filter(|_| sums);
        let Cut { tail, before, next, folds, since } = cut;
        let tail = Vec::from(tail);
        let mut head = std::mem::take(&mut self.shown);
        let head_lines = memrchr(b'\n', &head).map_or(0, |i| i + 1);
        let tail_from = memchr(b'\n', &tail).map_or(tail.len(), |i| i + 1);
        let unended = u64::from(self.last != Some(b'\n'));
        if head_lines == 0 && tail_from == tail.len() {
            let head_cut = incomplete_end(&head);
            head.truncate(head.len() - head_cut);
            let tail_cut = tail.iter().take(3).take_while(|&&b| is_continuation(b)).count();
            let tail = &tail[tail_cut..];
            let first = head.len() as u64 + 1;
            let end = self.total - tail.len() as u64;
            let part = (end + 1 - first).min(self.room.part as u64);
            let last = first + part - 1;
            let marker = marker(&format!("bytes {first}-{end} of {} cut", self.total), raw, |path| {
                let next = if last < end { format!(", {first}-{last} next") } else { String::new() };
                format!("{next}: tail -c +{first} \"{path}\" | head -c {part}")
            });
            let summary = summary.map(|s| s.render(None)).unwrap_or_default();
            return format!("{}\n{marker}\n{summary}{}", String::from_utf8_lossy(&head), String::from_utf8_lossy(tail));
        }
        if head_lines == 0 {
            head.truncate(head.len() - incomplete_end(&head));
            head.extend_from_slice("…\n".as_bytes());
        } else {
            head.truncate(head_lines);
        }
        let (dots, tail) = if tail_from == tail.len() {
            let tail_cut = tail.iter().take(3).take_while(|&&b| is_continuation(b)).count();
            ("…", &tail[tail_cut..])
        } else {
            ("", &tail[tail_from..])
        };
        let lines = self.newlines + unended;
        let folded: u64 = folds.iter().filter(|(after, _)| after + since < tail.len() as u64).map(|(_, lines)| lines - 1).sum();
        let ends = memchr::memchr_iter(b'\n', tail).count() as u64;
        let whole_after = if dots.is_empty() { ends + if tail.is_empty() { 0 } else { unended } + folded } else { 0 };
        let (first, end) = (before + 1, lines - whole_after);
        let last = next.clamp(first, end);
        let marker = marker(&format!("lines {first}-{end} of {lines} cut"), raw, |path| {
            let next = if last < end { format!(", {first}-{last} next") } else { String::new() };
            format!("{next}: sed -n '{first},{last}p' \"{path}\"")
        });
        let summary = summary.map(|s| s.render(Some((first, end)))).unwrap_or_default();
        format!("{}{marker}\n{summary}{dots}{}", String::from_utf8_lossy(&head), String::from_utf8_lossy(tail))
    }
}

/// Shows streams that do not fit one reply together cut, the longest first, until they do. One whose routine lines are folded is cut anew from its file.
/// @param streams: each stream's text and the file holding all of it. @param most: most bytes for all of them. @param room: how much of one stream is shown. @param files: where cut output is kept.
pub fn fit(streams: &mut [(&mut String, &mut Option<KeptFile>)], most: usize, room: Room, files: &OutputFiles) {
    let mut sum: usize = streams.iter().map(|(text, _)| text.len()).sum();
    streams.sort_by_key(|(text, _)| std::cmp::Reverse(text.len()));
    for (text, file) in streams {
        if sum <= most || text.len() <= room.cut {
            return;
        }
        let mut stream = Capped::with_files(Room { whole: room.cut, ..room }, files).redacting(false);
        match file {
            None => stream.push(text.as_bytes()),
            Some(kept) if kept.cut || !kept.whole => continue,
            Some(kept) => {
                let Ok(all) = std::fs::read(&kept.path) else { continue };
                stream.push(&all);
            }
        }
        sum -= text.len();
        let (short, kept) = stream.finish_kept();
        if let Some(old) = std::mem::replace(*file, kept) {
            forget(&old.path);
        }
        **text = short;
        sum += text.len();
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

    /// @param bytes: the next bytes of the stream.
    pub(crate) fn feed(&mut self, mut bytes: &[u8]) {
        while !self.over && !bytes.is_empty() {
            let Some(end) = memchr(b'\n', bytes) else {
                self.partial.extend_from_slice(bytes);
                self.over = self.read + self.partial.len() as u64 > SUMMARY_SCAN;
                return;
            };
            let length = (self.partial.len() + end + 1) as u64;
            if self.read + length > SUMMARY_SCAN {
                self.over = true;
                return;
            }
            self.read += length;
            if self.partial.is_empty() {
                self.count(&bytes[..end]);
            } else {
                let mut whole = std::mem::take(&mut self.partial);
                whole.extend_from_slice(&bytes[..end]);
                self.count(&whole);
            }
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
        let nearest =
            pool.iter().enumerate().filter(|(i, _)| !chosen.contains(i)).min_by_key(|&(_, q)| (q.0.abs_diff(target), q.0)).map(|(i, _)| i);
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

/// The file a line starts with, as in `src/a.rs:12:…`: a name with no spaces holding a `.` or `/`, before a `:`; a drive letter's colon is part of the name. @param line: the line.
/// A name whose segment after the last `.` is all ASCII digits is not a file: it is an IP address (`192.168.1.1`), a dotted date (`2026.12.13`) or a version (`1.2.3`). Real files with an all-digit last segment (`data.001`, `libfoo.so.1`) are refused too: rare in grep and compiler output, and far cheaper than summarising every one-server log as "1 file". A hostname still passes (`server01.example.com`, segment `com` is not digits): this rule does not fix hostnames.
pub(crate) fn file_named(line: &[u8]) -> Option<&[u8]> {
    // @param from: where to look from.
    let colon = |from: usize| memchr(b':', &line[from..]).map(|i| from + i);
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

/// Whether `line` holds `level` at `i` as a standalone uppercase token, as log lines print it (`ERROR code=…`, `[WARN] …`): bounded by bytes that are not letters, digits or `_`, so `ERRORS`, `HAS_ERROR_FLAG` and `MYERROR` do not count, and a zero counter (`ERROR=0`) does not either.
/// Bare lowercase words are not levels: `error handling completed` and `no errors found` stay uncounted (#54). @param line: a line. @param i: where to look. @param level: the word.
fn level_at(line: &[u8], i: usize, level: &[u8]) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let rest = &line[i..];
    rest.starts_with(level)
        && (i == 0 || !word(line[i - 1]))
        && match rest.get(level.len()).copied() {
            None => true,
            Some(b) if word(b) => false,
            Some(b'=') => {
                !(rest.get(level.len() + 1) == Some(&b'0') && rest.get(level.len() + 2).is_none_or(|&b| !b.is_ascii_digit() && b != b'.'))
            }
            Some(_) => true,
        }
}

/// Whether a line reports an error (`Some(true)`) or a warning (`Some(false)`), as compilers, test runners, tools and logs print them.
/// A line holding both is an error; a name such as `error::Kind` is neither. @param line: the line.
pub(crate) fn issue(line: &[u8]) -> Option<bool> {
    // @param i: where to look. @param words: what may stand there, in either case.
    let any = |i: usize, words: [&[u8]; 2]| {
        words.iter().any(|word| {
            let is_path = word.ends_with(b":") && line.get(i + word.len()) == Some(&b':');
            !is_path && line[i..].get(..word.len()).is_some_and(|here| here.eq_ignore_ascii_case(word))
        })
    };
    let mut warns = false;
    for (i, b) in line.iter().enumerate() {
        match b {
            b'e' | b'E' if any(i, [b"error:", b"error["]) || level_at(line, i, b"ERROR") => return Some(true),
            b'p' | b'P' if any(i, [b"panicked at"; 2]) => return Some(true),
            b'f' | b'F' if any(i, [b"fatal:"; 2]) || line[i..].starts_with(b"FAILED") => return Some(true),
            b'w' | b'W' if !warns => {
                warns = any(i, [b"warning:", b"warning["]) || level_at(line, i, b"WARN") || level_at(line, i, b"WARNING");
            }
            _ => {}
        }
    }
    warns.then_some(false)
}

/// A file holding all of a stream that was cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptFile {
    pub path: PathBuf,
    /// The file holds every byte: it did not reach its cap.
    pub whole: bool,
    /// The reply left lines out that no other line stands for.
    pub cut: bool,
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

/// The line standing for a cut: what was cut, and the command that prints it, or as much of it as a reply holds, from the file holding all of the stream.
/// @param cut: what was cut. @param raw: the file, or why there is none. @param read: the rest of the line, for a file by this name.
fn marker(cut: &str, raw: &Result<(String, u64, u64), String>, read: impl Fn(&str) -> String) -> String {
    match raw {
        Ok((path, written, total)) if written < total => format!("[... {cut}; the first {written} bytes are in \"{path}\" ...]"),
        Ok((path, ..)) => format!("[... {cut}{} ...]", read(path)),
        Err(e) if e.is_empty() => format!("[... {cut} ...]"),
        Err(e) => format!("[... {cut}; the whole output could not be kept: {e} ...]"),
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
    /// @param bytes: the next output bytes.
    fn feed(&mut self, mut bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            if self.escape == Escape::None && !self.cr {
                let plain = memchr2(0x1b, b'\r', bytes).unwrap_or(bytes.len());
                let whole = memrchr(b'\n', &bytes[..plain]).map_or(0, |i| i + 1);
                if whole > 0 {
                    out.append(&mut self.line);
                    out.extend_from_slice(&bytes[..whole]);
                }
                self.line.extend_from_slice(&bytes[whole..plain]);
                bytes = &bytes[plain..];
            }
            let Some((&b, rest)) = bytes.split_first() else { break };
            self.byte(b, &mut out);
            bytes = rest;
        }
        if self.escape == Escape::None && !self.cr && self.line.len() > LINE_HOLD {
            out.extend_from_slice(&self.line);
            self.line.clear();
        }
        out
    }

    /// @param b: one byte; @param out: cleaned bytes so far.
    fn byte(&mut self, b: u8, out: &mut Vec<u8>) {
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

    /// @param b: one byte; @param out: cleaned bytes so far.
    fn plain(&mut self, b: u8, out: &mut Vec<u8>) {
        if self.cr {
            match b {
                b'\n' => {
                    self.cr = false;
                    self.line.extend_from_slice(b"\r\n");
                    out.extend_from_slice(&self.line);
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
                out.extend_from_slice(&self.line);
                self.line.clear();
            }
            _ => self.line.push(b),
        }
    }

    fn end(&mut self) -> Vec<u8> {
        self.cr = false;
        std::mem::take(&mut self.line)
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

    /// @param cap: most bytes shown whole. @param pieces: the stream.
    fn feed(cap: usize, pieces: &[&[u8]]) -> Capped {
        let mut c = Capped::new(Room::new(cap));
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
        let mut c = Capped::new(Room::new(32 * 1024));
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

    /// Lines of a text, counted from 1. @param text: the text. @param first: the first line. @param last: the last line.
    fn lines(text: &str, first: usize, last: usize) -> String {
        text.split_inclusive('\n').skip(first - 1).take(last + 1 - first).collect()
    }

    /// The numbers in a cut's marker: the first and last line cut, all the lines, and the lines its command prints. @param out: the text shown.
    fn cut_range(out: &str) -> [usize; 5] {
        let marker = out.lines().find(|l| l.starts_with("[... lines ")).unwrap();
        let command = marker.split_once("sed -n '").unwrap().1.split_once("p'").unwrap().0;
        // @param text: where to look for numbers.
        let numbers = |text: &str| text.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect::<Vec<usize>>();
        let (all, asked) = (numbers(&marker[..marker.find(" cut").unwrap()]), numbers(command));
        [all[0], all[1], all[2], asked[0], asked[1]]
    }

    #[test]
    fn a_stream_that_fits_is_whole_and_a_longer_one_is_cut_short() {
        let files = files_in("whole");
        // @param bytes: how long the text is.
        let text = |bytes: usize| (0..bytes / 10).map(|i| format!("line {i:04}\n")).collect::<String>();
        // @param text: the stream.
        let show = |text: &str| {
            let mut c = Capped::with_files(Room::new(30_000), &files);
            c.push(text.as_bytes());
            c.finish_kept()
        };
        for bytes in [10, 4090, 4100, 29_990, 30_000] {
            assert_eq!(show(&text(bytes)), (text(bytes), None), "{bytes} bytes");
        }
        let long = text(99_990);
        let (out, kept) = show(&long);
        assert!(kept.is_some_and(|k| k.whole && k.cut) && (7000..=CUT + 300).contains(&out.len()), "{}", out.len());
        let [first, end, all, from, to] = cut_range(&out);
        assert_eq!((all, from), (9999, first));
        let next = lines(&long, from, to);
        assert!((25_000..30_000).contains(&next.len()) && show(&next) == (next.clone(), None), "{} bytes", next.len());
        assert_eq!(out.split_once("[... ").unwrap().0, lines(&long, 1, first - 1));
        assert!(out.ends_with(&lines(&long, end + 1, all)));
        let [first, end, _, from, to] = cut_range(&show(&text(31_000)).0);
        assert_eq!((first, end), (from, to));
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn routine_lines_are_counted_and_the_file_holding_them_named_once() {
        let files = files_in("folded");
        // @param from: the first test's number.
        let steps = |from: usize| (from..from + 400).map(|i| format!("test a::t{i} ... ok\n")).collect::<String>();
        let text = format!("{}test a::bad ... FAILED\n{}\ntest result: FAILED\n", steps(0), steps(400));
        let mut c = Capped::with_files(Room::new(30_000), &files);
        c.push(text.as_bytes());
        let (out, kept) = c.finish_kept();
        let kept = kept.unwrap();
        let path = slashed(&kept.path);
        let want = format!(
            "test a::t0 ... ok\n[... 399 more lines like it; all output in \"{path}\" ...]\ntest a::bad ... FAILED\n\
             test a::t400 ... ok\n[... 399 more lines like it ...]\n\ntest result: FAILED\n"
        );
        assert_eq!((out, kept.whole, kept.cut), (want, true, false));
        assert_eq!(std::fs::read_to_string(&kept.path).unwrap(), text);
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_counts_the_lines_that_folds_stand_for() {
        let files = files_in("folded_cut");
        let steps: String = (0..100).map(|i| format!("test a::t{i} ... ok\n")).collect();
        // @param from: the first number. @param n: how many lines.
        let other = |from: usize, n: usize| (from..from + n).map(|i| format!("something else, number {i}\n")).collect::<String>();
        for (middle, after) in [(1000, 60), (900, 20), (3000, 60), (40, 2000)] {
            let text = format!("{steps}{}{steps}{}", other(0, middle), other(middle, after));
            for size in [997, text.len()] {
                let mut c = Capped::with_files(Room::new(20_000), &files);
                text.as_bytes().chunks(size).for_each(|piece| c.push(piece));
                let (out, kept) = c.finish_kept();
                assert!(kept.is_some_and(|k| k.whole && k.cut));
                let [first, end, all, from, to] = cut_range(&out);
                assert_eq!((all, from), (text.lines().count(), first), "{middle} {after} {size}");
                let head = out.split_once("[... lines ").unwrap().0;
                assert!(lines(&text, 1, first - 1).ends_with(head.rsplit_once(" ...]\n").unwrap().1), "{middle} {after} {size}: {out}");
                let tail = out.split_once(" ...]\n").unwrap().1.rsplit_once(" ...]\n").unwrap().1;
                assert!(lines(&text, end + 1, all).ends_with(tail) && to <= end && to > from, "{middle} {after} {size}: {out}");
            }
        }
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_line_too_long_for_a_cut_shows_how_it_starts() {
        let files = files_in("long_line");
        let mut c = Capped::with_files(Room::new(100), &files);
        let text = format!("start{}\nsecond\nthird\n", "é".repeat(300));
        c.push(text.as_bytes());
        let out = c.finish();
        assert!(out.starts_with("startéé") && out.contains("é…\n[... lines 1-1 of 3 cut: sed -n '1,1p'"), "{out}");
        assert!(out.ends_with("]\nsecond\nthird\n"), "{out}");
        let mut c = Capped::with_files(Room::new(100), &files);
        c.push(format!("first\nsecond\n{}end", "é".repeat(300)).as_bytes());
        let out = c.finish();
        assert!(out.starts_with("first\nsecond\n[... lines 3-3 of 3 cut: ") && out.contains("]\n…éé") && out.ends_with("ééend"), "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn streams_that_do_not_fit_together_are_cut_the_longest_first() {
        let files = files_in("fit");
        // @param bytes: how long the text is.
        let text = |bytes: usize| (0..bytes / 10).map(|i| format!("line {i:04}\n")).collect::<String>();
        let mut texts = [text(9000), text(28_000), text(500), text(20_000)];
        let mut kept = [None, None, None, None];
        let before = texts.clone();
        let mut streams: Vec<_> = texts.iter_mut().zip(kept.iter_mut()).collect();
        fit(&mut streams, 48_000, Room::new(30_000), &files);
        assert_eq!([&texts[0], &texts[2], &texts[3]], [&before[0], &before[2], &before[3]]);
        assert!(texts[1].len() < CUT + 300 && kept[1].as_ref().is_some_and(|k| k.whole && k.cut));
        let [first, end, all, from, to] = cut_range(&texts[1]);
        assert_eq!((all, first, end), (2800, from, to));
        let mut streams: Vec<_> = texts.iter_mut().zip(kept.iter_mut()).collect();
        fit(&mut streams, 1000, Room::new(30_000), &files);
        assert!(texts.iter().all(|t| t.len() < CUT + 300) && texts[2] == before[2]);
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    /// The `[summary: …]` and `[line N: …]` lines after a cut's marker.
    fn summary(out: &str) -> Vec<&str> {
        out.lines().filter(|l| l.starts_with("[summary: ") || l.starts_with("[line ")).collect()
    }

    #[test]
    fn a_cut_search_output_is_summarised_by_file() {
        let files = files_in("summary_search");
        let mut c = Capped::with_files(Room::new(200), &files);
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
        let mut c = Capped::with_files(Room::new(200), &files);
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
        let mut c = Capped::with_files(Room::new(10), &files);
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
        let mut c = Capped::with_files(Room::new(200), &files);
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
        let mut c = Capped::with_files(Room::new(200), &files);
        let mut text = String::new();
        for i in 1..=300 {
            text.push_str(&format!("192.168.1.1:8080: GET /index{i}\n"));
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert!(summary(&out).is_empty(), "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_log_naming_a_second_ip_address_has_no_file_summary() {
        let files = files_in("summary_ip2");
        let mut c = Capped::with_files(Room::new(200), &files);
        let mut text = String::new();
        for i in 1..=300 {
            text.push_str(&format!("10.0.0.5:9000: {i} connected\n"));
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert!(summary(&out).is_empty(), "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_log_naming_a_dotted_date_has_no_file_summary() {
        let files = files_in("summary_dotted_date");
        let mut c = Capped::with_files(Room::new(200), &files);
        let mut text = String::new();
        for i in 1..=300 {
            text.push_str(&format!("2026.12.13: rotation {i} done\n"));
        }
        c.push(text.as_bytes());
        let out = c.finish();
        assert!(summary(&out).is_empty(), "{out}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_cut_log_naming_a_version_has_no_file_summary() {
        let files = files_in("summary_version");
        let mut c = Capped::with_files(Room::new(200), &files);
        let mut text = String::new();
        for i in 1..=300 {
            text.push_str(&format!("1.2.3: release note {i}\n"));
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
        let mut c = Capped::with_files(Room::new(200), &files);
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
        let mut c = Capped::with_files(Room::new(200), &files);
        let mut text = String::new();
        for i in 1..=300 {
            match i {
                120 => text.push_str("error[E0308]: mismatched types\n"),
                130 => text.push_str("warning: unused variable: `x`\n"),
                200 => text.push_str("test parse::tests::bad ... FAILED\n"),
                _ => text.push_str(&format!("checked crate{i} for error::Kind\n")),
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
            let mut c = Capped::with_files(Room::new(100), &files);
            c.push("x\ny\n".repeat(500).as_bytes());
            paths.push(c.finish_kept().1.unwrap().path);
        }
        let left: Vec<bool> = paths.iter().map(|p| p.exists()).collect();
        assert_eq!(left, [false, false, true, true]);
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_summary_quotes_errors_first_and_only_from_the_part_cut() {
        let files = files_in("summary_cut_part");
        let mut c = Capped::with_files(Room::new(200), &files);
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
        let mut c = Capped::with_files(Room::new(200), &files);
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
        let mut c = Capped::with_files(Room::new(200), &files);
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
        let mut c = Capped::with_files(Room::new(200), &files);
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
        let mut c = Capped::with_files(Room::new(4096), &files);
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
        let mut c = Capped::with_files(Room::new(200), &files);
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
        let mut c = Capped::with_files(Room::new(200), &files);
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
        let mut c = Capped::with_files(Room::new(4096), &files);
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
        let mut c = Capped::with_files(Room::new(100), &files);
        c.push("x\ny\n".repeat(500).as_bytes());
        let path = c.finish_kept().1.unwrap().path;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn plain_or_uncut_output_has_no_summary() {
        let files = files_in("summary_none");
        let mut c = Capped::with_files(Room::new(200), &files);
        c.push((1..=500).map(|i| format!("{i}\n")).collect::<String>().as_bytes());
        assert!(summary(&c.finish()).is_empty());
        let mut c = Capped::with_files(Room::new(2000), &files);
        c.push(b"src/a.rs:1:error: x\n");
        assert_eq!(c.finish(), "src/a.rs:1:error: x\n");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    /// @param pieces: output pieces fed one by one.
    fn redacted(pieces: &[&[u8]]) -> String {
        let mut redact = Redactor::default();
        let mut out = Vec::new();
        for piece in pieces {
            out.extend_from_slice(&redact.feed(piece));
        }
        out.extend_from_slice(&redact.end());
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn secret_shapes_are_redacted() {
        let github = format!("ghp_{}", "A1".repeat(18));
        let fine = format!("github_pat_{}", "C3_".repeat(10));
        let aws = format!("AKIA{}", "1234567890ABCDEF");
        let stripe = format!("sk_live_{}", "a1".repeat(12));
        let text = format!(
            "a {github} b\n{fine}\n{aws}\n{stripe}\nAuthorization: Bearer abcDEF123456._-xyz\nAuthorization: Basic dXNlcjpwYXNzd29yZA==\nBearer abcDEF1234567890\npostgres://user:Passw0rd123@db.example/app\nAPI_KEY=Abc123456789xyz\n{{\"password\": \"Abc123456789\"}}\n-----BEGIN RSA PRIVATE KEY-----\nMIIBfakefakefake1234567890\n-----END RSA PRIVATE KEY-----\ndone\n"
        );
        let out = redacted(&[text.as_bytes()]);
        for secret in [
            github.as_str(),
            fine.as_str(),
            aws.as_str(),
            stripe.as_str(),
            "abcDEF123456._-xyz",
            "dXNlcjpwYXNzd29yZA==",
            "abcDEF1234567890",
            "Passw0rd123",
            "Abc123456789xyz",
            "Abc123456789",
            "MIIBfakefakefake1234567890",
        ] {
            assert!(!out.contains(secret), "{secret} leaked in {out}");
        }
        assert!(out.contains("a [redacted] b"), "{out}");
        assert!(out.contains("postgres://user:[redacted]@db.example/app"), "{out}");
        assert!(out.contains("API_KEY=[redacted]"), "{out}");
        assert!(out.contains("\"password\": \"[redacted]\""), "{out}");
        assert!(out.contains("-----BEGIN RSA PRIVATE KEY-----\n[redacted]\n-----END RSA PRIVATE KEY-----\ndone"), "{out}");
    }

    #[test]
    fn a_secret_split_across_chunks_is_redacted_at_every_split() {
        let github = format!("ghp_{}", "A1".repeat(18));
        let text = format!(
            "x {github} y\nAPI_KEY=Abc123456789xyz\npostgres://user:Passw0rd123@db.example/app\nAuthorization: Bearer abcDEF1234567890\n-----BEGIN PRIVATE KEY-----\nMIIBfakefakefake1234567890\n-----END PRIVATE KEY-----\n"
        );
        for split in 0..=text.len() {
            let out = redacted(&[&text.as_bytes()[..split], &text.as_bytes()[split..]]);
            for secret in [github.as_str(), "Abc123456789xyz", "Passw0rd123", "abcDEF1234567890", "MIIBfakefakefake1234567890"] {
                assert!(!out.contains(secret), "split {split}: {secret} leaked in {out}");
            }
        }
        let pieces: Vec<&[u8]> = text.as_bytes().chunks(1).collect();
        let out = redacted(&pieces);
        assert!(!out.contains(&github) && out.contains("[redacted]"), "{out}");
    }

    #[test]
    fn ordinary_output_is_not_redacted() {
        let text = "token_count=123456789012\npassword: string\ntoken=abc123\nsha256=abcdef1234567890abcdef1234567890\nid=550e8400-e29b-41d4-a716-446655440000\ncommit da39a3ee5e6b4b0d3255bfef95601890afd80709\nBearer authentication is required\npk_live_1234567890abcdef\npassword = example123456\nhttps://example.com:8080/path\ngit@github.com:org/repo.git\nlet password = get_password();\nAuthorization: Bearer short\nmonkey=Abc123456789\nsession=abc\nerror: something failed\n";
        assert_eq!(redacted(&[text.as_bytes()]), text);
    }

    #[test]
    fn gate_cases_are_redacted() {
        let hf = format!("hf_{}", "a1".repeat(12));
        let npm = format!("npm_{}", "b2".repeat(12));
        let google = format!("ya29.{}", "c3-".repeat(10));
        let generic = format!("sk-{}", "d4".repeat(18));
        let embedded = format!("x-ghp_{}", "E5".repeat(18));
        let text = format!(
            "{{\"accessToken\": \"Abc123456789xyz\", \"clientSecret\": \"Def4567890abc\", \"authToken\": \"Ghi7890123def\", \"refreshToken\": \"Jkl0123456ghi\", \"privateKey\": \"Mno3456789jkl\"}}\n{{\"password\": \"correcthorsebattery\"}}\npassword=P@ssw0rd!\npwd=Ab1!xy\nPASSWORD_HASH=abcdef1234567890\nBasic dXNlcjpwYXNz\n{hf}\n{npm}\n{google}\n{generic}\n{embedded}\nhttps://user:p@ssw0rd@db.example/app\nhttps://user:pa/ssw0rd@db.example/app\n//user:Passw0rd123@db.example/app\nhttps://user:Passw0rd123@db.example\n-----begin rsa private key-----\nMIIBfakefakefake1234567890\n-----end rsa private key-----\n{{\\\"password\\\": \\\"Abc123456789\\\"}}\n\"password\": \"correct horse battery\"\n"
        );
        let out = redacted(&[text.as_bytes()]);
        for secret in [
            "Abc123456789xyz",
            "Def4567890abc",
            "Ghi7890123def",
            "Jkl0123456ghi",
            "Mno3456789jkl",
            "correcthorsebattery",
            "P@ssw0rd!",
            "Ab1!xy",
            "abcdef1234567890",
            "dXNlcjpwYXNz",
            hf.as_str(),
            npm.as_str(),
            google.as_str(),
            generic.as_str(),
            "p@ssw0rd",
            "pa/ssw0rd",
            "Passw0rd123",
            "MIIBfakefakefake1234567890",
            "Abc123456789",
            "correct horse battery",
        ] {
            assert!(!out.contains(secret), "{secret} leaked in {out}");
        }
        assert!(out.contains("https://user:[redacted]@db.example/app"), "{out}");
        assert!(out.contains("//user:[redacted]@db.example/app"), "{out}");
        assert!(out.contains("-----begin rsa private key-----\n[redacted]\n-----end rsa private key-----"), "{out}");
    }

    #[test]
    fn gate_cases_split_across_chunks_are_redacted() {
        let text = "{\"accessToken\": \"Abc123456789xyz\"}\n//user:Passw0rd123@db.example/app\n-----begin private key-----\nMIIBfakefakefake1234567890\n-----end private key-----\n";
        for split in 0..=text.len() {
            let out = redacted(&[&text.as_bytes()[..split], &text.as_bytes()[split..]]);
            for secret in ["Abc123456789xyz", "Passw0rd123", "MIIBfakefakefake1234567890"] {
                assert!(!out.contains(secret), "split {split}: {secret} leaked in {out}");
            }
        }
        let spaced = format!("API_KEY{}=Abc123456789xyz\n", " ".repeat(100));
        let out = redacted(&[&spaced.as_bytes()[..107], &spaced.as_bytes()[107..]]);
        assert!(!out.contains("Abc123456789xyz"), "{out}");
        let long_value = format!("API_KEY={}1 rest\n", "a".repeat(600));
        let pieces: Vec<&[u8]> = long_value.as_bytes().chunks(97).collect();
        assert_eq!(redacted(&pieces), "API_KEY=[redacted] rest\n");
        let long_userinfo = format!("https://user:{}@db.example/app\n", "P".repeat(1500));
        let pieces: Vec<&[u8]> = long_userinfo.as_bytes().chunks(97).collect();
        assert_eq!(redacted(&pieces), "https://user:[redacted]@db.example/app\n");
    }

    #[test]
    fn ordinary_gate_neighbours_are_not_redacted() {
        let text = "password: string\nAuthorization: Bearer authentication\nBasic authentication is required\nBasic configuration guide\nBearer authentication is required\ntoken=abc123\nmonkey=Abc123456789\nhttps://example.com:8080/path@other.example\nhttps://example.com/@user\ngit@github.com:org/repo.git\nlet password = get_password();\nlet password = user_password;\nlet token = access_token_value;\nsecret: required\nsession=abc\n";
        assert_eq!(redacted(&[text.as_bytes()]), text);
        let mut redact = Redactor::default();
        assert_eq!(redact.feed(b"hello-world"), b"");
        assert_eq!(redact.feed(b" hello\n"), b"hello-world hello\n");
        let mut redact = Redactor::default();
        assert_eq!(redact.feed(b"API_KEY"), b"");
        let out = redact.feed(b"=Abc123456789xyz\n");
        assert_eq!(String::from_utf8(out).unwrap(), "API_KEY=[redacted]\n");
    }

    #[test]
    fn gate2_cases_are_redacted() {
        let text = "PASSWORD_HASH=$2b$12$abcdefghijklmnopqrstuvwx\npassword_hash=$argon2id$v=19$m=65536,t=3,p=4$c2FsdA$aGFzaA\npassword_hash=$6$rounds=5000$saltstring$abcdefghijklmnopqrstuvwx\n{\"password_hash\":\"$2b$12$abcdefghijklmnopqrstuvwx\"}\npassword_hash:$2b$12$abcdefghijklmnopqrstuvwx\npassword=correct.horse.battery\n{\"password\":\"correct.horse.battery\"}\npassword=authentication\npassword=credentials\n{\"password\":\"authentication\"}\npassword=examplePassword123\npassword=changeme123456\npassword=aaaaaaaa\npassword=Abc123456789(\npassword=$ecret123456\npasswordValue=Abc123456789xyz\ntokenValue=Abc123456789xyz\napiKeyValue=Abc123456789xyz\n<password>correcthorsebattery</password>\n<ns:password>correct horse battery</ns:password>\n--password correcthorsebattery\n--password \"correct horse battery\"\npassword => correcthorsebattery\npassword:=correcthorsebattery\nAuthorization: Digest username=\"u\", response=\"abcdef1234567890abcdef1234567890\"\nAuthorization: ApiKey Abc123456789xyz\ntoken=abcdefghijklmnopqrst\nclientSecret=abcdefghijklmnopqrstuvwxyzabcde\nBearer abcdefghijklmnopqrst\nBasic abcdefghijklmnopqrst\ntoken=abcdefgh.ijklmnop.qrstuvwx\n";
        let out = redacted(&[text.as_bytes()]);
        for secret in [
            "$2b$12$abcdefghijklmnopqrstuvwx",
            "$argon2id$",
            "c2FsdA$aGFzaA",
            "$6$rounds=5000$",
            "correct.horse.battery",
            "authentication",
            "credentials",
            "examplePassword123",
            "changeme123456",
            "aaaaaaaa",
            "Abc123456789",
            "$ecret123456",
            "Abc123456789xyz",
            "correcthorsebattery",
            "correct horse battery",
            "abcdef1234567890abcdef1234567890",
            "abcdefghijklmnopqrst",
            "abcdefghijklmnopqrstuvwxyzabcde",
            "abcdefgh.ijklmnop.qrstuvwx",
        ] {
            assert!(!out.contains(secret), "{secret} leaked in {out}");
        }
        assert!(out.contains("PASSWORD_HASH=[redacted]"), "{out}");
        assert!(out.contains("<password>[redacted]</password>"), "{out}");
        assert!(out.contains("--password [redacted]"), "{out}");
        assert!(out.contains("response=\"[redacted]\"") || out.contains("response=\"[redacted]"), "{out}");
    }

    #[test]
    fn gate2_cases_split_across_chunks_are_redacted() {
        let text = "PASSWORD_HASH=$2b$12$abcdefghijklmnopqrstuvwx\npassword_hash=$argon2id$v=19$m=65536,t=3,p=4$c2FsdA$aGFzaA\npasswordValue=correcthorsebattery\n<password>correcthorsebattery</password>\n--password correcthorsebattery\npassword => correcthorsebattery\nAuthorization: Digest username=\"u\", response=\"abcdef1234567890abcdef1234567890\"\n";
        for split in 0..=text.len() {
            let out = redacted(&[&text.as_bytes()[..split], &text.as_bytes()[split..]]);
            for secret in ["$2b$12$abcdefghijklmnopqrstuvwx", "c2FsdA$aGFzaA", "correcthorsebattery", "abcdef1234567890abcdef1234567890"] {
                assert!(!out.contains(secret), "split {split}: {secret} leaked in {out}");
            }
        }
        let pieces: Vec<&[u8]> = text.as_bytes().chunks(1).collect();
        let out = redacted(&pieces);
        assert!(!out.contains("correcthorsebattery") && !out.contains("c2FsdA$aGFzaA"), "{out}");
    }

    #[test]
    fn ordinary_gate2_neighbours_are_not_redacted() {
        let text = "password: string\npassword: required\npasswordValue: string\nlet password = get_password();\nlet password = user_password;\npassword = config.db.password\npassword = examplePassword123\npassword = authentication\npassword = correct.horse.battery\npassword = aaaaaaaa\npassword=$DB_PASSWORD\npassword=********\ntoken = abcdefghijklmnopqrst\nBearer authentication is required\nBasic configuration guide\n--password <password>\n--password required\n--password --help\n<password>string</password>\nAuthorization: Digest username=\"u\", response=\"abc123\"\napi_key=example123456789\n";
        assert_eq!(redacted(&[text.as_bytes()]), text);
    }

    #[test]
    fn gate3_prefixed_keys_split_across_chunks_are_redacted() {
        let text = "<x:password>correcthorsebattery</x:password>\n<ns:password>correcthorsebattery</ns:password>\n<a:b:password>correcthorsebattery</a:b:password>\n<namespace:password>correcthorsebattery</namespace:password>\n<x:token>Abc123456789xyz</x:token>\ndbPassword=correcthorsebattery\nmyApiKey=Abc123456789xyz\ndb_password=correcthorsebattery\n--db-password correcthorsebattery\n";
        for split in 0..=text.len() {
            let out = redacted(&[&text.as_bytes()[..split], &text.as_bytes()[split..]]);
            for secret in ["correcthorsebattery", "Abc123456789xyz"] {
                assert!(!out.contains(secret), "split {split}: {secret} leaked in {out}");
            }
        }
        let pieces: Vec<&[u8]> = text.as_bytes().chunks(1).collect();
        let out = redacted(&pieces);
        assert!(!out.contains("correcthorsebattery") && !out.contains("Abc123456789xyz"), "{out}");
        let ordinary = "<ns:note>hello world</ns:note>\ndbNote=hello\nmyApiNote=hello\ndb_note=hello\n--db-note hello\nnamespace=hello\n";
        for split in 0..=ordinary.len() {
            assert_eq!(redacted(&[&ordinary.as_bytes()[..split], &ordinary.as_bytes()[split..]]), ordinary, "split {split}");
        }
        let pieces: Vec<&[u8]> = ordinary.as_bytes().chunks(1).collect();
        assert_eq!(redacted(&pieces), ordinary);
    }

    #[test]
    fn gate4_escaped_quote_keys_split_across_chunks_are_redacted() {
        let text = "{\\\"dbPassword\\\":\\\"correcthorsebattery\\\"} ordinary tail\n{\\\"password\\\":\\\"correcthorsebattery\\\"} ordinary tail\n{\\\"dbPassword\\\"=\\\"correcthorsebattery\\\"} ordinary tail\n{\\'dbPassword\\':\\'correcthorsebattery\\'} ordinary tail\n{\\\"dbPassword\\\" : \\\"correcthorsebattery\\\"} ordinary tail\n{\\\"dbPassword\\\":\\\"correct\\\\\\\"horsebattery\\\"} ordinary tail\n";
        let want = "{\\\"dbPassword\\\":\\\"[redacted]\\\"} ordinary tail\n{\\\"password\\\":\\\"[redacted]\\\"} ordinary tail\n{\\\"dbPassword\\\"=\\\"[redacted]\\\"} ordinary tail\n{\\'dbPassword\\':\\'[redacted]\\'} ordinary tail\n{\\\"dbPassword\\\" : \\\"[redacted]\\\"} ordinary tail\n{\\\"dbPassword\\\":\\\"[redacted]\\\"} ordinary tail\n";
        assert_eq!(redacted(&[text.as_bytes()]), want);
        for split in 0..=text.len() {
            assert_eq!(redacted(&[&text.as_bytes()[..split], &text.as_bytes()[split..]]), want, "split {split}");
        }
        let pieces: Vec<&[u8]> = text.as_bytes().chunks(1).collect();
        assert_eq!(redacted(&pieces), want);
        let long = format!("{{\\\"dbPassword\\\":\\\"{}\\\"}} ordinary tail\n", "correcthorsebattery".repeat(12));
        let long_want = "{\\\"dbPassword\\\":\\\"[redacted]\\\"} ordinary tail\n";
        for split in 0..=long.len() {
            assert_eq!(redacted(&[&long.as_bytes()[..split], &long.as_bytes()[split..]]), long_want, "long split {split}");
        }
        let pieces: Vec<&[u8]> = long.as_bytes().chunks(1).collect();
        assert_eq!(redacted(&pieces), long_want);
        let ordinary = "{\\\"dbNote\\\":\\\"hello\\\"} ordinary tail\n{\\'note\\':\\'hello\\'} ordinary tail\nhello\\ world\n";
        assert_eq!(redacted(&[ordinary.as_bytes()]), ordinary);
        for split in 0..=ordinary.len() {
            assert_eq!(redacted(&[&ordinary.as_bytes()[..split], &ordinary.as_bytes()[split..]]), ordinary, "ordinary split {split}");
        }
        let pieces: Vec<&[u8]> = ordinary.as_bytes().chunks(1).collect();
        assert_eq!(redacted(&pieces), ordinary);
    }

    #[test]
    fn stream_base_tracks_every_fed_byte() {
        let mut redact = Redactor::default();
        let mut fed = 0;
        for piece in [
            &b"12345"[..],
            b"API_KEY=Abc123456789xyz",
            b"morevalue",
            b"tail\nnext",
            b" password=\"Abc123456789xyz",
            b"more",
            b"tail\" done\n",
            b"https://user:Passw0rd123@db.example/app\n",
            b"{\\\"dbPassword\\\":\\\"correcthorsebattery\\",
            b"\"} ordinary\n",
            b"hello\\",
            b" world\n",
            b"hello",
        ] {
            fed += piece.len();
            redact.feed(piece);
            assert_eq!(redact.base + redact.pending.len(), fed, "after {piece:?}");
        }
        redact.end();
        assert_eq!(redact.base, fed);
    }

    #[test]
    fn repeated_prefixed_patterns_stay_linear() {
        let started = std::time::Instant::now();
        let xml = "<namespace:note>hello</namespace:note>".repeat(10_000);
        assert_eq!(redacted(&[xml.as_bytes()]), xml);
        let flag = "--db-note hello ".repeat(20_000);
        assert_eq!(redacted(&[flag.as_bytes()]), flag);
        let escaped = "hello\\".repeat(20_000);
        assert_eq!(redacted(&[escaped.as_bytes()]), escaped);
        let word = "a".repeat(50_000);
        let pieces: Vec<&[u8]> = word.as_bytes().chunks(1).collect();
        assert_eq!(redacted(&pieces), word);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());
    }

    #[test]
    fn repeated_url_patterns_stay_linear() {
        let started = std::time::Instant::now();
        let short_scheme = "ab://u:".repeat(100_000);
        assert_eq!(redacted(&[short_scheme.as_bytes()]), short_scheme);
        let long_scheme = "https://user:".repeat(50_000);
        assert_eq!(redacted(&[long_scheme.as_bytes()]), long_scheme);
        let bad_host = "ab://u:pa/@h:zz".repeat(20_000);
        assert_eq!(redacted(&[bad_host.as_bytes()]), bad_host);
        let long_bad_host = format!("{}pa/{}{}:b\n", "ab://u:".repeat(200), "@".repeat(100), "a".repeat(4000));
        assert_eq!(redacted(&[long_bad_host.as_bytes()]), long_bad_host);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());
    }

    #[test]
    fn repeated_assignment_patterns_stay_linear() {
        let started = std::time::Instant::now();
        let password = "password=".repeat(30_000);
        assert_eq!(redacted(&[password.as_bytes()]), "password=[redacted]");
        let token = "token=".repeat(30_000);
        assert_eq!(redacted(&[token.as_bytes()]), "token=[redacted]");
        let placeholder = "api_key=example".repeat(20_000);
        let out = redacted(&[placeholder.as_bytes()]);
        assert_eq!(out.len(), placeholder.len());
        let marker = "-----BEGIN ".repeat(20_000);
        let out = redacted(&[marker.as_bytes()]);
        assert_eq!(out.len(), marker.len());
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());
    }

    #[test]
    fn the_quick_looks_pass_over_no_secret() {
        for start in PREFIXES.iter().map(|prefix| prefix.0).chain(WORDS.iter().copied()).chain([
            b"--token".as_slice(),
            b"-----BEGIN",
            b"//",
            b"<a",
            b"=",
        ]) {
            for before in [b"\"", b"\n", b"(", b"^"] {
                let text = [before, start].concat();
                assert_eq!(next_start(&text, None, 0, text.len()), before.len(), "{}", String::from_utf8_lossy(&text));
                assert_eq!(next_start(start, before.last().copied(), 0, 1), 0, "{}", String::from_utf8_lossy(start));
                assert_eq!(next_start(&text[..=before.len()], None, 0, text.len()), before.len(), "{}", String::from_utf8_lossy(&text));
            }
        }
        for word in WORDS {
            assert_eq!(next_start(&word.to_ascii_uppercase(), None, 0, 1), 0);
        }
        for key in PASSWORD_KEYWORDS.iter().chain(SECRET_KEYWORDS) {
            assert!(secret_key(key).is_some() && secret_key(&key.to_ascii_uppercase()).is_some(), "{}", String::from_utf8_lossy(key));
        }
        assert_eq!(next_start(b"plain words and numbers 12", None, 0, 26), 26);
    }

    #[test]
    fn redaction_can_be_turned_off_for_exact_output() {
        let github = format!("ghp_{}", "A1".repeat(18));
        let text = format!("{github}\n");
        let mut c = Capped::new(Room::new(1000)).redacting(false);
        c.push(text.as_bytes());
        assert_eq!(c.finish(), text);
        let mut c = Capped::new(Room::new(1000));
        c.push(text.as_bytes());
        assert_eq!(c.finish(), "[redacted]\n");
    }

    #[test]
    fn a_cut_secret_is_redacted_in_the_reply_summary_and_kept_file() {
        let files = files_in("redact_cut");
        let github = format!("ghp_{}", "A1".repeat(18));
        let mut text = String::new();
        for i in 1..=300 {
            if i == 150 {
                text.push_str(&format!("error: leaked {github}\n"));
            } else {
                text.push_str(&format!("step {i}\n"));
            }
        }
        let mut c = Capped::with_files(Room::new(200), &files);
        c.push(text.as_bytes());
        let (out, kept) = c.finish_kept();
        assert!(!out.contains(&github), "{out}");
        let mut quoted = false;
        for line in summary(&out) {
            quoted |= line.contains("[redacted]");
        }
        assert!(quoted, "{out}");
        let kept_text = std::fs::read_to_string(kept.unwrap().path).unwrap();
        assert!(!kept_text.contains(&github) && kept_text.contains("[redacted]"), "{kept_text}");
        let _ = std::fs::remove_dir_all(&files.dir);
    }

    #[test]
    fn a_long_secret_value_is_swallowed_whole() {
        let value = format!("Abc123{}", "x9".repeat(1000));
        let text = format!("API_KEY={value} rest\n");
        let pieces: Vec<&[u8]> = text.as_bytes().chunks(97).collect();
        let out = redacted(&pieces);
        assert_eq!(out, "API_KEY=[redacted] rest\n");
    }

    #[test]
    fn an_unended_private_key_body_is_redacted() {
        let out = redacted(&[b"-----BEGIN PRIVATE KEY-----\nMIIBfakefakefake1234567890\n"]);
        assert_eq!(out, "-----BEGIN PRIVATE KEY-----\n[redacted]\n");
    }

    #[test]
    fn ansi_colour_does_not_hide_a_secret() {
        let colored = "\x1b[1;39m{\x1b[0m\n  \x1b[1;34m\"password\"\x1b[0m\x1b[1;39m:\x1b[0m \x1b[0;32m\"hunter2secret\"\x1b[0m\n\x1b[1;39m}\x1b[0m\n";
        let want =
            "\x1b[1;39m{\x1b[0m\n  \x1b[1;34m\"password\"\x1b[0m\x1b[1;39m:\x1b[0m \x1b[0;32m\"[redacted]\"\x1b[0m\n\x1b[1;39m}\x1b[0m\n";
        assert_eq!(redacted(&[colored.as_bytes()]), want);
        for split in 0..=colored.len() {
            assert_eq!(redacted(&[&colored.as_bytes()[..split], &colored.as_bytes()[split..]]), want, "split {split}");
        }
        let pieces: Vec<&[u8]> = colored.as_bytes().chunks(1).collect();
        assert_eq!(redacted(&pieces), want);
        let split_key = "\x1b[31mpass\x1b[0mword=hunter2secret\n";
        assert_eq!(redacted(&[split_key.as_bytes()]), "\x1b[31mpass\x1b[0mword=[redacted]\n");
        let plain_color = "\x1b[31mhello\x1b[0m world\n";
        assert_eq!(redacted(&[plain_color.as_bytes()]), plain_color);
        let osc = "\x1b]0;password=hunter2secret\x07hello\n";
        assert_eq!(redacted(&[osc.as_bytes()]), "hello\n");
    }

    #[test]
    fn overwritten_text_does_not_count_against_the_cap() {
        let mut c = Capped::new(Room::new(100));
        for i in 0..10_000 {
            c.push(format!("\rprogress {i}").as_bytes());
        }
        c.push(b"\n");
        assert_eq!(c.finish(), "progress 9999\n");
    }
}
