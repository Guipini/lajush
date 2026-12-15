//! Notes for output an agent has already been sent.
//!
//! The command runs (or is answered from [`crate::cache`]) as usual. When it finishes with the same status
//! and the same output that the same command line in the same folder gave
//! last time, and that output is at least [`crate::config::Config::same_min`]
//! bytes, the reply carries a one-line note in its place: when it was given,
//! and a file holding it with the command that prints it. The note stands
//! alone, so a reader that never saw the first reply (another agent on the
//! same server, or one whose context was compacted) still gets the output.
//! A cut stream counts as the same only when both files hold all of it and
//! their bytes are equal.
//!
//! When the stdout differs instead and the lines that changed (with
//! [`DELTA_CONTEXT`] lines around each, as unified-diff hunks) are under
//! half of it and smaller than the reply it replaces, the reply carries
//! those lines under a line naming a file that holds all of it
//! ([`crate::config::Config::delta`]). That holds when the output was cut
//! both times too, comparing the whole kept files within a bounded budget:
//! a change hidden in the cut middle is shown, never silently repeated as
//! the same head and tail (#54). When the changed lines cannot be shown
//! and the current output is cut, a notice that it changed (or that the
//! cut part could not be compared) stands above the cut output instead.

use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use crate::output::{self, KeptFile, OutputFiles};
use crate::session::{Outcome, Status};

/// Most commands remembered.
const ENTRIES: usize = 64;

/// Most output bytes remembered, over all commands.
const BYTES: usize = 4 * 1024 * 1024;

/// Lines of context around each change a changed output is sent as.
const DELTA_CONTEXT: usize = 2;

/// Most bytes of each stdout a changed-output comparison reads. Past it
/// the change is named, not shown line by line (#54).
const MAX_COMPARE_BYTES: u64 = 4 * 1024 * 1024;

/// Most lines of each stdout a changed-output comparison diffs.
const MAX_COMPARE_LINES: usize = 100_000;

/// A note standing for output sent before.
#[derive(Debug, PartialEq, Eq)]
pub struct Note {
    pub text: String,
    /// The note's files hold stderr too; else stderr is sent as usual.
    pub covers_stderr: bool,
    /// The note holds the lines that changed, not a pointer to output sent before.
    pub delta: bool,
    /// The note stands above the output instead of replacing it: a change
    /// that cannot be shown line by line, over the cut output (#54).
    pub prepend: bool,
}

/// One stream as a reply gave it: its text, and its file when it was cut.
#[derive(Clone)]
struct Stream {
    text: String,
    file: Option<KeptFile>,
}

impl Stream {
    fn of(text: &str, file: Option<&KeptFile>) -> Self {
        Self { text: text.to_owned(), file: file.cloned() }
    }

    /// Whether `self` and `other` hold the same bytes: the text of a stream
    /// that was not cut, all of the file of one that was.
    fn same_as(&self, other: &Self) -> bool {
        match (&self.file, &other.file) {
            (None, None) => self.text == other.text,
            (Some(a), Some(b)) => a.whole && b.whole && same_bytes(&a.path, &b.path),
            _ => false,
        }
    }

    /// All of the stream, when it is at hand within the comparison budget:
    /// the text of one that was not cut, the whole kept file of one that
    /// was. `None` past the budget, when the file holds only part of it, or
    /// when the file cannot be read.
    fn whole_bytes(&self) -> Option<Vec<u8>> {
        match &self.file {
            None => (self.text.len() as u64 <= MAX_COMPARE_BYTES).then(|| self.text.clone().into_bytes()),
            Some(file) if file.whole => {
                match std::fs::metadata(&file.path) {
                    Ok(m) if m.len() <= MAX_COMPARE_BYTES => {}
                    _ => return None,
                }
                let mut bytes = Vec::new();
                std::fs::File::open(&file.path).ok()?.take(MAX_COMPARE_BYTES + 1).read_to_end(&mut bytes).ok()?;
                (bytes.len() as u64 <= MAX_COMPARE_BYTES).then_some(bytes)
            }
            Some(_) => None,
        }
    }

    /// Whether all of the stream is at hand in principle, budget aside, so
    /// a difference from another complete stream is known, not guessed.
    fn complete(&self) -> bool {
        match &self.file {
            None => true,
            Some(file) => file.whole && file.path.exists(),
        }
    }
}

/// What a command gave last time.
struct Last {
    command: String,
    cwd: Option<String>,
    exit: u8,
    stdout: Stream,
    stderr: Stream,
    at: Instant,
    /// The file a note named for this output, when it was not cut.
    note_file: Option<PathBuf>,
}

impl Last {
    fn size(&self) -> usize {
        self.command.len() + self.stdout.text.len() + self.stderr.text.len()
    }
}

/// The outputs commands gave last time, most recent last.
pub struct Same {
    min: Option<usize>,
    /// Send a changed output as the lines that changed.
    delta: bool,
    files: OutputFiles,
    last: Mutex<VecDeque<Last>>,
}

impl Same {
    /// Notes outputs of at least `min` bytes (none when `None`), keeping
    /// their files under `files`.
    pub fn new(min: Option<usize>, delta: bool, files: OutputFiles) -> Self {
        Self { min, delta, files, last: Mutex::new(VecDeque::new()) }
    }

    /// The note to send instead of `outcome`'s output, if the same command in
    /// the same folder gave the same output last time; remembers `outcome`
    /// either way.
    pub fn note(&self, command: &str, cwd: Option<&str>, outcome: &Outcome) -> Option<Note> {
        let min = self.min?;
        let previous = {
            let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
            let found = last.iter().position(|l| l.command == command && l.cwd.as_deref() == cwd);
            found.and_then(|i| last.remove(i))
        };
        let Status::Done { exit } = outcome.status else { return None };
        let stdout = Stream::of(&outcome.stdout, outcome.stdout_file.as_ref());
        let stderr = Stream::of(&outcome.stderr, outcome.stderr_file.as_ref());
        let size = outcome.stdout.len() + outcome.stderr.len();
        // Files are compared without the lock held.
        let stdout_same = previous.as_ref().is_some_and(|p| p.stdout.same_as(&stdout));
        let same = previous.as_ref().is_some_and(|p| p.exit == exit && stdout_same && p.stderr.same_as(&stderr));
        let mut entry =
            Last { command: command.to_owned(), cwd: cwd.map(str::to_owned), exit, stdout, stderr, at: Instant::now(), note_file: None };
        let note = match previous {
            Some(p) if same && size >= min => {
                entry.at = p.at;
                entry.note_file = p.note_file.filter(|f| f.exists());
                self.write_note(outcome, &mut entry)
            }
            // A changed stdout is named even with delta off when it is cut:
            // delta off turns off the changed lines, not the warning that
            // the cut part changed (#54).
            Some(p) if !stdout_same && outcome.stdout.len() >= min => self.delta_note(&p, outcome, &entry.stdout),
            _ => None,
        };
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        last.push_back(entry);
        let mut bytes: usize = last.iter().map(Last::size).sum();
        while last.len() > ENTRIES || bytes > BYTES {
            let Some(old) = last.pop_front() else { break };
            bytes -= old.size();
        }
        note
    }

    /// The lines of `outcome`'s stdout that changed since `previous` gave
    /// its own, under a line naming a file that holds all of it. The whole
    /// kept files are compared when the output was cut, within the
    /// comparison budget, so a middle change is shown (#54). When the
    /// changed lines cannot be shown and the current output is cut, a
    /// notice stands above it: that it changed, when that is known, or
    /// that the cut part could not be compared, when it is not. `None`
    /// when the current output is sent whole anyway, so the change is
    /// there to see.
    fn delta_note(&self, previous: &Last, outcome: &Outcome, current: &Stream) -> Option<Note> {
        let ago = previous.at.elapsed().as_secs();
        let cut = outcome.stdout_file.is_some();
        let notice = |text: String| Some(Note { text, covers_stderr: false, delta: true, prepend: true });
        let (Some(before), Some(now)) = (previous.stdout.whole_bytes(), current.whole_bytes()) else {
            if !cut {
                return None;
            }
            if previous.stdout.complete() && current.complete() {
                return notice(format!("[stdout changed since {ago} s ago; the changed lines are not shown: too large to compare]"));
            }
            // Not known to have changed: say only that the part a reply
            // leaves out could not be checked, and only when the part it
            // shows looks the same as last time.
            if previous.stdout.text == outcome.stdout {
                return notice(format!("[stdout may have changed since {ago} s ago; the cut part could not be compared with last time]"));
            }
            return None;
        };
        if before == now {
            return None;
        }
        let lines = |bytes: &[u8]| bytes.iter().filter(|&&b| b == b'\n').count();
        if self.delta && lines(&before) <= MAX_COMPARE_LINES && lines(&now) <= MAX_COMPARE_LINES {
            let hunks = crate::diff::unified_hunks(&before, &now, DELTA_CONTEXT);
            let path = match &outcome.stdout_file {
                Some(file) => output::slashed(&file.path),
                None => output::slashed(&output::keep_text(&self.files, &outcome.stdout).ok()?),
            };
            let count = lines(&now) + usize::from(!now.is_empty() && now.last() != Some(&b'\n'));
            let head = format!("[stdout changed since {ago} s ago; all {count} lines in \"{path}\"; changed lines:]\n");
            // Worth sending only when it saves against both the whole
            // output and the cut reply it replaces.
            if !hunks.is_empty() && hunks.len() * 2 < now.len() && head.len() + hunks.len() < outcome.stdout.len() {
                let mut text = head;
                text.push_str(&String::from_utf8_lossy(&hunks));
                return Some(Note { text, covers_stderr: false, delta: true, prepend: false });
            }
        }
        if cut {
            let why = if self.delta { "too much changed" } else { "changed lines are turned off" };
            notice(format!("[stdout changed since {ago} s ago; the changed lines are not shown: {why}]"))
        } else {
            None
        }
    }

    /// The note for `outcome`, first given at `entry.at`, naming the files
    /// that hold it; makes `entry.note_file` when no stream was cut.
    fn write_note(&self, outcome: &Outcome, entry: &mut Last) -> Option<Note> {
        let ago = entry.at.elapsed().as_secs();
        let head = format!("[same output as {ago} s ago");
        if outcome.stdout_file.is_some() || outcome.stderr_file.is_some() {
            let mut text = head;
            let mut sep = ';';
            for (name, file) in [("stdout", &outcome.stdout_file), ("stderr", &outcome.stderr_file)] {
                if let Some(file) = file {
                    let path = output::slashed(&file.path);
                    text.push_str(&format!("{sep} {name} in \"{path}\""));
                    sep = ',';
                }
            }
            text.push(']');
            // A stream that was not cut is sent as usual.
            let stdout_kept = outcome.stdout_file.is_some() || outcome.stdout.is_empty();
            if !stdout_kept {
                return None;
            }
            return Some(Note { text, covers_stderr: outcome.stderr_file.is_some(), delta: false, prepend: false });
        }
        let mut all = outcome.stdout.clone();
        if !outcome.stderr.is_empty() {
            if !all.is_empty() && !all.ends_with('\n') {
                all.push('\n');
            }
            all.push_str("[stderr]\n");
            all.push_str(&outcome.stderr);
        }
        if entry.note_file.is_none() {
            entry.note_file = output::keep_text(&self.files, &all).ok();
        }
        let path = output::slashed(entry.note_file.as_ref()?);
        let (lines, bytes) = (all.lines().count(), all.len());
        Some(Note {
            text: format!("{head}: {lines} lines, {bytes} bytes, in \"{path}\"]"),
            covers_stderr: true,
            delta: false,
            prepend: false,
        })
    }
}

/// Whether files `a` and `b` hold the same bytes; sizes first.
fn same_bytes(a: &Path, b: &Path) -> bool {
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).ok();
    if size(a).is_none() || size(a) != size(b) {
        return false;
    }
    match (std::fs::read(a), std::fs::read(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}
