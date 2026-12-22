//! `zip`: packs files into a zip archive as Info-ZIP's `zip` 3.0 does; an archive is replaced only by a whole new one.
//! The options and statuses: `docs/file-tools.md`.

use std::fs::Metadata;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::DeflateEncoder;
use jiff::tz::TimeZone;

use crate::builtin_io::os_error_text;
use crate::fnmatch::fnmatch;
use crate::tar::stored_name;
use crate::tool::{Io, tool};
use crate::unzip::{Archive, Entry};

tool!(Zip, "zip", "package files in a zip archive", run);

/// MS-DOS date and time of `moment`, in local time.
/// @param moment: instant to convert. @param tz: the local time zone.
pub(crate) fn dos_stamp(moment: SystemTime, tz: &TimeZone) -> (u16, u16) {
    let Ok(ts) = jiff::Timestamp::try_from(moment) else { return (0x21, 0) };
    let z = ts.to_zoned(tz.clone());
    if z.year() < 1980 {
        return (0x21, 0);
    }
    let year = u16::try_from(z.year() - 1980).unwrap_or(0).min(127);
    // @param v: a part of the date or time.
    let part = |v: i8| u16::try_from(v).unwrap_or(0);
    ((year << 9) | (part(z.month()) << 5) | part(z.day()), (part(z.hour()) << 11) | (part(z.minute()) << 5) | (part(z.second()) / 2))
}

/// Writes a message to stderr after what stdout holds so far, so the two stay in order when they go to one place.
/// @param io: the command's streams. @param message: what to say.
fn say(io: &mut Io, message: &str) {
    let _ = io.out.flush();
    let _ = writeln!(io.err, "{message}");
}

#[derive(Default)]
struct Options {
    recurse: bool,
    quiet: bool,
    junk: bool,
    links: bool,
    no_dirs: bool,
    plain: bool,
    /// `-u`, and `-f`, which adds no new file either.
    newer: bool,
    fresh: bool,
    delete: bool,
    names_from_stdin: bool,
    level: Option<u32>,
    excluded: Vec<String>,
    included: Vec<String>,
    archive: Option<String>,
    paths: Vec<String>,
}

/// Reads the options; `Err` says what is wrong with them.
/// @param args: the command line.
fn parse(args: &[&str]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut list = ' ';
    let mut options = true;
    for a in args {
        if !options || !a.starts_with('-') || *a == "-" {
            match list {
                'x' => o.excluded.push((*a).to_owned()),
                'i' => o.included.push((*a).to_owned()),
                _ if o.archive.is_none() => o.archive = Some((*a).to_owned()),
                _ => o.paths.push((*a).to_owned()),
            }
            continue;
        }
        list = ' ';
        let short = match *a {
            "--" => {
                options = false;
                continue;
            }
            "--recurse-paths" => "-r",
            "--quiet" => "-q",
            "--junk-paths" => "-j",
            "--symlinks" => "-y",
            "--no-dir-entries" => "-D",
            "--strip-extra" | "--no-extra" => "-X",
            "--update" => "-u",
            "--freshen" => "-f",
            "--delete" => "-d",
            "--names-stdin" => "-@",
            "--exclude" => "-x",
            "--include" => "-i",
            _ => match (a.strip_prefix("--exclude="), a.strip_prefix("--include=")) {
                (Some(p), _) => {
                    o.excluded.push(p.to_owned());
                    continue;
                }
                (_, Some(p)) => {
                    o.included.push(p.to_owned());
                    continue;
                }
                _ if a.starts_with("--") => return Err(format!("long option '{}' not supported", &a[2..])),
                _ => a,
            },
        };
        for (at, c) in short.char_indices().skip(1) {
            match c {
                'r' => o.recurse = true,
                'q' => o.quiet = true,
                'j' => o.junk = true,
                'y' => o.links = true,
                'D' => o.no_dirs = true,
                'X' => o.plain = true,
                'u' => o.newer = true,
                'f' => (o.newer, o.fresh) = (true, true),
                'd' => o.delete = true,
                '@' => o.names_from_stdin = true,
                '0'..='9' => o.level = c.to_digit(10),
                'x' | 'i' => {
                    let rest = &short[at + 1..];
                    if rest.is_empty() {
                        list = c;
                    } else if c == 'x' {
                        o.excluded.push(rest.to_owned());
                    } else {
                        o.included.push(rest.to_owned());
                    }
                    break;
                }
                _ => return Err(format!("short option '{c}' not supported")),
            }
        }
    }
    Ok(o)
}

/// Whether one of `patterns` matches `name`.
/// @param patterns: the patterns. @param name: the member's name.
fn named(patterns: &[String], name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    patterns.iter().any(|p| fnmatch(&p.chars().collect::<Vec<_>>(), &chars, false))
}

/// A file to add: where it is and the name it gets; `meta` is `None` for
/// standard input.
struct Source {
    path: PathBuf,
    name: String,
    meta: Option<Metadata>,
}

impl Source {
    fn modified(&self) -> SystemTime {
        self.meta.as_ref().map_or_else(|| Some(SystemTime::now()), |m| m.modified().ok()).unwrap_or(UNIX_EPOCH)
    }

    /// What the member holds: the file's bytes, or what a link names.
    /// @param stdin: read for the member `-`.
    fn read(&self, stdin: &mut dyn Read) -> io::Result<Vec<u8>> {
        let Some(meta) = &self.meta else {
            let mut data = Vec::new();
            return stdin.read_to_end(&mut data).map(|_| data);
        };
        if meta.is_symlink() {
            return std::fs::read_link(&self.path).map(|to| to.to_string_lossy().replace('\\', "/").into_bytes());
        }
        if meta.is_dir() { Ok(Vec::new()) } else { crate::stop::read(&self.path) }
    }
}

/// What is to be added.
struct Gathered<'a> {
    o: &'a Options,
    /// The archive itself, which is never added to itself.
    skip: Option<PathBuf>,
    list: Vec<Source>,
    /// Names nothing was found for.
    missing: Vec<String>,
}

impl Gathered<'_> {
    /// Adds the file or folder `path`, stored as `name`, and with `-r` what it holds.
    /// @param path: what to add. @param name: its name in the archive.
    fn add(&mut self, path: &Path, name: &str) {
        let o = self.o;
        let meta = if o.links { std::fs::symlink_metadata(path) } else { std::fs::metadata(path) };
        let name = name.trim_end_matches('/');
        let Some(meta) = meta.ok().filter(|_| self.skip.as_deref() != Some(path)) else {
            self.missing.push(name.to_owned());
            return;
        };
        // @param name: a member's name.
        let wanted = |name: &str| !named(&o.excluded, name) && (o.included.is_empty() || named(&o.included, name));
        let dir = meta.is_dir();
        let mut stored = if o.junk { name.rsplit('/').next().unwrap_or(name).to_owned() } else { name.to_owned() };
        if dir {
            stored.push('/');
        }
        if wanted(&stored) && !(dir && (o.junk || o.no_dirs || name.is_empty() || name == ".")) {
            self.list.push(Source { path: path.to_owned(), name: stored, meta: Some(meta) });
        }
        if !dir || !o.recurse {
            return;
        }
        let Ok(entries) = std::fs::read_dir(path) else {
            self.missing.push(name.to_owned());
            return;
        };
        let mut names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        for entry in names {
            let inner = if name.is_empty() || name == "." { entry.clone() } else { format!("{name}/{entry}") };
            self.add(&path.join(&entry), &inner);
        }
    }
}

/// Why an archive was not made.
enum Trouble {
    /// It would need zip64.
    Big,
    Write(io::Error),
}

impl From<io::Error> for Trouble {
    /// A read or write error.
    /// @param e: the error.
    fn from(e: io::Error) -> Self {
        Self::Write(e)
    }
}

/// An archive being written.
struct Writer<'a> {
    out: &'a mut dyn Write,
    at: u64,
    central: Vec<u8>,
    count: u16,
}

impl Writer<'_> {
    /// Writes bytes and counts them.
    /// @param data: the bytes.
    fn put(&mut self, data: &[u8]) -> Result<(), Trouble> {
        self.at += data.len() as u64;
        Ok(self.out.write_all(data)?)
    }

    /// Counts a member whose local header comes next; returns where that is.
    fn member(&mut self) -> Result<u32, Trouble> {
        self.count = self.count.checked_add(1).filter(|n| *n < u16::MAX).ok_or(Trouble::Big)?;
        u32::try_from(self.at).map_err(|_| Trouble::Big)
    }

    /// Adds `source`, which holds `data`; returns how it was stored, as Info-ZIP says it.
    /// @param o: the options. @param source: the file. @param data: what it holds. @param tz: the local time zone.
    fn add(&mut self, o: &Options, source: &Source, data: &[u8], tz: &TimeZone) -> Result<String, Trouble> {
        // @param n: a length.
        let length = |n: usize| u32::try_from(n).ok().filter(|n| *n < u32::MAX).ok_or(Trouble::Big);
        let offset = self.member()?;
        let size = length(data.len())?;
        let level = o.level.unwrap_or(6);
        let link = source.meta.as_ref().is_some_and(Metadata::is_symlink);
        let mut deflated = None;
        if level > 0 && !data.is_empty() && !link {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(level));
            encoder.write_all(data)?;
            deflated = Some(encoder.finish()?).filter(|d| d.len() < data.len());
        }
        let packed = deflated.as_deref().unwrap_or(data);
        let method: u16 = if deflated.is_some() { 8 } else { 0 };
        let needs: u16 = if method == 8 { 20 } else { 10 };
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let modified = source.modified();
        let seconds = modified.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let (date, time) = dos_stamp(UNIX_EPOCH + Duration::from_secs(seconds.next_multiple_of(2)), tz);
        let extra = if o.plain { Vec::new() } else { extra(source, seconds) };
        let name = source.name.as_bytes();
        let mut common = Vec::with_capacity(26);
        common.extend_from_slice(&needs.to_le_bytes());
        let flags: u16 = if source.name.is_ascii() { 0 } else { 0x0800 };
        common.extend_from_slice(&flags.to_le_bytes());
        common.extend_from_slice(&method.to_le_bytes());
        common.extend_from_slice(&time.to_le_bytes());
        common.extend_from_slice(&date.to_le_bytes());
        common.extend_from_slice(&crc.sum().to_le_bytes());
        common.extend_from_slice(&length(packed.len())?.to_le_bytes());
        common.extend_from_slice(&size.to_le_bytes());
        common.extend_from_slice(&u16::try_from(name.len()).map_err(|_| Trouble::Big)?.to_le_bytes());
        common.extend_from_slice(&u16::try_from(extra.len()).unwrap_or(0).to_le_bytes());
        for part in [b"PK\x03\x04", common.as_slice(), name, &extra, packed] {
            self.put(part)?;
        }
        let central = &mut self.central;
        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&[30, 3]);
        central.extend_from_slice(&common);
        central.extend_from_slice(&[0; 6]);
        let dir: u32 = if source.name.ends_with('/') { 0x10 } else { 0 };
        central.extend_from_slice(&(mode(source) << 16 | dir).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
        central.extend_from_slice(&extra);
        Ok(if method == 8 {
            format!("deflated {}%", ((data.len() - packed.len()) * 100 + data.len() / 2) / data.len())
        } else {
            "stored 0%".to_owned()
        })
    }

    /// Adds the member `e` of `old` as it stands there.
    /// @param old: the archive it is in. @param e: the member.
    fn keep(&mut self, old: &Archive, e: &Entry) -> Result<(), Trouble> {
        let offset = self.member()?;
        let head = old.header(e).map_err(io::Error::other)?;
        let mut header = Vec::new();
        old.raw(e, head)?.read_to_end(&mut header)?;
        let mut record = e.record.clone();
        for at in [6, 8] {
            let bytes = if at == 6 { &mut header } else { &mut record };
            bytes[at] &= !8;
        }
        let (sizes, from) = (14..26, 16..28);
        header[sizes].copy_from_slice(&e.record[from]);
        record[42..46].copy_from_slice(&offset.to_le_bytes());
        self.put(&header)?;
        let mut whole = old.raw(e, head + e.packed)?;
        io::copy(&mut whole.by_ref().take(head), &mut io::sink())?;
        if io::copy(&mut whole, &mut *self.out)? < e.packed {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        self.at += e.packed;
        self.central.extend_from_slice(&record);
        Ok(())
    }

    /// Writes the central directory and the end record.
    fn finish(mut self) -> Result<(), Trouble> {
        let at = u32::try_from(self.at).map_err(|_| Trouble::Big)?;
        let central = std::mem::take(&mut self.central);
        let length = u32::try_from(central.len()).map_err(|_| Trouble::Big)?;
        self.put(&central)?;
        self.put(b"PK\x05\x06\0\0\0\0")?;
        self.put(&self.count.to_le_bytes())?;
        self.put(&self.count.to_le_bytes())?;
        self.put(&length.to_le_bytes())?;
        self.put(&at.to_le_bytes())?;
        self.put(&[0; 2])?;
        Ok(self.out.flush()?)
    }
}

/// The Unix mode a member gets, type included.
/// @param source: the file.
fn mode(source: &Source) -> u32 {
    let Some(meta) = &source.meta else { return 0o010_600 };
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::mode(meta);
    #[cfg(windows)]
    if meta.is_symlink() {
        0o120_777
    } else if meta.is_dir() {
        0o040_755
    } else if meta.permissions().readonly() {
        0o100_444
    } else {
        0o100_644
    }
}

/// A member's extra field: its exact time (`UT`), and on Unix its owner (`ux`).
/// @param source: the file. @param seconds: its time.
fn extra(source: &Source, seconds: u64) -> Vec<u8> {
    let mut extra = Vec::new();
    if let Ok(seconds) = u32::try_from(seconds) {
        extra.extend_from_slice(b"UT\x05\0\x01");
        extra.extend_from_slice(&seconds.to_le_bytes());
    }
    #[cfg(unix)]
    if let Some(meta) = &source.meta {
        extra.extend_from_slice(b"ux\x0b\0\x01\x04");
        extra.extend_from_slice(&std::os::unix::fs::MetadataExt::uid(meta).to_le_bytes());
        extra.push(4);
        extra.extend_from_slice(&std::os::unix::fs::MetadataExt::gid(meta).to_le_bytes());
    }
    #[cfg(windows)]
    let _ = source;
    extra
}

/// Runs `zip`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    if io.leave_to_system() {
        return 16;
    }
    let mut o = match parse(args) {
        Ok(o) => o,
        Err(message) => {
            say(io, &format!("\nzip error: Invalid command arguments ({message})"));
            return 16;
        }
    };
    let Some(mut archive) = o.archive.clone() else {
        say(io, "\nzip error: Invalid command arguments (nothing to select from)");
        return 16;
    };
    if o.names_from_stdin {
        match io.read_all("-") {
            Ok(names) => o.paths.extend(String::from_utf8_lossy(&names).lines().map(str::to_owned)),
            Err(e) => {
                say(io, &format!("\nzip error: Could not read names from stdin ({})", os_error_text(&e)));
                return 16;
            }
        }
    }
    let to_stdout = archive == "-";
    if !to_stdout && !archive.rsplit(['/', '\\']).next().unwrap_or(&archive).contains('.') {
        archive.push_str(".zip");
    }
    let target = io.path(&archive);
    let old = if to_stdout || !target.exists() {
        None
    } else {
        match crate::unzip::open(&target) {
            Ok(Some(old)) => Some(old),
            Ok(None) => {
                say(io, "\tzip warning: missing end signature--probably not a zip file (did you");
                say(io, "\tzip warning: remember to use binary mode when you transferred it?)");
                say(io, "\tzip warning: (if you are trying to read a damaged archive try -F)");
                say(io, &format!("\nzip error: Zip file structure invalid ({archive})"));
                return 3;
            }
            Err(e) => {
                say(io, &format!("\nzip error: {} ({archive})", os_error_text(&e)));
                return 18;
            }
        }
    };
    let there: &[Entry] = old.as_ref().map_or(&[], |a| &a.entries);
    let mut found = Gathered { o: &o, skip: (!to_stdout).then(|| target.clone()), list: Vec::new(), missing: Vec::new() };
    if o.delete {
        found.missing = o.paths.iter().filter(|p| !there.iter().any(|e| named(std::slice::from_ref(p), &e.name))).cloned().collect();
    } else {
        for p in &o.paths {
            if p == "-" {
                found.list.push(Source { path: PathBuf::new(), name: "-".to_owned(), meta: None });
                continue;
            }
            let name = stored_name(p);
            found.add(&io.path(p), name.trim_start_matches("./"));
        }
    }
    let Gathered { mut list, missing, .. } = found;
    for name in &missing {
        say(io, &format!("\tzip warning: name not matched: {name}"));
    }
    let before = list.len();
    if o.newer {
        let tz = io.time_zone();
        // @param t: a time. @returns its seconds since 1970
        let seconds = |t: SystemTime| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        list.retain(|s| {
            let e = there.iter().find(|e| e.name == s.name);
            e.map_or(!o.fresh, |e| seconds(s.modified()) > e.modified(&tz).map_or(0, seconds))
        });
    }
    // @param e: a member.
    let gone = |e: &Entry| o.delete && named(&o.paths, &e.name);
    if list.is_empty() && !there.iter().any(gone) {
        if before == 0 && !o.fresh {
            say(io, &format!("\nzip error: Nothing to do! ({archive})"));
        }
        return 12;
    }
    let mut part = target.clone().into_os_string();
    part.push(format!(".{}.part", std::process::id()));
    let part = crate::stop::Unfinished(PathBuf::from(part));
    let mut whole = Vec::new();
    let mut file = None;
    if !to_stdout {
        match std::fs::File::create_new(&*part) {
            Ok(f) => file = Some(io::BufWriter::with_capacity(64 * 1024, f)),
            Err(e) => {
                say(io, &format!("zip I/O error: {}\nzip error: Could not create output file ({archive})", os_error_text(&e)));
                return 15;
            }
        }
    }
    let out: &mut dyn Write = file.as_mut().map_or(&mut whole as &mut dyn Write, |f| f as &mut dyn Write);
    let mut status = 0;
    let made = write(io, &o, Writer { out, at: 0, central: Vec::new(), count: 0 }, old.as_ref(), &list, &gone, &mut status);
    drop(file);
    let placed = made.and_then(|()| {
        if to_stdout {
            return Ok(io.out.write_all(&whole).and_then(|()| io.out.flush())?);
        }
        if let Ok(m) = std::fs::metadata(&target) {
            std::fs::set_permissions(&*part, m.permissions())?;
        }
        drop(old);
        Ok(std::fs::rename(&*part, &target)?)
    });
    match placed {
        Ok(()) => status,
        Err(trouble) => {
            let _ = std::fs::remove_file(&*part);
            match trouble {
                Trouble::Big => {
                    say(io, &format!("\nzip error: Entry too big to split, read, or write (lajush's zip writes no zip64: {archive})"));
                    6
                }
                Trouble::Write(e) => {
                    say(io, &format!("zip I/O error: {}\nzip error: Could not create output file ({archive})", os_error_text(&e)));
                    15
                }
            }
        }
    }
}

/// Writes the archive: what `old` holds, with `list` in place of members of the same names, then the rest of `list`.
/// @param io: the command's streams. @param o: the options. @param to: the new archive. @param old: the one there. @param list: the files to add. @param gone: the members to take out. @param status: the exit status so far.
fn write(
    io: &mut Io,
    o: &Options,
    mut to: Writer,
    old: Option<&Archive>,
    list: &[Source],
    gone: &dyn Fn(&Entry) -> bool,
    status: &mut u8,
) -> Result<(), Trouble> {
    let mut done = vec![false; list.len()];
    let tz = io.time_zone();
    let to_stdout = o.archive.as_deref() == Some("-");
    // @param io: the command's streams. @param line: what to say.
    let tell = |io: &mut Io, line: String| {
        if !o.quiet {
            let _ = if to_stdout { writeln!(io.err, "{line}") } else { writeln!(io.out, "{line}") };
        }
    };
    // @param io: the command's streams. @param to: the archive. @param source: the file. @param verb: `adding` or `updating`.
    let mut add = |io: &mut Io, to: &mut Writer, source: &Source, verb: &str| -> Result<bool, Trouble> {
        match source.read(io.stdin()) {
            Ok(data) => {
                let how = to.add(o, source, &data, &tz)?;
                tell(io, format!("{verb}: {} ({how})", source.name));
                Ok(true)
            }
            Err(e) => {
                say(io, &format!("\tzip warning: could not open for reading: {} ({})", source.name, os_error_text(&e)));
                *status = 18;
                Ok(false)
            }
        }
    };
    for (archive, e) in old.iter().flat_map(|a| a.entries.iter().map(move |e| (a, e))) {
        if let Some(i) = list.iter().position(|s| s.name == e.name) {
            done[i] = true;
            if add(io, &mut to, &list[i], "updating")? {
                continue;
            }
        } else if gone(e) {
            if !o.quiet {
                let _ = writeln!(io.out, "deleting: {}", e.name);
            }
            continue;
        }
        to.keep(archive, e)?;
    }
    for (source, _) in list.iter().zip(&done).filter(|(_, done)| !**done) {
        add(io, &mut to, source, "  adding")?;
    }
    to.finish()
}

#[cfg(test)]
mod tests {
    use jiff::tz::TimeZone;

    use super::{Options, Source, Trouble, Writer, parse};
    use std::io::Write;

    #[test]
    fn what_zip_writes_unzip_reads_and_zip_keeps() {
        let dir = std::env::temp_dir().join(format!("lajush_zip_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (one, two) = (dir.join("one.zip"), dir.join("two.zip"));
        std::fs::write(dir.join("y"), "").unwrap();
        // @param name: the member's name.
        let source = |name: &str| Source {
            path: dir.join("y"),
            name: name.into(),
            meta: Some(std::fs::metadata(dir.join(if name.ends_with('/') { "." } else { "y" })).unwrap()),
        };
        let text = b"y\n".repeat(1000);
        let mut file = std::fs::File::create(&one).unwrap();
        let mut to = Writer { out: &mut file, at: 0, central: Vec::new(), count: 0 };
        let o = Options::default();
        assert!(to.add(&o, &source("d/"), b"", &TimeZone::UTC).is_ok_and(|how| how == "stored 0%"));
        assert!(to.add(&o, &source("d/y.txt"), &text, &TimeZone::UTC).is_ok_and(|how| how == "deflated 99%"));
        assert!(to.finish().is_ok());
        let old = crate::unzip::open(&one).unwrap().expect("a readable archive");
        assert_eq!(old.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["d/", "d/y.txt"]);
        let mut file = std::fs::File::create(&two).unwrap();
        let mut to = Writer { out: &mut file, at: 0, central: Vec::new(), count: 0 };
        assert!(to.keep(&old, &old.entries[1]).is_ok() && to.finish().is_ok());
        file.flush().unwrap();
        let kept = crate::unzip::open(&two).unwrap().expect("a readable archive");
        let mut back = Vec::new();
        assert!(kept.copy(&kept.entries[0], &mut back).is_ok());
        assert_eq!((back, kept.entries[0].mtime, kept.entries[0].external), (text, old.entries[1].mtime, old.entries[1].external));
        drop((old, kept, file));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_archive_that_needs_zip64_is_refused() {
        let mut out = Vec::new();
        let mut to = Writer { out: &mut out, at: 1 << 32, central: Vec::new(), count: 0 };
        assert!(matches!(to.member(), Err(Trouble::Big)));
        to.at = 0;
        to.count = u16::MAX - 1;
        assert!(matches!(to.member(), Err(Trouble::Big)));
    }

    #[test]
    fn wildcards_go_on_until_the_next_option() {
        let o = parse(&["-r", "a.zip", "d", "-x", "*.o", "*.a", "-9", "e"]).unwrap();
        assert_eq!(
            (o.excluded, o.paths, o.level),
            (vec!["*.o".to_owned(), "*.a".to_owned()], vec!["d".to_owned(), "e".to_owned()], Some(9))
        );
    }
}
