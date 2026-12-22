//! What `diff` compares: two files, or the files of two folders by their names.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use brush_core::rawbytes;

use super::Options;
use super::script::changes;
use super::show::{Page, Style};
use super::text::{Text, lower, without_returns};
use crate::builtin_io::{fill, os_error_text};
use crate::fnmatch::fnmatch;
use crate::ls::{quotearg, quotef};
use crate::stop::Watched;
use crate::tool::Io;
use crate::utf8::step;

/// How much of a file is looked at for a NUL byte, which makes it a binary one.
const HEAD: usize = 4096;

/// How much of two files is compared at once where their lines do not matter.
const BLOCK: usize = 128 << 10;

/// What a name stands for.
enum State {
    /// Nothing, which `-N` takes as an empty file.
    Missing,
    Failed(io::Error),
    /// Standard input that is no folder, with when it was last changed.
    Input(SystemTime),
    /// A device of the shell's own.
    Device(Box<dyn Read>),
    Found(Metadata),
}

/// The kinds of files that are told apart.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Regular,
    Folder,
    Link,
    #[cfg(unix)]
    Other(&'static str),
}

/// A file to compare.
struct Place {
    /// Its name as shown, with [`rawbytes`] for what is not UTF-8.
    name: String,
    path: PathBuf,
    state: State,
}

/// The folders above the ones compared, on each side.
struct Trail<'t> {
    above: Option<&'t Trail<'t>>,
    paths: [&'t Path; 2],
}

/// A name for a message, quoted where the shell would need it. @param name: the name.
fn shown(name: &str) -> String {
    quotef(&rawbytes::encode(name))
}

/// A name inside a folder. @param folder: the folder. @param name: the name.
fn inside(folder: &str, name: &str) -> String {
    // @param c: a character.
    let slash = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    format!("{}/{name}", folder.trim_end_matches(slash))
}

/// A name as the file system has it. @param name: the name, with [`rawbytes`] for what is not UTF-8.
fn on_disk(name: &str) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(rawbytes::encode(name).into_owned()))
    }
    #[cfg(not(unix))]
    PathBuf::from(&*rawbytes::lossy(name))
}

/// The last part of a name. @param name: the name.
fn last_part(name: &str) -> &str {
    // @param c: a character.
    let slash = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let name = name.trim_end_matches(slash);
    name.rsplit(slash).next().unwrap_or(name)
}

/// A name in the header of a file, in quotes with C's escapes where it needs them. @param name: the name.
pub(super) fn header_name(name: &str) -> String {
    let bytes = rawbytes::encode(name);
    let mut out = String::from('"');
    let mut at = 0;
    while at < bytes.len() {
        let (n, c) = step(&bytes[at..]);
        match c {
            Some('\u{7}') => out.push_str("\\a"),
            Some('\u{8}') => out.push_str("\\b"),
            Some('\t') => out.push_str("\\t"),
            Some('\n') => out.push_str("\\n"),
            Some('\u{b}') => out.push_str("\\v"),
            Some('\u{c}') => out.push_str("\\f"),
            Some('\r') => out.push_str("\\r"),
            Some(c @ ('"' | '\\')) => out.extend(['\\', c]),
            Some(c) if crate::ls::printable_char(c) => out.push(c),
            _ => out.extend(bytes[at..at + n].iter().map(|byte| format!("\\{byte:03o}"))),
        }
        at += n;
    }
    if out[1..] == *name && !name.contains(' ') {
        return name.to_owned();
    }
    out.push('"');
    out
}

/// @param meta: what the system says of a file.
fn kind(meta: &Metadata) -> Kind {
    let kind = meta.file_type();
    if kind.is_dir() {
        return Kind::Folder;
    }
    if kind.is_symlink() {
        return Kind::Link;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if kind.is_fifo() {
            return Kind::Other("fifo");
        }
        if kind.is_socket() {
            return Kind::Other("socket");
        }
        if kind.is_char_device() {
            return Kind::Other("character special file");
        }
        if kind.is_block_device() {
            return Kind::Other("block special file");
        }
    }
    Kind::Regular
}

/// How a kind is worded. @param kind: the kind. @param meta: what the system says of the file.
fn word(kind: Kind, meta: &Metadata) -> &'static str {
    match kind {
        Kind::Regular if meta.len() == 0 => "regular empty file",
        Kind::Regular => "regular file",
        Kind::Folder => "directory",
        Kind::Link => "symbolic link",
        #[cfg(unix)]
        Kind::Other(word) => word,
    }
}

/// When a file was last changed, as the headers show it. @param io: the command's streams. @param time: the time.
fn stamp(io: &Io, time: SystemTime) -> String {
    match jiff::Timestamp::try_from(time) {
        Ok(time) => time.to_zoned(io.time_zone()).strftime("%Y-%m-%d %H:%M:%S.%N %z").to_string(),
        Err(_) => String::new(),
    }
}

/// Whether two names order as one under `--ignore-file-name-case`. @param a: a name. @param b: another. @param fold: whether that is on.
fn by_name(a: &str, b: &str, fold: bool) -> Ordering {
    if fold { a.chars().map(lower).cmp(b.chars().map(lower)) } else { rawbytes::encode(a).cmp(&rawbytes::encode(b)) }
}

/// One run of `diff`.
pub(super) struct Run<'r, 'i> {
    pub io: &'r mut Io<'i>,
    pub o: &'r Options,
}

impl Run<'_, '_> {
    /// Compares two operands; returns the status. @param a: the first. @param b: the second.
    pub fn operands(&mut self, a: &str, b: &str) -> io::Result<u8> {
        let (a, b) = (self.operand(a), self.operand(b));
        self.pair(a, b, None)
    }

    /// @param name: an operand.
    fn operand(&self, name: &str) -> Place {
        if name == "-" {
            let file = self.io.stdin_file();
            let meta = file.as_ref().and_then(|file| file.metadata().ok());
            #[cfg(target_os = "linux")]
            if let Some((file, meta)) = file.as_ref().zip(meta.clone())
                && meta.is_dir()
            {
                use std::os::fd::AsRawFd;
                let link = format!("/proc/self/fd/{}", file.as_raw_fd());
                let path = std::fs::read_link(link).unwrap_or_default();
                return Place { name: name.to_owned(), path, state: State::Found(meta) };
            }
            let time = meta.filter(Metadata::is_file).and_then(|meta| meta.modified().ok()).unwrap_or_else(SystemTime::now);
            return Place { name: name.to_owned(), path: PathBuf::new(), state: State::Input(time) };
        }
        let path = self.io.path(name);
        match self.io.device(name) {
            Some(device) => Place { name: name.to_owned(), path, state: State::Device(device) },
            None => self.place(name.to_owned(), path),
        }
    }

    /// @param name: a file's name. @param path: where it is.
    fn place(&self, name: String, path: PathBuf) -> Place {
        let meta = if self.o.follow { std::fs::metadata(&path) } else { std::fs::symlink_metadata(&path) };
        let state = match meta {
            Ok(meta) => State::Found(meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => State::Missing,
            Err(e) => State::Failed(e),
        };
        Place { name, path, state }
    }

    /// Writes a line that is no part of a comparison. @param line: the line, without its newline.
    fn say(&mut self, line: &str) -> io::Result<()> {
        self.io.out.write_all(&rawbytes::encode(line))?;
        self.io.out.write_all(b"\n")
    }

    /// Says what is wrong, after what is written so far; returns the status. @param message: what is wrong.
    fn warn(&mut self, message: &str) -> io::Result<u8> {
        self.io.out.flush()?;
        self.io.complain("diff", message);
        Ok(2)
    }

    /// Reports a failure; returns the status. @param name: the file. @param e: the failure.
    fn trouble(&mut self, name: &str, e: &io::Error) -> io::Result<u8> {
        self.warn(&format!("{}: {}", shown(name), os_error_text(e)))
    }

    /// The name of a file in a message about two that differ. @param at: which of the two. @param place: the file.
    fn label(&self, at: usize, place: &Place) -> String {
        self.o.labels.get(at).cloned().unwrap_or_else(|| shown(&place.name))
    }

    /// Compares two places; returns the status. @param a: the first. @param b: the second. @param above: the folders they are in, unless they are operands.
    fn pair(&mut self, mut a: Place, mut b: Place, above: Option<&Trail>) -> io::Result<u8> {
        if above.is_none() {
            // @param place: a place.
            let folder = |place: &Place| matches!(&place.state, State::Found(meta) if meta.is_dir());
            // @param place: a place.
            let absent = |place: &Place| matches!(place.state, State::Missing);
            let taken = (self.may_be_missing(0) && absent(&a)) || (self.may_be_missing(1) && absent(&b));
            if folder(&a) != folder(&b) && !taken {
                let (into, file) = if folder(&a) { (&mut a, &b) } else { (&mut b, &a) };
                if matches!(file.state, State::Input(_)) {
                    return self.warn("cannot compare '-' to a directory");
                }
                if matches!(file.state, State::Found(_) | State::Device(_)) {
                    let part = last_part(&file.name).to_owned();
                    let path = into.path.join(on_disk(&part));
                    *into = self.place(inside(&into.name, &part), path);
                }
            }
        }
        let missing = [&a, &b].map(|place| matches!(place.state, State::Missing));
        let mut status = 0;
        for (at, place) in [&a, &b].into_iter().enumerate() {
            let error = match &place.state {
                State::Failed(e) => e,
                State::Missing if missing[1 - at] || !self.may_be_missing(at) => &io::Error::from_raw_os_error(ENOENT),
                _ => continue,
            };
            status = self.trouble(&place.name, error)?;
            if above.is_some() {
                break;
            }
        }
        if status != 0 {
            return Ok(status);
        }
        let kinds = [&a, &b].map(|place| match &place.state {
            State::Found(meta) => Some(kind(meta)),
            State::Missing => None,
            _ => Some(Kind::Regular),
        });
        let [ka, kb] = [kinds[0].or(kinds[1]), kinds[1].or(kinds[0])].map(|kind| kind.unwrap_or(Kind::Regular));
        let is_same = match (&a.state, &b.state) {
            (State::Input(_), State::Input(_)) => true,
            (State::Found(_), State::Found(_)) if cfg!(unix) || above.is_none() => {
                ka == kb && ka != Kind::Link && crate::layout::same_file(&a.path, &b.path)
            }
            _ => false,
        };
        let status = if is_same && self.o.quiet_when_same() {
            0
        } else {
            match (ka, kb) {
                (Kind::Folder, Kind::Folder) if above.is_some() && !self.o.recursive => {
                    let line = format!("Common subdirectories: {} and {}", shown(&a.name), shown(&b.name));
                    return self.say(&line).map(|()| 0);
                }
                (Kind::Folder, Kind::Folder) => {
                    if matches!(self.o.look.style, Style::Formats(_)) {
                        return self.warn("-D option not supported with directories");
                    }
                    return self.folders(&a, &b, above);
                }
                (Kind::Link, Kind::Link) => self.links(&a, &b)?,
                (Kind::Regular, Kind::Regular) => self.files(&mut a, &mut b, above.is_some())?,
                _ if above.is_none() && ![ka, kb].iter().any(|kind| matches!(kind, Kind::Folder | Kind::Link)) => {
                    self.files(&mut a, &mut b, false)?
                }
                _ => {
                    // @param place: a file. @param kind: its kind.
                    let word =
                        |place: &Place, kind| if let State::Found(meta) = &place.state { word(kind, meta) } else { "regular empty file" };
                    let (first, second) = (word(&a, ka), word(&b, kb));
                    self.say(&format!("File {} is a {first} while file {} is a {second}", self.label(0, &a), self.label(1, &b)))?;
                    1
                }
            }
        };
        if status == 0 && self.o.report_same && (ka, kb) != (Kind::Folder, Kind::Folder) {
            self.say(&format!("Files {} and {} are identical", self.label(0, &a), self.label(1, &b)))?;
        }
        Ok(status)
    }

    /// Whether a missing file is an empty one. @param at: which of the two.
    fn may_be_missing(&self, at: usize) -> bool {
        self.o.new_file || (at == 0 && self.o.new_first)
    }

    /// Compares where two symbolic links lead. @param a: the first. @param b: the second.
    fn links(&mut self, a: &Place, b: &Place) -> io::Result<u8> {
        let mut targets = Vec::with_capacity(2);
        for place in [a, b] {
            match std::fs::read_link(&place.path) {
                Ok(target) => targets.push(rawbytes::decode(target.as_os_str().as_encoded_bytes())),
                Err(e) if matches!(place.state, State::Missing) && e.kind() == io::ErrorKind::NotFound => targets.push(String::new()),
                Err(e) => return self.trouble(&place.name, &e),
            }
        }
        if targets[0] == targets[1] {
            return Ok(0);
        }
        let quoted = [&a.name, &targets[0], &b.name, &targets[1]].map(|name| crate::builtin_io::gnu_quote(&rawbytes::encode(name)));
        let [a, to_a, b, to_b] = quoted;
        self.say(&format!("Symbolic links {a} -> {to_a} and {b} -> {to_b} differ"))?;
        Ok(1)
    }

    /// The names in a folder, in order, but for the ones left out. @param place: the folder. @param first: whether `-S` counts here.
    fn names(&self, place: &Place, first: bool) -> io::Result<Vec<String>> {
        if matches!(place.state, State::Missing) {
            return Ok(Vec::new());
        }
        let fold = self.o.fold_names;
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&place.path)? {
            let name = rawbytes::decode(entry?.file_name().as_encoded_bytes());
            let letters: Vec<char> = name.chars().collect();
            if !self.o.exclude.iter().any(|pattern| fnmatch(pattern, &letters, fold)) {
                names.push(name);
            }
        }
        names.sort_by(|a, b| by_name(a, b, fold).then_with(|| by_name(a, b, false)));
        if let Some(start) = self.o.start.as_ref().filter(|_| first) {
            names.retain(|name| by_name(name, start, fold) != Ordering::Less);
        }
        Ok(names)
    }

    /// Compares two folders; returns the status. @param a: the first. @param b: the second. @param above: the folders they are in.
    fn folders(&mut self, a: &Place, b: &Place, above: Option<&Trail>) -> io::Result<u8> {
        for (at, place) in [a, b].into_iter().enumerate() {
            let mut trail = above;
            while let Some(folders) = trail {
                if !matches!(place.state, State::Missing) && crate::layout::same_file(folders.paths[at], &place.path) {
                    return self.warn(&format!("{}: recursive directory loop", shown(&place.name)));
                }
                trail = folders.above;
            }
        }
        let mut lists = Vec::with_capacity(2);
        let mut status = 0;
        for place in [a, b] {
            match self.names(place, above.is_none()) {
                Ok(names) => lists.push(std::collections::VecDeque::from(names)),
                Err(e) => status = self.trouble(&place.name, &e)?,
            }
        }
        let Ok([mut left, mut right]) = <[_; 2]>::try_from(lists) else { return Ok(status) };
        let trail = Trail { above, paths: [&a.path, &b.path] };
        loop {
            crate::stop::check();
            let order = match (left.front(), right.front()) {
                (None, None) => return Ok(status),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(x), Some(y)) => by_name(x, y, self.o.fold_names),
            };
            if order == Ordering::Equal && self.o.fold_names && left[0] != right[0] {
                let (lesser, greater) =
                    if by_name(&left[0], &right[0], false) == Ordering::Less { (&mut left, &right[0]) } else { (&mut right, &left[0]) };
                let at = lesser.iter().take_while(|name| by_name(name, greater, true) == Ordering::Equal).position(|name| name == greater);
                if let Some(name) = at.and_then(|at| lesser.remove(at)) {
                    lesser.push_front(name);
                }
            }
            let x = if order == Ordering::Greater { None } else { left.pop_front() };
            let y = if order == Ordering::Less { None } else { right.pop_front() };
            status = status.max(self.entry(a, b, x, y, &trail)?);
        }
    }

    /// Compares what two folders have under a name; returns the status. @param a: the first folder. @param b: the second. @param x: the name in the first, if it is there. @param y: the name in the second. @param trail: the folders.
    fn entry(&mut self, a: &Place, b: &Place, x: Option<String>, y: Option<String>, trail: &Trail) -> io::Result<u8> {
        let alone = match (&x, &y) {
            (Some(name), None) => Some((1, a, name)),
            (None, Some(name)) => Some((0, b, name)),
            _ => None,
        };
        if let Some((missing, folder, name)) = alone
            && !self.may_be_missing(missing)
        {
            self.say(&format!("Only in {}: {}", shown(&folder.name), shown(name)))?;
            return Ok(1);
        }
        // @param folder: a folder. @param name: the name in it, or none. @param other: the name in the other.
        let place = |folder: &Place, name: &Option<String>, other: &Option<String>| {
            let is_there = name.is_some();
            let name = name.as_ref().or(other.as_ref()).cloned().unwrap_or_default();
            let path = folder.path.join(on_disk(&name));
            let name = inside(&folder.name, &name);
            if is_there { self.place(name, path) } else { Place { name, path, state: State::Missing } }
        };
        let (first, second) = (place(a, &x, &y), place(b, &y, &x));
        self.pair(first, second, Some(trail))
    }

    /// Opens a file. @param place: the file; one that is missing is empty.
    fn open(&mut self, place: &mut Place) -> io::Result<Box<dyn Read>> {
        Ok(match &mut place.state {
            State::Missing | State::Failed(_) => Box::new(io::empty()),
            State::Input(_) => self.io.take_stdin(),
            State::Device(device) => std::mem::replace(device, Box::new(io::empty())),
            State::Found(_) => Box::new(Watched(File::open(&place.path)?)),
        })
    }

    /// Compares two files; returns the status. @param a: the first. @param b: the second. @param named: whether to say which files the output is about.
    fn files(&mut self, a: &mut Place, b: &mut Place, named: bool) -> io::Result<u8> {
        let o = self.o;
        if let (true, State::Found(x), State::Found(y)) = (o.bytes_alone(), &a.state, &b.state)
            && (x.is_file() && y.is_file() && x.len() != y.len() && x.len() > 0 && y.len() > 0)
        {
            self.say(&format!("Files {} and {} differ", self.label(0, a), self.label(1, b)))?;
            return Ok(1);
        }
        let is_input_twice = matches!((&a.state, &b.state), (State::Input(_), State::Input(_)));
        let mut data = [Vec::new(), Vec::new()];
        let mut files: [Box<dyn Read>; 2] = [Box::new(io::empty()), Box::new(io::empty())];
        for (at, place) in [&mut *a, &mut *b].into_iter().enumerate().take(if is_input_twice { 1 } else { 2 }) {
            let head = self.open(place).and_then(|file| {
                files[at] = file;
                data[at].resize(HEAD, 0);
                fill(&mut *files[at], &mut data[at])
            });
            match head {
                Ok(length) => data[at].truncate(length),
                Err(e) => return self.trouble(&place.name, &e),
            }
        }
        if !o.text && (o.bytes_alone() || data.iter().any(|head| memchr::memchr(0, head).is_some())) {
            let is_same = is_input_twice
                || (data[0] == data[1] && {
                    match same_rest(&mut files) {
                        Ok(is_same) => is_same,
                        Err((at, e)) => return self.trouble([&*a, &*b][at].name.as_str(), &e),
                    }
                });
            if is_same {
                return Ok(0);
            }
            let kind = if o.brief { "Files" } else { "Binary files" };
            self.say(&format!("{kind} {} and {} differ", self.label(0, a), self.label(1, b)))?;
            return Ok(1);
        }
        for (at, place) in [&*a, &*b].into_iter().enumerate() {
            if let State::Found(meta) = &place.state {
                data[at].reserve_exact(usize::try_from(meta.len()).unwrap_or(0).saturating_sub(data[at].len()).saturating_add(1));
            }
            if let Err(e) = files[at].read_to_end(&mut data[at]) {
                return self.trouble(&place.name, &e);
            }
        }
        if is_input_twice {
            data[1] = data[0].clone();
        }
        let [x, y] = data;
        let is_same = x == y;
        let ends = [&x, &y].map(|bytes| bytes.last().is_some_and(|&last| last != b'\n'));
        let mut status = 0;
        if !is_same || !o.quiet_when_same() {
            let (x, y) = if o.strip { (without_returns(x), without_returns(y)) } else { (x, y) };
            let (x, y) = (Text::new(Cow::Owned(x)), Text::new(Cow::Owned(y)));
            let found = changes(&x, &y, &o.search);
            let head = if o.brief { Vec::new() } else { self.head(a, b, named) };
            let mut page = Page::new(&mut self.io.out, &o.look, head, &x, &y);
            let matter = found.iter().any(|change| page.sides(std::slice::from_ref(change)) != (false, false));
            status = u8::from(matter);
            if !o.brief && (matter || !o.quiet_when_same()) {
                page.show(&found)?;
            } else if matter {
                self.say(&format!("Files {} and {} differ", self.label(0, a), self.label(1, b)))?;
            }
        }
        if matches!(o.look.style, Style::Ed | Style::Forward) {
            for (at, place) in [&*a, &*b].into_iter().enumerate().filter(|(at, _)| ends[*at]) {
                let name = self.label(at, place);
                status = self.warn(&format!("{name}: No newline at end of file\n"))?;
            }
        }
        Ok(status)
    }

    /// What stands before the first change between two files. @param a: the first. @param b: the second. @param named: whether to say which files it is about.
    fn head(&self, a: &Place, b: &Place, named: bool) -> Vec<u8> {
        let o = self.o;
        let names = [a, b].map(|place| header_name(&place.name));
        // @param at: which file.
        let name = |at: usize| o.labels.get(at).map_or_else(|| names[at].clone(), |label| header_name(label));
        let mut head = String::new();
        if named {
            head.push_str(&format!("diff{} {} {}\n", o.switches, name(0), name(1)));
        }
        let marks = match o.look.style {
            Style::Unified => ["---", "+++"],
            Style::Context => ["***", "---"],
            _ => return rawbytes::encode(&head).into_owned(),
        };
        for (at, place) in [a, b].into_iter().enumerate() {
            let time = match &place.state {
                State::Found(meta) => meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                State::Input(time) => *time,
                State::Device(_) => std::fs::metadata(&place.path).and_then(|meta| meta.modified()).unwrap_or_else(|_| SystemTime::now()),
                State::Missing | State::Failed(_) => SystemTime::UNIX_EPOCH,
            };
            let line = match o.labels.get(at) {
                Some(label) => format!("{} {label}", marks[at]),
                None => format!("{} {}\t{}", marks[at], names[at], stamp(self.io, time)),
            };
            match &o.look.palette {
                Some(palette) => {
                    let [header, reset] = [&palette.header, &palette.reset].map(|color| rawbytes::decode(color));
                    head.push_str(&format!("\x1b[{header}m{line}\x1b[{reset}m\n"));
                }
                None => head.push_str(&format!("{line}\n")),
            }
        }
        rawbytes::encode(&head).into_owned()
    }
}

/// Whether two files have the same bytes from where they stand; else which could not be read, and why. @param files: the files.
fn same_rest(files: &mut [Box<dyn Read>; 2]) -> Result<bool, (usize, io::Error)> {
    let mut blocks = [vec![0; BLOCK], vec![0; BLOCK]];
    loop {
        let mut had = [0; 2];
        for (at, file) in files.iter_mut().enumerate() {
            had[at] = fill(&mut **file, &mut blocks[at]).map_err(|e| (at, e))?;
        }
        if blocks[0][..had[0]] != blocks[1][..had[1]] {
            return Ok(false);
        }
        if had[0] < BLOCK {
            return Ok(true);
        }
    }
}

/// The system's number for a file that is not there.
const ENOENT: i32 = 2;

/// Reads the patterns of `-X`; returns the message of a failure. @param io: the command's streams. @param name: the file, or `-`.
pub(super) fn patterns(io: &mut Io, name: &str) -> Result<Vec<Vec<char>>, String> {
    let bytes = io.read_all(name).map_err(|e| format!("{}: {}", shown(name), os_error_text(&e)))?;
    let lines = bytes.split(|&b| b == b'\n').map(<[u8]>::trim_ascii_end).filter(|line| !line.is_empty());
    Ok(lines.map(|line| rawbytes::decode(line).chars().collect()).collect())
}

/// A switch as the line that names two files shows it. @param word: an argument.
pub(super) fn switch(word: &str) -> String {
    format!(" {}", rawbytes::decode(&quotearg(&rawbytes::encode(word), crate::ls::Style::Shell, None)))
}
