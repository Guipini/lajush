//! `patch`: applies unified, context, normal and git diffs to files as GNU patch does, without a terminal to ask at.
//! Files take their place whole; see `docs/file-tools.md`.

use std::fs::Metadata;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

use crate::builtin_io::os_error_text;
use crate::tool::{Io, tool};

mod parse;

use parse::{FilePatch, Format, Hunk, Move, NEW, OLD};

tool!(Patch, "patch", "apply a diff to files", run);

/// The system's words for a place outside the folder.
const OUTSIDE: &str = "Invalid cross-device link";
/// The mode bits that tell a file's type, and a symbolic link's.
const TYPE: u32 = 0o170_000;
const LINK: u32 = 0o120_000;

#[derive(Debug, Default)]
struct Options {
    strip: Option<usize>,
    reverse: bool,
    dry_run: bool,
    /// `-N`: skips what looks applied already; `-f`, `-t`: do not ask.
    forward: bool,
    force: bool,
    batch: bool,
    silent: bool,
    verbose: bool,
    remove_empty: bool,
    /// `-b` and `--no-backup-if-mismatch`.
    backup: bool,
    no_mismatch_backup: bool,
    suffix: Option<String>,
    /// `-l`: runs of blanks match each other.
    blanks: bool,
    binary: bool,
    fuzz: Option<usize>,
    input: Option<String>,
    output: Option<String>,
    rejects: Option<String>,
    /// `--read-only`: `ignore`, `warn` (the default) or `fail`.
    read_only: Option<String>,
    /// `--follow-symlinks`: a link to a file is patched as that file, which takes its place.
    follow: bool,
    dir: Option<String>,
    files: Vec<String>,
}

/// The long names of the short options that take a value, and of the others.
const WITH_VALUE: [(&str, char); 8] = [
    ("read-only", '5'),
    ("strip", 'p'),
    ("fuzz", 'F'),
    ("input", 'i'),
    ("output", 'o'),
    ("reject-file", 'r'),
    ("directory", 'd'),
    ("suffix", 'z'),
];
const PLAIN: [(&str, char); 18] = [
    ("reverse", 'R'),
    ("forward", 'N'),
    ("force", 'f'),
    ("batch", 't'),
    ("silent", 's'),
    ("quiet", 's'),
    ("verbose", '6'),
    ("remove-empty-files", 'E'),
    ("backup", 'b'),
    ("ignore-whitespace", 'l'),
    ("unified", 'u'),
    ("context", 'c'),
    ("normal", 'n'),
    ("dry-run", '1'),
    ("binary", '2'),
    ("no-backup-if-mismatch", '3'),
    ("backup-if-mismatch", '4'),
    ("follow-symlinks", '7'),
];

/// Reads the command line; an error is the message GNU gives.
/// @param args: the arguments.
fn parse_args(args: &[&str]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut rest = args.iter().copied();
    while let Some(a) = rest.next() {
        if a == "--" {
            o.files.extend(rest.by_ref().map(str::to_owned));
        } else if let Some(long) = a.strip_prefix("--") {
            let (name, value) = long.split_once('=').map_or((long, None), |(n, v)| (n, Some(v)));
            if let Some((_, c)) = WITH_VALUE.iter().find(|(n, _)| *n == name) {
                let value = value.or_else(|| rest.next()).ok_or_else(|| format!("option '--{name}' requires an argument"))?;
                o.set(*c, value)?;
            } else {
                let (_, c) = PLAIN.iter().find(|(n, _)| *n == name).ok_or_else(|| format!("unrecognized option '--{name}'"))?;
                o.switch(*c);
            }
        } else if a.len() > 1 && a.starts_with('-') {
            for (at, c) in a.char_indices().skip(1) {
                if WITH_VALUE.iter().any(|(_, v)| *v == c) {
                    let inline = &a[at + 1..];
                    let value = if inline.is_empty() { rest.next() } else { Some(inline) };
                    o.set(c, value.ok_or_else(|| format!("option requires an argument -- '{c}'"))?)?;
                    break;
                }
                if c.is_ascii_digit() || !PLAIN.iter().any(|(_, v)| *v == c) {
                    return Err(format!("invalid option -- '{c}'"));
                }
                o.switch(c);
            }
        } else {
            o.files.push(a.to_owned());
        }
    }
    if let Some(extra) = o.files.get(2) {
        return Err(format!("{extra}: extra operand"));
    }
    Ok(o)
}

impl Options {
    /// Sets an option that takes a value.
    /// @param c: its letter. @param value: the value.
    fn set(&mut self, c: char, value: &str) -> Result<(), String> {
        // @param what: what the number is.
        let count = |what: &str| value.parse().map_err(|_| format!("**** {what} {value} is not a number"));
        match c {
            'p' => self.strip = Some(count("strip count")?),
            'F' => self.fuzz = Some(count("fuzz factor")?),
            'i' => self.input = Some(value.to_owned()),
            'o' => self.output = Some(value.to_owned()),
            'r' => self.rejects = Some(value.to_owned()),
            'z' => self.suffix = Some(value.to_owned()),
            '5' if ["ignore", "warn", "fail"].contains(&value) => self.read_only = Some(value.to_owned()),
            '5' => return Err(format!("invalid argument '{value}' for '--read-only'")),
            _ => self.dir = Some(value.to_owned()),
        }
        Ok(())
    }

    /// Sets an option without a value; `-u`, `-c` and `-n` change nothing.
    /// @param c: its letter.
    fn switch(&mut self, c: char) {
        match c {
            'R' => self.reverse = true,
            'N' => self.forward = true,
            'f' => self.force = true,
            't' => self.batch = true,
            's' => (self.silent, self.verbose) = (true, false),
            '6' => (self.silent, self.verbose) = (false, true),
            'E' => self.remove_empty = true,
            'b' => self.backup = true,
            'l' => self.blanks = true,
            '1' => self.dry_run = true,
            '2' => self.binary = true,
            '3' => self.no_mismatch_backup = true,
            '4' => self.no_mismatch_backup = false,
            '7' => self.follow = true,
            _ => {}
        }
    }
}

/// Trouble that ends the run, in the words after `patch: **** `.
struct Fatal(String);

/// What becomes of a file.
enum What {
    Write(Vec<u8>),
    Remove,
    /// No hunk fitted: only its old version is kept.
    Keep,
}

/// A file to be written or removed once its patch is done.
struct Output {
    name: String,
    what: What,
    /// The file it was, whose mode and owner it keeps.
    like: Option<Metadata>,
    /// The mode a git diff gives it.
    #[cfg(unix)]
    mode: Option<u32>,
    link: bool,
    backup: bool,
}

/// The hunks that found no place, each with how far lines had moved.
type Failed = Vec<(usize, isize)>;

/// The state of a run.
struct Run<'a, 'b> {
    io: &'a mut Io<'b>,
    o: &'a Options,
    /// Files a git diff changes, written when it ends or one is needed.
    pending: Vec<Output>,
    /// What `-o` collects.
    collected: Vec<u8>,
    /// The files removed, with what `--verbose` says of each at the end.
    removed: Vec<(String, String)>,
    /// The files this run made: they have no old version to keep, and rejects of a later patch go after those there.
    made: Vec<PathBuf>,
    /// Whether the file of `-r` was begun.
    rejected: bool,
    status: u8,
}

/// `name` for a message, quoted when a shell would need it so.
/// @param name: a file name.
fn shown(name: &str) -> String {
    crate::ls::quotef(&brush_core::rawbytes::encode(name))
}

/// Splits into lines that keep their ends.
/// @param data: a file's content.
fn split(data: &[u8]) -> Vec<&[u8]> {
    data.split_inclusive(|&b| b == b'\n').collect()
}

/// Runs `patch`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    if io.leave_to_system() {
        return 2;
    }
    let o = match parse_args(args) {
        Ok(o) => o,
        Err(message) => {
            io.complain("patch", &message);
            if !message.starts_with("****") {
                let _ = writeln!(io.err, "patch: Try 'patch --help' for more information.");
            }
            return 2;
        }
    };
    let mut run =
        Run { io, o: &o, pending: Vec::new(), collected: Vec::new(), removed: Vec::new(), made: Vec::new(), rejected: false, status: 0 };
    let done = run.all();
    let status = run.status;
    let _ = run.io.out.flush();
    if let Err(Fatal(message)) = done {
        let _ = writeln!(run.io.err, "patch: **** {message}");
        let _ = run.settle();
        return 2;
    }
    status
}

impl Run<'_, '_> {
    /// `name` as a path, below the folder `-d` names.
    /// @param name: a file name.
    fn path(&self, name: &str) -> PathBuf {
        match &self.o.dir {
            Some(dir) => self.io.path(dir).join(name),
            None => self.io.path(name),
        }
    }

    /// Whether a name leads out of the folder through a symbolic link, as only the file on the command line may.
    /// @param name: a file name.
    fn leads_out(&self, name: &str) -> bool {
        self.o.files.is_empty() && self.is_outside(name)
    }

    /// Whether a name leads out of the folder through a symbolic link.
    /// @param name: a file name.
    fn is_outside(&self, name: &str) -> bool {
        let Ok(root) = std::fs::canonicalize(self.path(".")) else { return true };
        let mut at = root.clone();
        for folder in Path::new(name).parent().into_iter().flat_map(Path::components) {
            at.push(folder);
            match std::fs::symlink_metadata(&at) {
                Ok(meta) if meta.is_symlink() => match std::fs::canonicalize(&at) {
                    Ok(to) if to.starts_with(&root) => at = to,
                    _ => return true,
                },
                Ok(_) => {}
                Err(_) => return false,
            }
        }
        false
    }

    /// What is known of a file: of the link itself where one stands, unless `--follow-symlinks` is given.
    /// @param name: a file name.
    fn look(&self, name: &str) -> Option<Metadata> {
        let path = self.path(name);
        if self.o.follow { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) }.ok()
    }

    /// Says `text`; on standard error when the patched file goes to standard output.
    /// @param text: what to say.
    fn say(&mut self, text: &str) {
        self.say_bytes(text.as_bytes());
    }

    /// As [`Run::say`], for text that may not be UTF-8.
    /// @param text: what to say.
    fn say_bytes(&mut self, text: &[u8]) {
        let _ = if self.o.output.as_deref() == Some("-") { self.io.err.write_all(text) } else { self.io.out.write_all(text) };
    }

    /// Says what stands before a patch's hunks when `--verbose` is given.
    /// @param p: the patch.
    fn explain_lead(&mut self, p: &FilePatch) {
        if self.o.verbose && !p.lead.is_empty() {
            self.say_bytes(&p.lead_text());
        }
    }

    /// Says `text` unless `-s` is given.
    /// @param text: what to say.
    fn tell(&mut self, text: &str) {
        if !self.o.silent {
            self.say(text);
        }
    }

    /// Says `text` when `--verbose` is given.
    /// @param text: what to say.
    fn explain(&mut self, text: &str) {
        if self.o.verbose {
            self.say(text);
        }
    }

    /// Reads the patch and applies it.
    fn all(&mut self) -> Result<(), Fatal> {
        if let Some(dir) = &self.o.dir
            && let Err(e) = std::fs::read_dir(self.io.path(dir))
        {
            return Err(Fatal(format!("Can't change to directory {dir} : {}", os_error_text(&e))));
        }
        let out = self.open_output()?;
        let from = self.o.input.as_ref().or(self.o.files.get(1)).filter(|name| *name != "-").cloned();
        let mut data = Vec::new();
        match &from {
            Some(name) => {
                let read = std::fs::File::open(self.path(name)).and_then(|mut f| f.read_to_end(&mut data));
                read.map_err(|e| Fatal(format!("Can't open patch file {name} : {}", os_error_text(&e))))?;
            }
            None => {
                self.io.stdin().read_to_end(&mut data).map_err(|e| Fatal(format!("Can't read the patch : {}", os_error_text(&e))))?;
            }
        }
        let mut input = parse::Input::new(&data);
        let mut any = false;
        loop {
            let ended = input.ended();
            if !ended || !any {
                self.explain("Hmm...");
            }
            let Some(patch) = input.next_patch() else {
                self.explain(match (any, ended) {
                    (false, _) => "  I can't seem to find a patch in there anywhere.\n",
                    (true, false) => "  Ignoring the trailing garbage.\ndone\n",
                    (true, true) => "done\n",
                });
                break;
            };
            self.file(patch, !any)?;
            any = true;
        }
        if !any && !data.is_empty() {
            return Err(Fatal("Only garbage was found in the patch input.".into()));
        }
        if !any && self.o.output.is_some() && !self.o.files.is_empty() {
            self.file(FilePatch::default(), true)?;
        }
        self.settle()?;
        let removed: String = std::mem::take(&mut self.removed).into_iter().map(|(_, said)| said).collect();
        self.explain(&removed);
        let written = match (out, &self.o.output) {
            (Some(mut file), _) => file.set_len(0).and_then(|()| file.write_all(&self.collected)),
            (None, Some(_)) => self.io.out.write_all(&self.collected),
            (None, None) => Ok(()),
        };
        written.map_err(|e| Fatal(format!("write error : {}", os_error_text(&e))))
    }

    /// Opens the file of `-o`, before the patch is read: nothing in a patch may choose where it leads.
    /// What it holds stays until there is something to write.
    fn open_output(&self) -> Result<Option<std::fs::File>, Fatal> {
        let Some(name) = self.o.output.as_ref().filter(|name| *name != "-") else { return Ok(None) };
        let file = if self.is_outside(name) {
            Err(io::Error::other(OUTSIDE))
        } else {
            let path = self.path(name);
            std::fs::File::options().write(true).create(true).truncate(false).open(&path).map_err(|e| folder_named(&path, e))
        };
        file.map(Some).map_err(|e| Fatal(format!("Can't create file {} : {}", shown(name), os_error_text(&e))))
    }

    /// Whether to turn the patch around, as GNU asks when it looks applied;
    /// `None` leaves the patch out. @param question: what was seen.
    fn turn(&mut self, question: &str) -> Option<bool> {
        let o = self.o;
        if o.forward || !(o.force && o.silent) {
            self.say(question);
        }
        if o.forward {
            self.say("  Skipping patch.\n");
            None
        } else if o.force {
            self.tell("  Applying it anyway.\n");
            Some(false)
        } else if o.batch {
            self.say(if o.reverse { "  Ignoring -R.\n" } else { "  Assuming -R.\n" });
            Some(true)
        } else {
            self.say(if o.reverse { "  Ignore -R? [n] \n" } else { "  Assume -R? [n] \n" });
            self.say("Apply anyway? [n] \n");
            self.tell("Skipping patch.\n");
            None
        }
    }

    /// Whether a patch that makes or removes a file looks turned around, by the file being there; `None` leaves the patch out.
    /// @param p: the patch, turned around when asked. @param name: the file. @param size: its size, if it exists.
    fn makes_sense(&mut self, p: &mut FilePatch, name: &str, size: Option<u64>) -> Option<bool> {
        let (missing, empty) = (size.is_none(), size.unwrap_or(0) == 0);
        let side = usize::from(empty);
        if empty && p.missing[usize::from(missing)] == 1 && p.missing[usize::from(!missing)] == 2 {
            return Some(false);
        }
        if u8::from(!empty) >= p.missing[side] {
            return Some(false);
        }
        let (does, is) = match (missing, empty) {
            (true, _) => ("delete", "does not exist"),
            (_, true) => ("empty out", "is already empty"),
            _ => ("create", "already exists"),
        };
        let when = if self.o.reverse { ", when reversed," } else { "" };
        if self.turn(&format!("The next patch{when} would {does} the file {},\nwhich {is}!", shown(name)))? {
            p.swap();
        }
        Some(true)
    }

    /// The file a patch is for: its name and what is there; `Err` leaves it out.
    /// @param p: the patch.
    fn target(&mut self, p: &mut FilePatch) -> Result<Option<(String, Option<Metadata>)>, ()> {
        if let Some(name) = self.o.files.first() {
            let meta = self.look(name);
            self.makes_sense(p, name, meta.as_ref().map(Metadata::len)).ok_or(())?;
            return Ok(Some((name.clone(), meta)));
        }
        let mut names: [Option<String>; 3] = [OLD, NEW, 2].map(|side| p.name(side, self.o.strip));
        if names[OLD].is_some() || names[NEW].is_some() {
            names[2] = None;
        }
        let mut refused = Vec::new();
        for name in &mut names {
            if let Some(bad) = name.take_if(|n| !parse::is_safe(n))
                && !refused.contains(&bad)
            {
                self.say(&format!("Ignoring potentially dangerous file name {}\n", shown(&bad)));
                refused.push(bad);
            }
        }
        let there = names.each_ref().map(|n| n.as_ref().filter(|n| !self.leads_out(n)).and_then(|n| self.look(n)));
        let mut best = parse::best(&names, p.turned, |i| there[i].is_some());
        let last = names.iter().rposition(Option::is_some);
        if let Some(i) = best.or(last)
            && let Some(name) = names[i].clone()
        {
            let meta = best.and_then(|i| there[i].as_ref());
            if meta.is_none_or(|m| m.is_symlink() == p.is_link()) && self.makes_sense(p, &name, meta.map(Metadata::len)).ok_or(())? {
                best = best.or(last);
            }
        }
        if best.is_none() && p.missing[OLD] > 0 {
            let folders = names.each_ref().map(|n| {
                n.as_ref().map(|n| {
                    Path::new(n).ancestors().skip(1).filter(|a| *a != Path::new("") && !self.path(&a.to_string_lossy()).is_dir()).count()
                })
            });
            let fewest = folders.iter().flatten().min().copied();
            best = parse::best(&names, p.turned, |i| names[i].is_some() && folders[i] == fewest);
        }
        if p.moves != Move::None && !(best.is_some_and(|i| i < 2) && names[OLD].is_some() && names[NEW].is_some()) {
            let what = if p.moves == Move::Rename { "rename" } else { "copy" };
            self.say(&format!("Cannot {what} file without two valid file names\n"));
            return Err(());
        }
        let [a, b, c] = there;
        Ok(best.and_then(|i| Some((names[i].take()?, [a, b, c].into_iter().nth(i)?))))
    }

    /// Says that no file was found, with the text around the patch.
    /// @param p: the patch.
    fn not_found(&mut self, p: &FilePatch) {
        let which = if self.o.strip.is_some() { "used the wrong" } else { "should have used the" };
        self.tell(&format!("can't find file to patch at input line {}\nPerhaps you {which} -p or --strip option?\n", p.line));
        if !p.lead.is_empty() && !(self.o.silent && (self.o.force || self.o.batch)) {
            self.say_bytes(&p.lead_text());
        }
        if self.o.force || self.o.batch {
            self.tell("No file to patch.  Skipping patch.\n");
        } else {
            self.say("File to patch: \nSkip this patch? [y] \n");
            self.tell("Skipping patch.\n");
        }
    }

    /// Applies the patch of one file.
    /// @param p: the patch. @param first: whether it is the first one.
    fn file(&mut self, mut p: FilePatch, first: bool) -> Result<(), Fatal> {
        if self.o.reverse {
            p.swap();
        }
        // @param p: a waiting change. @param name: the file it may be about.
        let of_pending = |p: &FilePatch, name: &str| (0..2).any(|side| p.name(side, self.o.strip).as_deref() == Some(name));
        // @param p: a waiting change. @param name: a file that may be below it.
        let below = |p: &FilePatch, name: &str| {
            (0..2).any(|side| p.name(side, self.o.strip).is_some_and(|n| Path::new(&n).starts_with(name) && n != name))
        };
        // @param p: a file's changes.
        let new_side = |p: &FilePatch| p.name(NEW, self.o.strip);
        if !p.git
            || self.pending.iter().any(|w| {
                (p.moves == Move::None && of_pending(&p, &w.name))
                    || below(&p, &w.name)
                    || new_side(&p).as_ref() == Some(&w.name) && matches!(w.what, What::Write(_))
            })
        {
            self.settle()?;
        }
        let hunks = p.hunks.len();
        let starts: Vec<isize> = p.hunks.iter().map(|h| h.first(OLD)).collect();
        // @param run: this run. @param p: the patch. @param to: the file, unless there is none to name the rejects after.
        let ignored = |run: &mut Self, p: &FilePatch, to: Option<&str>| {
            run.status = 1;
            for (n, line) in starts.iter().enumerate() {
                run.explain(&format!("Hunk #{} ignored at {line}.\n", n + 1));
            }
            run.reject(p, &(0..hunks).map(|i| (i, 0)).collect::<Vec<_>>(), to, "ignored")
        };
        let Ok(found) = self.target(&mut p) else {
            return ignored(self, &p, None);
        };
        let format = match p.format {
            _ if p.binary => "a git binary diff",
            Format::Unified => "a unified diff",
            Format::Context => "a new-style context diff",
            Format::Normal => "a normal diff",
        };
        if p.line > 0 {
            self.explain(&format!("  {}ooks like {format} to me...\n", if first { "L" } else { "The next patch l" }));
        }
        if p.binary {
            self.explain_lead(&p);
            let name = p.name(NEW, self.o.strip).or_else(|| p.name(OLD, self.o.strip)).unwrap_or_default();
            self.say(&format!("File {}: git binary diffs are not supported.\n", shown(&name)));
            self.status = 1;
            return Ok(());
        }
        // @param found: the file and its metadata. @returns whether its first line ends in CR LF.
        let has_crs = |found: &(String, Option<Metadata>)| {
            let mut line = Vec::new();
            let file = found.1.as_ref().filter(|m| m.is_file()).and_then(|_| std::fs::File::open(self.path(&found.0)).ok());
            file.is_some_and(|f| io::BufReader::new(f).read_until(b'\n', &mut line).is_ok()) && line.ends_with(b"\r\n")
        };
        if p.crs && !self.o.binary && !found.as_ref().is_some_and(has_crs) {
            self.tell("(Stripping trailing CRs from patch; use --binary to disable.)\n");
            p.strip_crs();
        }
        if found.is_some() {
            self.explain_lead(&p);
        }
        let Some((from, meta)) = found else {
            self.not_found(&p);
            return ignored(self, &p, None);
        };
        let moved = if p.moves == Move::None { None } else { p.name(NEW, self.o.strip) };
        let to = self.o.output.clone().or(moved).unwrap_or_else(|| from.clone());
        if self.o.output.is_none() && self.leads_out(&to) {
            self.say(&format!("Invalid file name {} -- skipping patch\n", shown(&to)));
            for (n, line) in starts.iter().enumerate() {
                self.explain(&format!("Hunk #{} ignored at {line}.\n", n + 1));
            }
            self.status = 1;
            return Ok(());
        }
        let link = p.is_link();
        if meta.as_ref().is_some_and(|m| if link { !m.is_symlink() } else { !m.is_file() }) {
            let kind = if link { "symbolic link" } else { "regular file" };
            self.say(&format!("File {} is not a {kind} -- refusing to patch\n", shown(&from)));
            return ignored(self, &p, Some(&to));
        }
        let how_read_only = self.o.read_only.as_deref().unwrap_or("warn");
        if how_read_only != "ignore" && meta.as_ref().is_some_and(|m| !m.is_symlink()) && !crate::system::may_write(&self.path(&from)) {
            let refused = how_read_only == "fail";
            let what = if refused { "refusing to patch" } else { "trying to patch anyway" };
            self.say(&format!("File {} is read-only; {what}\n", shown(&from)));
            if refused {
                return ignored(self, &p, Some(&to));
            }
        }
        let data = match &meta {
            None => Vec::new(),
            Some(_) if link => {
                let read = std::fs::read_link(self.path(&from)).map(|to| to.to_string_lossy().replace('\\', "/").into_bytes());
                read.map_err(|e| Fatal(format!("Can't read symbolic link {} : {}", shown(&from), os_error_text(&e))))?
            }
            Some(_) => {
                std::fs::read(self.path(&from)).map_err(|e| Fatal(format!("Can't open file {} : {}", shown(&from), os_error_text(&e))))?
            }
        };
        let kind = if link { "symbolic link" } else { "file" };
        let how = match p.moves {
            Move::Copy => "copied",
            Move::Rename => "renamed",
            Move::None => "read",
        };
        let same = if p.moves == Move::Rename && from == to {
            format!(" (already {how} from {})", shown(&p.name(OLD, self.o.strip).unwrap_or_default()))
        } else {
            String::new()
        };
        let also = if from == to { same } else { format!(" ({how} from {})", shown(&from)) };
        self.tell(&format!("{} {kind} {}{also}\n", if self.o.dry_run { "checking" } else { "patching" }, shown(&to)));
        let lines = split(&data);
        let mut work = Work { lines: &lines, blanks: self.o.blanks, out: Vec::new(), copied: 0, shift: 0, grown: 0 };
        let Some((failed, mismatch)) = self.hunks(&mut work, &mut p, data.len())? else {
            return ignored(self, &p, Some(&to));
        };
        let result = work.finish();
        let backup = self.o.backup || (!self.o.no_mismatch_backup && (mismatch || !failed.is_empty()));
        let waiting = self.pending.len();
        self.keep(&p, &from, &to, meta, result, failed.len() < hunks, backup)?;
        if !p.git {
            self.settle()?;
        } else if p.missing[OLD] == 2 {
            let new = self.pending.split_off(waiting);
            self.write_out(new)?;
        }
        if !failed.is_empty() {
            self.status = 1;
            self.reject(&p, &failed, Some(&to), "FAILED")?;
        }
        Ok(())
    }

    /// Applies the hunks. @returns the failed ones with how far lines had moved, and whether any had; `None` leaves the patch out.
    /// @param work: the file. @param p: its patch. @param size: the file's size.
    fn hunks(&mut self, work: &mut Work, p: &mut FilePatch, size: usize) -> Result<Option<(Failed, bool)>, Fatal> {
        let (mut failed, mut mismatch) = (Vec::new(), false);
        for n in 0..p.hunks.len() {
            let context = p.hunks[n].context();
            let most = self.o.fuzz.unwrap_or(2).min(context.0.max(context.1));
            let mut fuzz = 0;
            let found = loop {
                let found = work.locate(&p.hunks[n], fuzz);
                mismatch |= found.is_none() || fuzz > 0 || work.shift != 0;
                if found.is_none() && n == 0 && !self.o.force {
                    let mut turned = p.hunks[0].clone();
                    turned.swap();
                    let shift = work.shift;
                    if work.locate(&turned, fuzz).is_some() {
                        let which = if self.o.reverse { "Unreversed" } else { "Reversed (or previously applied)" };
                        if self.turn(&format!("{which} patch detected!")).is_none() {
                            return Ok(None);
                        }
                        p.swap();
                        break work.locate(&p.hunks[0], fuzz);
                    }
                    work.shift = shift;
                }
                if found.is_some() || fuzz >= most {
                    break found;
                }
                fuzz += 1;
            };
            let hunk = &p.hunks[n];
            let line = found.unwrap_or(hunk.first(OLD)) + work.grown;
            let makes = found == Some(1) && p.missing[OLD] == 2 && size > 0;
            let applied = match found {
                Some(at) if !makes => {
                    let applied = work.apply(hunk, at);
                    if !applied {
                        self.say("misordered hunks! output would be garbled\n");
                    }
                    applied
                }
                _ => false,
            };
            if !applied {
                let ends = if work.other_ends(hunk) { " (different line endings)" } else { "" };
                failed.push((n, work.grown));
                self.tell(&format!("Hunk #{} FAILED at {line}{ends}.\n", n + 1));
                continue;
            }
            if fuzz > 0 || work.shift != 0 || self.o.verbose {
                let fuzz = if fuzz > 0 { format!(" with fuzz {fuzz}") } else { String::new() };
                let s = if work.shift == 1 { "" } else { "s" };
                let offset = if work.shift != 0 { format!(" (offset {} line{s})", work.shift) } else { String::new() };
                self.tell(&format!("Hunk #{} succeeded at {line}{fuzz}{offset}.\n", n + 1));
            }
        }
        match &p.fault {
            Some(fault) => Err(Fatal(fault.clone())),
            None => Ok(Some((failed, mismatch))),
        }
    }

    /// Keeps the result, to be written now or with the rest of a git diff.
    /// @param p: the patch. @param from: the file read. @param to: the file to write. @param meta: what `from` was. @param data: the result. @param changed: whether a hunk applied. @param backup: whether to keep the old file.
    #[expect(clippy::too_many_arguments, reason = "what a patched file was, what it becomes and what is kept of it")]
    fn keep(
        &mut self,
        p: &FilePatch,
        from: &str,
        to: &str,
        meta: Option<Metadata>,
        data: Vec<u8>,
        changed: bool,
        backup: bool,
    ) -> Result<(), Fatal> {
        if self.o.output.is_some() {
            self.collected.extend_from_slice(&data);
            return Ok(());
        }
        let link = p.is_link();
        let remove = p.missing[NEW] == 2;
        let mode = p.modes[NEW].filter(|m| p.modes[OLD] != Some(*m)).map(|m| m & 0o777);
        let mut output = Output {
            name: to.to_owned(),
            what: What::Remove,
            like: meta,
            #[cfg(unix)]
            mode,
            link,
            backup,
        };
        if data.is_empty() && (self.o.remove_empty || remove || link) {
            if !self.o.dry_run {
                self.pending.push(output);
            }
            return Ok(());
        }
        if remove {
            self.status = 1;
            self.tell(&format!("Not deleting file {} as content differs from patch\n", shown(to)));
        }
        if self.o.dry_run {
            return Ok(());
        }
        if changed || mode.is_some() || (p.moves != Move::None && from != to) {
            output.what = What::Write(data);
            self.pending.push(output);
            if p.moves == Move::Rename && from != to {
                self.pending.push(Output {
                    name: from.to_owned(),
                    what: What::Remove,
                    like: None,
                    #[cfg(unix)]
                    mode: None,
                    link,
                    backup,
                });
            }
        } else if backup {
            output.what = What::Keep;
            self.pending.push(output);
        }
        Ok(())
    }

    /// Where the old version of a file is kept.
    /// @param name: the file.
    fn backup_name(&self, name: &str) -> String {
        format!("{name}{}", self.o.suffix.as_deref().unwrap_or(".orig"))
    }

    /// Writes and removes the files that wait for it. What is removed goes
    /// first, unless another file of the same name was written since.
    fn settle(&mut self) -> Result<(), Fatal> {
        let pending = std::mem::take(&mut self.pending);
        self.write_out(pending)
    }

    /// Writes and removes files.
    /// @param pending: the files.
    fn write_out(&mut self, pending: Vec<Output>) -> Result<(), Fatal> {
        let written: Vec<String> = pending.iter().filter(|w| matches!(w.what, What::Write(_))).map(|w| w.name.clone()).collect();
        for w in pending {
            if matches!(w.what, What::Remove) && written.contains(&w.name) {
                continue;
            }
            self.place(&w).map_err(|(what, e)| Fatal(format!("Can't {what} : {}", os_error_text(&e))))?;
        }
        Ok(())
    }

    /// A file's place whatever links lead to its folder, to know it again.
    /// @param name: the file.
    fn place_of(&self, name: &str) -> PathBuf {
        let path = self.path(name);
        let folder = path.parent().and_then(|p| std::fs::canonicalize(p).ok());
        folder.zip(path.file_name()).map_or_else(|| path.clone(), |(folder, file)| folder.join(file))
    }

    /// Keeps a file's old version, unless this run made the file and changes it again.
    /// @param w: the file. @param there: whether it exists.
    fn back_up(&self, w: &Output, there: bool) -> Result<(), (String, io::Error)> {
        if !w.backup || !matches!(w.what, What::Remove) && self.made.contains(&self.place_of(&w.name)) {
            return Ok(());
        }
        let (path, kept) = (self.path(&w.name), self.backup_name(&w.name));
        // @param e: what went wrong.
        let trouble = |e: io::Error| (format!("create file {}", shown(&kept)), e);
        let to = self.path(&kept);
        if !there {
            return replace(&to, b"").map_err(trouble);
        }
        if matches!(w.what, What::Keep) {
            let data = std::fs::read(&path).map_err(|e| (format!("open file {}", shown(&w.name)), e))?;
            let rights = std::fs::metadata(&path).map(|m| m.permissions());
            return own(&to, false)
                .and_then(|mut file| file.write_all(&data))
                .and_then(|()| std::fs::set_permissions(&to, rights?))
                .map_err(trouble);
        }
        put(&path, &to).map_err(|e| (format!("rename file {} to {}", shown(&w.name), shown(&kept)), e))
    }

    /// Puts one file in its place, or removes it with the folders it leaves
    /// empty; an error says what could not be done. @param w: the file.
    fn place(&mut self, w: &Output) -> Result<(), (String, io::Error)> {
        // @param e: what went wrong.
        let trouble = |e: io::Error| {
            let what = if matches!(w.what, What::Remove) { "remove" } else { "create" };
            (format!("{what} file {}", shown(&w.name)), e)
        };
        if self.leads_out(&w.name) {
            return Err(trouble(io::Error::other(OUTSIDE)));
        }
        let path = self.path(&w.name);
        let there = std::fs::symlink_metadata(&path).is_ok();
        let data = match &w.what {
            What::Write(data) => data,
            What::Keep => return self.back_up(w, there),
            What::Remove => {
                let mut said = format!("Removing file {}\n", shown(&w.name));
                self.back_up(w, there)?;
                if w.backup {
                    self.made.push(self.place_of(&w.name));
                }
                if std::fs::symlink_metadata(&path).is_ok() {
                    std::fs::remove_file(&path).map_err(trouble)?;
                }
                for folder in Path::new(&w.name).ancestors().skip(1).filter(|a| *a != Path::new("")).map(Path::to_string_lossy) {
                    if std::fs::remove_dir(self.path(&folder)).is_err() {
                        break;
                    }
                    said.push_str(&format!("Removed empty directory {}\n", shown(&folder)));
                }
                self.removed.push((w.name.clone(), said));
                return Ok(());
            }
        };
        path.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(trouble)?;
        let part = part_of(&path);
        let made = if w.link {
            crate::tar::symlink(&String::from_utf8_lossy(data), &part)
        } else {
            std::fs::File::create_new(&part).and_then(|mut file| file.write_all(data)).and_then(|()| set_rights(&part, w))
        };
        let placed = made.map_err(trouble).and_then(|()| self.back_up(w, there)).and_then(|()| put(&part, &path).map_err(trouble));
        if placed.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        self.made.push(self.place_of(&w.name));
        self.removed.retain(|(name, _)| *name != w.name);
        placed
    }

    /// Says how many hunks were not applied, and saves them.
    /// @param p: the patch. @param which: the hunks, with how far lines had moved. @param to: the patched file. @param word: what became of them.
    fn reject(&mut self, p: &FilePatch, which: &[(usize, isize)], to: Option<&str>, word: &str) -> Result<(), Fatal> {
        if which.is_empty() {
            return Ok(());
        }
        let name = to.filter(|_| !self.o.dry_run).map(|to| self.o.rejects.clone().unwrap_or_else(|| format!("{to}.rej")));
        let name = name.filter(|name| name != "-");
        let saving = name.as_ref().map_or_else(String::new, |name| format!(" -- saving rejects to file {}", shown(name)));
        let s = if p.hunks.len() == 1 { "" } else { "s" };
        self.say(&format!("{} out of {} hunk{s} {word}{saving}\n", which.len(), p.hunks.len()));
        let Some(name) = name else { return Ok(()) };
        let (old, new) = if p.format == Format::Unified { ("---", "+++") } else { ("***", "---") };
        let mut text = Vec::new();
        for (mark, side) in [(old, OLD), (new, NEW)] {
            let name = p.name(side, self.o.strip).unwrap_or_else(|| "/dev/null".to_owned());
            let stamp = if p.stamps[side].is_empty() { String::new() } else { format!("\t{}", p.stamps[side]) };
            text.extend_from_slice(format!("{mark} {name}{stamp}\n").as_bytes());
        }
        for (n, moved) in which {
            p.hunks[*n].write(p.format, *moved, &mut text);
        }
        let (path, place) = (self.path(&name), self.place_of(&name));
        let (made, named) = (self.made.contains(&place), self.o.rejects.is_some());
        let saved = if self.leads_out(&name) {
            Err(io::Error::other(OUTSIDE))
        } else if named {
            own(&path, std::mem::replace(&mut self.rejected, true)).and_then(|mut file| file.write_all(&text))
        } else if made {
            own(&path, true).and_then(|mut file| file.write_all(&text))
        } else {
            self.made.push(place);
            replace(&path, &text)
        };
        let what = if made && !named { "reopen" } else { "create" };
        saved.map_err(|e| Fatal(format!("Can't {what} file {} : {}", shown(&name), os_error_text(&e))))
    }
}

/// The name a file is written under before it takes its place.
/// @param path: its place.
fn part_of(path: &Path) -> PathBuf {
    let mut part = path.as_os_str().to_owned();
    part.push(format!(".{}.part", std::process::id()));
    PathBuf::from(part)
}

/// Moves a file over another, a link or a read-only one too.
/// @param from: the file. @param to: its new place.
fn put(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    if let Ok(old) = std::fs::metadata(to)
        && old.permissions().readonly()
    {
        let mut rights = old.permissions();
        #[expect(clippy::permissions_set_readonly_false, reason = "a read-only file is replaced too")]
        rights.set_readonly(false);
        std::fs::set_permissions(to, rights)?;
    }
    std::fs::rename(from, to)
}

/// Says that a folder is in the way where Windows only says that access is denied.
/// @param path: what could not be written. @param e: the system's answer.
fn folder_named(path: &Path, e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::PermissionDenied && path.is_dir() { io::Error::other("Is a directory") } else { e }
}

/// Writes a new file in place of what stands there, in folders made for it.
/// @param path: the file. @param data: its content.
fn replace(path: &Path, data: &[u8]) -> io::Result<()> {
    path.parent().map_or(Ok(()), std::fs::create_dir_all)?;
    let part = part_of(path);
    let done = std::fs::File::create_new(&part).and_then(|mut file| file.write_all(data)).and_then(|()| put(&part, path));
    done.map_err(|e| {
        let _ = std::fs::remove_file(&part);
        folder_named(path, e)
    })
}

/// Opens a file to write to, but never through a symbolic link: a patch may have put one there.
/// @param path: the file. @param more: whether to write after what it holds.
fn own(path: &Path, more: bool) -> io::Result<std::fs::File> {
    let mut options = std::fs::File::options();
    options.write(true).create(true).append(more).truncate(!more);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    #[cfg(windows)]
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) {
        return Err(io::Error::other("Too many levels of symbolic links"));
    }
    options.open(path).map_err(|e| folder_named(path, e))
}

/// Gives a new file the owner and mode of the one it replaces, and a git diff's mode.
/// @param path: the new file. @param w: what is known of it.
fn set_rights(path: &Path, w: &Output) -> io::Result<()> {
    if let Some(meta) = &w.like {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let _ = std::os::unix::fs::chown(path, Some(meta.uid()), Some(meta.gid()));
        }
        std::fs::set_permissions(path, meta.permissions())?;
    }
    #[cfg(unix)]
    if let Some(mode) = w.mode {
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))?;
    }
    Ok(())
}

/// A file being patched.
struct Work<'a> {
    lines: &'a [&'a [u8]],
    blanks: bool,
    out: Vec<u8>,
    /// How many of `lines` are in `out`, or replaced there.
    copied: usize,
    /// How far from their lines hunks are found, and by how much `out` has grown.
    shift: isize,
    grown: isize,
}

impl Work<'_> {
    /// Finds the line (from 1) a hunk fits at, as GNU's `locate_hunk` does.
    /// @param hunk: the hunk. @param fuzz: how many lines of context need not fit.
    fn locate(&mut self, hunk: &Hunk, fuzz: usize) -> Option<isize> {
        let guess = hunk.first(OLD) + self.shift;
        let old: Vec<&[u8]> = hunk.side(OLD).collect();
        if old.is_empty() {
            return Some(guess);
        }
        // @param n: a number of lines.
        let size = |n: usize| isize::try_from(n).unwrap_or(isize::MAX);
        let (lines, length, fuzz) = (size(self.lines.len()), size(old.len()), size(fuzz));
        let (before, after) = hunk.context();
        let context = size(before.max(after));
        let (head, tail) = (fuzz + size(before) - context, fuzz + size(after) - context);
        // @param at: the hunk's first line. @param head: the context to leave out before. @param tail: and after the change.
        let fits = |at: isize, head: isize, tail: isize| {
            let (from, to) = (usize::try_from(head).unwrap_or(0), old.len().saturating_sub(usize::try_from(tail).unwrap_or(0)));
            // @param i: an index in the hunk.
            let line = |i: usize| usize::try_from(at - 1).ok().and_then(|at| self.lines.get(at + i));
            (from..to).all(|i| line(i).is_some_and(|l| if self.blanks { similar(l, old[i]) } else { *l == old[i] }))
        };
        let first = size(self.copied) + 1;
        let last = lines - (length - tail) + 1;
        let (forth, back) = (last - guess, (guess - first).min(guess - 1));
        let found = if head < 0 && hunk.first(OLD) <= 1 {
            let whole = tail >= 0 || length == lines;
            (whole && self.copied <= before && 1 - guess <= forth && fits(1, 0, tail)).then_some(1)
        } else if tail < 0 {
            Some(lines - length + 1).filter(|at| guess - at <= back && fits(*at, head, 0))
        } else {
            let start = if forth < 0 { -forth } else { back.min(0) };
            (start..=forth.max(back)).find_map(|d| {
                let ahead = Some(guess + d).filter(|at| d <= forth && fits(*at, head, tail));
                ahead.or_else(|| Some(guess - d).filter(|at| 0 < d && d <= back && fits(*at, head, tail)))
            })
        };
        if let Some(at) = found {
            self.shift += at - guess;
        }
        found
    }

    /// Writes a line, on a line of its own.
    /// @param line: the line.
    fn put(&mut self, line: &[u8]) {
        if self.out.last().is_some_and(|b| *b != b'\n') {
            self.out.push(b'\n');
        }
        self.out.extend_from_slice(line);
    }

    /// Copies the file's lines up to `line`; `false` when it is past them.
    /// @param line: a count of lines.
    fn copy_to(&mut self, line: usize) -> bool {
        if line < self.copied {
            return false;
        }
        while self.copied < line.min(self.lines.len()) {
            self.put(self.lines[self.copied]);
            self.copied += 1;
        }
        true
    }

    /// Applies a hunk at line `at`; `false` when what it replaces is written already.
    /// @param hunk: the hunk. @param at: the line it fits at.
    fn apply(&mut self, hunk: &Hunk, at: isize) -> bool {
        let mut line = usize::try_from(at - 1).unwrap_or(0);
        for change in &hunk.lines {
            if change.tag != b' ' && !self.copy_to(line) {
                return false;
            }
            match change.tag {
                b'+' => self.put(&change.text),
                b'-' => self.copied += 1,
                _ => {}
            }
            line += usize::from(change.tag != b'+');
        }
        // @param side: which side. @returns how many lines it has
        let count = |side| isize::try_from(hunk.side(side).count()).unwrap_or(0);
        self.grown += count(NEW) - count(OLD);
        true
    }

    /// Whether the file and the hunk differ in how their lines end.
    /// @param hunk: a hunk that did not fit.
    fn other_ends(&self, hunk: &Hunk) -> bool {
        // @param line: a line. @returns whether it ends in CR LF
        let ends = |line: Option<&[u8]>| line.map(|l| l.ends_with(b"\r\n"));
        let at = usize::try_from(hunk.first(OLD) + self.shift - 1).unwrap_or(0);
        let (file, patch) = (ends(self.lines.get(at).copied()), ends(hunk.side(OLD).next()));
        file.is_some() && patch.is_some() && file != patch
    }

    /// The rest of the file, and the result.
    fn finish(mut self) -> Vec<u8> {
        self.copy_to(self.lines.len());
        self.out
    }
}

/// Whether two lines are the same but for how long their blanks are, as GNU's `similar`.
/// @param a: the file's line. @param b: the patch's line.
fn similar(a: &[u8], b: &[u8]) -> bool {
    // @param c: the next character.
    let blank = |c: Option<&u8>| matches!(c, Some(b' ' | b'\t'));
    let (mut a, mut b) = (a.strip_suffix(b"\n").unwrap_or(a), b.strip_suffix(b"\n").unwrap_or(b));
    loop {
        if b.is_empty() || blank(b.first()) {
            if !a.is_empty() && !blank(a.first()) {
                return false;
            }
            while blank(a.first()) {
                a = &a[1..];
            }
            while blank(b.first()) {
                b = &b[1..];
            }
            if a.is_empty() || b.is_empty() {
                return a.len() == b.len();
            }
        } else if a.first() != b.first() {
            return false;
        } else {
            (a, b) = (&a[1..], &b[1..]);
        }
    }
}
