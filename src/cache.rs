//! Answers for read-only commands, kept while the files they name stay as
//! they were.
//!
//! Only a command made of plain words and single-quoted strings, joined by
//! `|`, whose every stage is one of lajush's own read-only built-ins with
//! flags from a short list, and whose every file operand is an existing
//! regular file, is cached: its answer depends on nothing but those files
//! (stdin is empty and nothing is expanded). Anything else runs as usual.
//!
//! An answer is used again only while each file keeps its size, last write
//! time and creation time, checked on every use. An answer is not kept when
//! a file was written within [`FRESH`] of the run (a rewrite inside one
//! clock tick could keep both size and time) or changed while it ran.
//!
//! Identical calls that arrive while one runs wait for it and take its
//! answer; when it keeps none (it failed, was stopped, or its files were
//! fresh), each runs on its own.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use crate::output::Room;
use crate::session::{Outcome, Status};

/// How recently a file may have been written for an answer over it to be kept.
pub const FRESH: Duration = Duration::from_secs(2);

/// Most answers kept.
const ENTRIES: usize = 256;

/// Most answer bytes kept, over all answers.
const BYTES: usize = 8 * 1024 * 1024;

/// How often a waiting call looks at its cancel flag.
const WAIT_POLL: Duration = Duration::from_millis(20);

/// What identifies a file's content without reading it: its size, its
/// times, and the file itself (volume and file index), so a file renamed
/// over it does not pass for it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    changed: Option<SystemTime>,
    created: Option<SystemTime>,
    volume: u64,
    index: u64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let s = crate::ls::win::stat(path, true, false).ok()?;
    if s.is_dir {
        return None;
    }
    Some(Stamp { len: s.size, modified: s.mtime?, changed: s.ctime, created: s.btime, volume: s.dev, index: s.ino })
}

/// A command line, the folder it runs in, and how much of its output a reply shows.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    command: String,
    cwd: PathBuf,
    room: Room,
}

/// Takes a key out of the running list when its run ends, even by a panic.
struct Running<'a> {
    cache: &'a Cache,
    key: Key,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.cache.table().running.retain(|k| *k != self.key);
        self.cache.done.notify_all();
    }
}

struct Entry {
    key: Key,
    files: Vec<(PathBuf, Stamp)>,
    outcome: Outcome,
}

impl Entry {
    fn size(&self) -> usize {
        self.key.command.len() + self.outcome.stdout.len() + self.outcome.stderr.len()
    }
}

#[derive(Default)]
struct Table {
    entries: VecDeque<Entry>,
    running: Vec<Key>,
}

/// Kept answers, and the cacheable commands running now.
pub struct Cache {
    on: bool,
    table: Mutex<Table>,
    done: Condvar,
}

impl Cache {
    /// A cache that keeps answers when `on`.
    pub fn new(on: bool) -> Self {
        Self { on, table: Mutex::new(Table::default()), done: Condvar::new() }
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The answer to a command: a kept one still valid, marked cached, or else `run`'s. A call that waits for an identical one running stops waiting after `wait` and runs on its own.
    /// @param command: the command line. @param cwd: its folder, the server's when `None`. @param room: how much of its output is shown. @param wait: the call's own timeout. @param cancel: set when the call is cancelled. @param run: runs the command.
    pub fn answer(
        &self,
        command: &str,
        cwd: Option<&str>,
        room: Room,
        wait: Duration,
        cancel: &AtomicBool,
        run: impl FnOnce() -> Outcome,
    ) -> Outcome {
        let Some((key, files)) = self.plan(command, cwd, room) else { return run() };
        let start = Instant::now();
        let mut table = self.table();
        let mut waited = false;
        loop {
            if let Some(found) = valid(&mut table, &key) {
                return Outcome { cached: true, elapsed: start.elapsed(), ..found };
            }
            if !table.running.contains(&key) {
                break;
            }
            if cancel.load(Ordering::Acquire) {
                return cancelled(start);
            }
            if start.elapsed() >= wait {
                break;
            }
            waited = true;
            table = self.done.wait_timeout(table, WAIT_POLL).unwrap_or_else(PoisonError::into_inner).0;
        }
        // A call that waited for nothing runs at once, beside the others that did.
        if waited || table.running.contains(&key) {
            drop(table);
            return run();
        }
        table.running.push(key.clone());
        drop(table);
        let running = Running { cache: self, key };

        let before: Option<Vec<Stamp>> = files.iter().map(|f| stamp(f)).collect();
        let outcome = run();
        let after: Option<Vec<Stamp>> = files.iter().map(|f| stamp(f)).collect();
        let now = SystemTime::now();
        let keep = matches!(outcome.status, Status::Done { .. })
            && before.is_some()
            && before == after
            && before.iter().flatten().all(|s| now.duration_since(s.modified).is_ok_and(|age| age >= FRESH));

        let key = running.key.clone();
        let mut table = self.table();
        if keep && let Some(stamps) = before {
            table.entries.retain(|e| e.key != key);
            table.entries.push_back(Entry { key, files: files.into_iter().zip(stamps).collect(), outcome: outcome.clone() });
            let mut bytes: usize = table.entries.iter().map(Entry::size).sum();
            while table.entries.len() > ENTRIES || bytes > BYTES {
                let Some(old) = table.entries.pop_front() else { break };
                bytes -= old.size();
            }
        }
        drop(table);
        // Taken out of the running list, and the waiters woken, here.
        drop(running);
        outcome
    }

    /// Whether a command's answer could be kept now: a read-only command over files that exist, with the cache on.
    /// @param command: the command line. @param cwd: its folder, the server's when `None`.
    pub fn would_keep(&self, command: &str, cwd: Option<&str>) -> bool {
        self.plan(command, cwd, Room::new(1)).is_some()
    }

    /// The key of a command and the files it reads, if it can be cached.
    /// @param command: the command line. @param cwd: its folder, the server's when `None`. @param room: how much of its output is shown.
    fn plan(&self, command: &str, cwd: Option<&str>, room: Room) -> Option<(Key, Vec<PathBuf>)> {
        if !self.on {
            return None;
        }
        // Words first: most commands stop here, before any file system call.
        let mut operands_all = Vec::new();
        for stage in stages(command)? {
            operands_all.extend(operands(&stage)?);
        }
        // With no file to read, running it costs no more than finding it here.
        if operands_all.is_empty() {
            return None;
        }
        let cwd = match cwd {
            Some(dir) => PathBuf::from(dir),
            None => std::env::current_dir().ok()?,
        };
        if !cwd.is_absolute() || !cwd.is_dir() {
            return None;
        }
        let mut files = Vec::new();
        for operand in operands_all {
            let path = brush_core::path_in(&cwd, Path::new(&operand));
            std::fs::metadata(&path).ok().filter(std::fs::Metadata::is_file)?;
            files.push(path);
        }
        Some((Key { command: command.to_owned(), cwd, room }, files))
    }
}

/// The kept answer for `key` while its files are unchanged; drops one that
/// is not.
fn valid(table: &mut Table, key: &Key) -> Option<Outcome> {
    let i = table.entries.iter().position(|e| e.key == *key)?;
    let entry = &table.entries[i];
    // A cut answer names the files holding all of it; those may be gone.
    let kept = [&entry.outcome.stdout_file, &entry.outcome.stderr_file].into_iter().flatten().all(|k| k.path.exists());
    if kept && entry.files.iter().all(|(path, was)| stamp(path).as_ref() == Some(was)) {
        let entry = table.entries.remove(i)?;
        let outcome = entry.outcome.clone();
        table.entries.push_back(entry);
        Some(outcome)
    } else {
        table.entries.remove(i);
        None
    }
}

fn cancelled(start: Instant) -> Outcome {
    Outcome {
        stdout: String::new(),
        stderr: String::new(),
        stdout_file: None,
        stderr_file: None,
        status: Status::Cancelled,
        elapsed: start.elapsed(),
        cached: false,
        made: 0,
    }
}

/// The stages of a pipeline of plain words and single-quoted strings, or
/// `None` for anything else.
fn stages(command: &str) -> Option<Vec<Vec<String>>> {
    let mut stages = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if let Some(w) = word.take() {
                    stages.last_mut()?.push(w);
                }
            }
            '|' => {
                if let Some(w) = word.take() {
                    stages.last_mut()?.push(w);
                }
                if stages.last()?.is_empty() {
                    return None;
                }
                stages.push(Vec::new());
            }
            '\'' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => w.push(c),
                    }
                }
            }
            c if c.is_ascii_alphanumeric() || "._-/:=,+%@^".contains(c) => word.get_or_insert_with(String::new).push(c),
            _ => return None,
        }
    }
    if let Some(w) = word.take() {
        stages.last_mut()?.push(w);
    }
    if stages.iter().any(Vec::is_empty) {
        return None;
    }
    Some(stages)
}

/// What a built-in takes: option letters with no value, option letters
/// that take one, and whether its operands are files.
struct Spec {
    flags: &'static str,
    valued: &'static str,
    files: bool,
}

/// The read-only built-ins that can be cached, and what each takes. Options
/// that write a file, follow one, read the clock or randomness, or name a
/// folder are left out, so a command using them is not cached.
fn spec(name: &str) -> Option<Spec> {
    let (flags, valued, files) = match name {
        "cat" => ("nbsAETvet", "", true),
        "head" => ("qv", "nc", true),
        "tail" => ("qv", "nc", true),
        "wc" => ("lwcmL", "", true),
        "grep" => ("nivclLwxFEhHoqs", "emABC", true),
        "sort" => ("nrufbgVhsdiMc", "kt", true),
        "uniq" => ("cdui", "fsw", true),
        "cut" => ("sn", "dfcb", true),
        "tr" => ("cdst", "", false),
        "seq" => ("w", "sf", false),
        "echo" => ("neE", "", false),
        "rev" => ("", "", true),
        "strings" => ("a", "nt", true),
        "cmp" => ("lsb", "in", true),
        "diff" => ("qsiwbuctaE", "UC", true),
        "column" => ("tx", "sc", true),
        "file" => ("bi", "", true),
        "od" => ("bcdosxv", "AtNj", true),
        "tac" => ("br", "s", true),
        "base64" => ("di", "w", true),
        // `-c` reads the files a list names: not followed, so left out.
        "md5sum" | "sha1sum" | "sha224sum" | "sha256sum" | "sha384sum" | "sha512sum" | "b2sum" | "cksum" => ("btz", "", true),
        "jq" => ("rcSjanCMe", "", true),
        "yq" => ("rcSjanCMey", "", true),
        _ => return None,
    };
    Some(Spec { flags, valued, files })
}

/// The file operands of one stage, or `None` when it cannot be cached.
fn operands(stage: &[String]) -> Option<Vec<String>> {
    let (name, args) = stage.split_first()?;
    if name.contains('=') {
        return None;
    }
    if name == "sed" {
        // Only `sed -n 'N[,M]p' FILE...`.
        let [n, script, files @ ..] = args else { return None };
        let lines: Vec<&str> = script.strip_suffix('p')?.split(',').collect();
        let ok = n == "-n" && lines.len() <= 2 && lines.iter().all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()));
        return ok.then(|| files.to_vec()).filter(|f| f.iter().all(|f| !f.starts_with('-') && !f.starts_with('/')));
    }
    let spec = spec(name)?;
    let mut operands = Vec::new();
    let mut options = true;
    let mut i = 0;
    let mut pattern_given = false;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if options && arg == "--" {
            options = false;
        } else if options && arg.len() > 1 && arg.starts_with('-') && name != "echo" {
            if arg.starts_with("--") {
                return None;
            }
            let letters = &arg[1..];
            // `head -5`, `tail -5`.
            if matches!(name.as_str(), "head" | "tail") && letters.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            for (at, letter) in letters.char_indices() {
                if spec.valued.contains(letter) {
                    pattern_given |= name == "grep" && letter == 'e';
                    if at + 1 == letters.len() {
                        args.get(i)?;
                        i += 1;
                    }
                    break;
                }
                if !spec.flags.contains(letter) {
                    return None;
                }
            }
        } else {
            operands.push(arg.clone());
        }
    }
    if !spec.files {
        return Some(Vec::new());
    }
    if name == "grep" && !pattern_given {
        if operands.is_empty() {
            return None;
        }
        operands.remove(0);
    }
    // jq's (and yq's) first operand is the filter; one reading the clock, the
    // environment or more input is not cached.
    if name == "jq" || name == "yq" {
        if operands.is_empty() {
            return None;
        }
        let filter = operands.remove(0);
        let words = ["now", "env", "$ENV", "input", "$__loc__", "debug", "stderr", "halt"];
        if words.iter().any(|w| filter.contains(w)) {
            return None;
        }
    }
    if name == "uniq" && operands.len() > 1 {
        return None;
    }
    // A rooted path (`/c/dir/f`) names what the shell reads differently.
    if operands.iter().any(|o| o == "-" || o.starts_with('/')) {
        return None;
    }
    Some(operands)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::KeptFile;

    fn files(command: &str) -> Option<Vec<String>> {
        let mut all = Vec::new();
        for stage in stages(command)? {
            all.extend(operands(&stage)?);
        }
        Some(all)
    }

    fn done(text: &str) -> Outcome {
        Outcome {
            stdout: text.into(),
            stderr: String::new(),
            stdout_file: None,
            stderr_file: None,
            status: Status::Done { exit: 0 },
            elapsed: Duration::ZERO,
            cached: false,
            made: text.len() as u64,
        }
    }

    /// A folder holding `f.txt`, written a minute ago.
    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lajush_cache_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "x\n").unwrap();
        let file = std::fs::File::options().write(true).open(dir.join("f.txt")).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(60)).unwrap();
        dir
    }

    #[test]
    fn identical_calls_running_together_share_one_run() {
        let dir = folder("share");
        let cwd = dir.to_str().unwrap();
        let cache = Cache::new(true);
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let no = AtomicBool::new(false);
        let (go, wait_for_go) = std::sync::mpsc::channel::<()>();
        let (cache, runs, no) = (&cache, &runs, &no);
        let wait = Duration::from_secs(30);
        std::thread::scope(|s| {
            let leader = s.spawn(move || {
                cache.answer("cat f.txt", Some(cwd), Room::new(100), wait, no, || {
                    runs.fetch_add(1, Ordering::SeqCst);
                    wait_for_go.recv().unwrap();
                    done("first\n")
                })
            });
            while cache.table().running.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let follower = s.spawn(move || {
                cache.answer("cat f.txt", Some(cwd), Room::new(100), wait, no, || {
                    runs.fetch_add(1, Ordering::SeqCst);
                    done("second\n")
                })
            });
            // Waiting now or arriving later, the follower takes the leader's answer.
            std::thread::sleep(Duration::from_millis(50));
            go.send(()).unwrap();
            let (first, second) = (leader.join().unwrap(), follower.join().unwrap());
            assert_eq!((first.stdout.as_str(), first.cached), ("first\n", false));
            assert_eq!((second.stdout.as_str(), second.cached), ("first\n", true));
        });
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(cache.table().running.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_commands_that_read_files_are_kept() {
        let dir = folder("files");
        let cwd = dir.to_str();
        let cache = Cache::new(true);
        assert!(cache.plan("cat f.txt | sort", cwd, Room::new(100)).is_some());
        for command in ["echo hi", "seq 1 5 | sort", "cat missing.txt"] {
            assert!(cache.plan(command, cwd, Room::new(100)).is_none(), "{command}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answer_naming_a_removed_kept_file_is_not_given() {
        let dir = folder("kept");
        let cwd = dir.to_str();
        let kept = dir.join("kept.txt");
        std::fs::write(&kept, "all of it\n").unwrap();
        let cache = Cache::new(true);
        let no = AtomicBool::new(false);
        let wait = Duration::from_secs(30);
        let cut = || Outcome { stdout_file: Some(KeptFile { path: kept.clone(), whole: true, cut: true }), ..done("cut\n") };
        assert!(!cache.answer("cat f.txt", cwd, Room::new(100), wait, &no, cut).cached);
        assert!(cache.answer("cat f.txt", cwd, Room::new(100), wait, &no, cut).cached);
        std::fs::remove_file(&kept).unwrap();
        assert!(!cache.answer("cat f.txt", cwd, Room::new(100), wait, &no, || done("x\n")).cached);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_that_panics_leaves_nobody_waiting() {
        let dir = folder("panic");
        let cwd = dir.to_str().unwrap();
        let cache = Cache::new(true);
        let no = AtomicBool::new(false);
        let wait = Duration::from_secs(30);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cache.answer("cat f.txt", Some(cwd), Room::new(100), wait, &no, || panic!("run failed"))
        }));
        assert!(panicked.is_err());
        assert!(cache.table().running.is_empty());
        let next = cache.answer("cat f.txt", Some(cwd), Room::new(100), wait, &no, || done("x\n"));
        assert_eq!((next.stdout.as_str(), next.cached), ("x\n", false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_plain_read_only_pipelines_are_planned() {
        let yes: [(&str, &[&str]); 12] = [
            ("cat f", &["f"]),
            ("sort f.txt | uniq -c", &["f.txt"]),
            ("grep -n 'a b' x y", &["x", "y"]),
            ("grep -e a -n x", &["x"]),
            ("head -5 f", &["f"]),
            ("tail -n 1 f", &["f"]),
            ("cut -d, -f1 f | sort -r", &["f"]),
            ("sed -n 2p f", &["f"]),
            ("sed -n '2,5p' f g", &["f", "g"]),
            ("seq 1 5 | tr 1 x", &[]),
            ("echo -n hi", &[]),
            ("wc -l a/b.txt", &["a/b.txt"]),
        ];
        for (command, want) in yes {
            assert_eq!(files(command), Some(want.iter().map(|s| s.to_string()).collect()), "{command}");
        }
        for command in [
            "cat f > g",
            "cat f; cat g",
            "cat $HOME",
            "cat \"f\"",
            "cat f*",
            "cat f && cat g",
            "cat f || cat g",
            "sort -o out f",
            "sort -R f",
            "sort --random-source=f f",
            "tail -f f",
            "grep -r x .",
            "uniq a b",
            "sed -i 2p f",
            "sed -n 2w f",
            "ls",
            "find .",
            "awk 1 f",
            "printf '%(%s)T'",
            "x=1 cat f",
            "cat -",
            "cat f |",
            "| cat f",
            "cat 'f",
            "cat ~/f",
            "findstr x f",
            "cat /c/f",
            "sed -n 2p /c/f",
        ] {
            assert_eq!(files(command), None, "{command}");
        }
    }

    #[test]
    fn the_newer_read_only_commands_are_planned_too() {
        let yes: [(&str, &[&str]); 13] = [
            ("rev f", &["f"]),
            ("strings -n 8 f", &["f"]),
            ("cmp a b", &["a", "b"]),
            ("diff -u a b", &["a", "b"]),
            ("column -t -s , f", &["f"]),
            ("file f", &["f"]),
            ("od -c f", &["f"]),
            ("tac f", &["f"]),
            ("base64 -d f", &["f"]),
            ("sha256sum a b", &["a", "b"]),
            ("md5sum f | cut -c1-8", &["f"]),
            ("jq -r '.a' f.json", &["f.json"]),
            ("yq -y '.a' f.yaml", &["f.yaml"]),
        ];
        for (command, want) in yes {
            assert_eq!(files(command), Some(want.iter().map(|s| s.to_string()).collect()), "{command}");
        }
        for command in
            ["sha256sum -c sums", "md5sum --check sums", "jq now f", "jq -n env", "jq 'input' f", "jq --arg a b . f", "stat f", "xxd f g"]
        {
            assert_eq!(files(command), None, "{command}");
        }
        assert_eq!(files("yq now f"), None, "a filter reading the clock");
    }
}
