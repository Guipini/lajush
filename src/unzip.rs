//! `unzip`: lists, tests and extracts zip archives as Info-ZIP's `unzip` 6.0 does, links last so that nothing is written through one.
//! The options and statuses: `docs/file-tools.md`.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::tz::TimeZone;

use crate::builtin_io::os_error_text;
use crate::fnmatch::fnmatch;
use crate::tool::{Io, tool};

tool!(Unzip, "unzip", "list and extract zip archives", run);

/// One member, as the central directory describes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) flags: u16,
    pub(crate) method: u16,
    pub(crate) crc: u32,
    pub(crate) packed: u64,
    pub(crate) size: u64,
    pub(crate) local_offset: u64,
    pub(crate) date: u16,
    pub(crate) time: u16,
    /// The system it was made on (3 is Unix), the version needed to read it,
    /// and that system's attributes.
    pub(crate) host: u8,
    pub(crate) needs: u16,
    pub(crate) external: u32,
    /// Its time in seconds since 1970, where the archive has that too.
    pub(crate) mtime: Option<u32>,
    /// Its record in the central directory, as it stands there.
    pub(crate) record: Vec<u8>,
}

impl Entry {
    /// Its Unix mode, type included, where it has one.
    pub(crate) fn mode(&self) -> Option<u32> {
        (self.host == 3 && self.external >> 16 != 0).then_some(self.external >> 16)
    }

    fn is_link(&self) -> bool {
        self.mode().is_some_and(|m| m & 0o170_000 == 0o120_000)
    }

    fn is_dir(&self) -> bool {
        self.name.ends_with('/')
    }

    /// When it was last changed: exactly, or by its MS-DOS date and time, which are local and two seconds wide.
    /// @param tz: the time zone they are in.
    pub(crate) fn modified(&self, tz: &TimeZone) -> Option<SystemTime> {
        if let Some(seconds) = self.mtime {
            return Some(UNIX_EPOCH + Duration::from_secs(seconds.into()));
        }
        // @param bits: the field. @param mask: the part's bits.
        let part = |bits: u16, mask: u16| i8::try_from(bits & mask).ok();
        let (d, t) = (self.date, self.time);
        let year = i16::try_from(1980 + (d >> 9)).ok()?;
        let date = jiff::civil::Date::new(year, part(d >> 5, 15)?, part(d, 31)?).ok()?;
        let time = jiff::civil::Time::new(part(t >> 11, 31)?, part(t >> 5, 63)?, part(t, 31)? * 2, 0).ok()?;
        date.to_datetime(time).to_zoned(tz.clone()).ok().map(|z| z.timestamp().into())
    }
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The time in the extra field `extra` (record `UT`), if it holds one.
/// @param extra: the extra field.
fn extra_time(mut extra: &[u8]) -> Option<u32> {
    while let (Some(id), Some(length)) = (u16_at(extra, 0), u16_at(extra, 2)) {
        let data = extra.get(4..4 + usize::from(length))?;
        if id == 0x5455 && data.first()? & 1 != 0 {
            return u32_at(data, 1);
        }
        extra = &extra[4 + data.len()..];
    }
    None
}

/// The members a central directory `dir` of `count` records lists.
/// @param dir: the central directory. @param count: how many records it has.
fn listed(dir: &[u8], count: usize) -> Option<Vec<Entry>> {
    let mut at = 0;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let r = dir.get(at..)?;
        if !r.starts_with(b"PK\x01\x02") {
            return None;
        }
        // @param at: where the length is.
        let length = |at| u16_at(r, at).map(usize::from);
        let (name_len, extra_len, comment_len) = (length(28)?, length(30)?, length(32)?);
        let raw = r.get(46..46 + name_len)?;
        let flags = u16_at(r, 8)?;
        let name = if flags & 0x800 != 0 { String::from_utf8_lossy(raw).into_owned() } else { raw.iter().map(|&b| b as char).collect() };
        let whole = 46 + name_len + extra_len + comment_len;
        out.push(Entry {
            name: name.replace('\\', "/"),
            flags,
            host: r[5],
            needs: u16_at(r, 6)?,
            method: u16_at(r, 10)?,
            time: u16_at(r, 12)?,
            date: u16_at(r, 14)?,
            crc: u32_at(r, 16)?,
            packed: u64::from(u32_at(r, 20)?),
            size: u64::from(u32_at(r, 24)?),
            external: u32_at(r, 38)?,
            local_offset: u64::from(u32_at(r, 42)?),
            mtime: extra_time(r.get(46 + name_len..46 + name_len + extra_len)?),
            record: r.get(..whole)?.to_vec(),
        });
        at += whole;
    }
    Some(out)
}

/// An archive open for reading.
pub(crate) struct Archive {
    file: File,
    pub(crate) entries: Vec<Entry>,
}

/// Why a member could not be copied out.
pub(crate) enum Fail {
    /// What is wrong with it.
    Data(String),
    Write(io::Error),
}

impl Archive {
    /// The archive in `file`; `None` when it has no central directory.
    /// @param file: the archive.
    pub(crate) fn read(mut file: File) -> io::Result<Option<Self>> {
        let size = file.seek(SeekFrom::End(0))?;
        let tail_len = size.min(22 + 65535);
        file.seek(SeekFrom::Start(size - tail_len))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        let Some(end) = tail.windows(4).rposition(|w| w == b"PK\x05\x06").filter(|at| tail.len() - at >= 22) else { return Ok(None) };
        // @param at: where in the last record.
        let field = |at| u32_at(&tail, end + at).map(u64::from);
        let (Some(count), Some(length), Some(at)) = (u16_at(&tail, end + 10), field(12), field(16)) else { return Ok(None) };
        if at + length > size {
            return Ok(None);
        }
        let mut dir = vec![0; usize::try_from(length).map_err(io::Error::other)?];
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut dir)?;
        Ok(listed(&dir, usize::from(count)).map(|entries| Self { file, entries }))
    }

    /// The first `length` bytes of the member `e`, from its local header.
    /// @param e: the member. @param length: how many bytes.
    pub(crate) fn raw(&self, e: &Entry, length: u64) -> io::Result<io::Take<&File>> {
        let mut file = &self.file;
        file.seek(SeekFrom::Start(e.local_offset))?;
        Ok(file.take(length))
    }

    /// The length of the member `e`'s local header, name and extra field included.
    /// @param e: the member.
    pub(crate) fn header(&self, e: &Entry) -> Result<u64, String> {
        let bad = || format!("bad zipfile offset (local header sig):  {}", e.local_offset);
        let mut head = [0; 30];
        self.raw(e, 30).and_then(|mut from| from.read_exact(&mut head)).map_err(|_| bad())?;
        match (head.starts_with(b"PK\x03\x04"), u16_at(&head, 26), u16_at(&head, 28)) {
            (true, Some(name), Some(extra)) => Ok(30 + u64::from(name) + u64::from(extra)),
            _ => Err(bad()),
        }
    }

    /// Copies the member `e` to `out`, unpacked, and checks its CRC.
    /// @param e: the member. @param out: where to.
    pub(crate) fn copy(&self, e: &Entry, out: &mut dyn Write) -> Result<(), Fail> {
        let head = self.header(e).map_err(Fail::Data)?;
        let mut file = &self.file;
        file.seek(SeekFrom::Start(e.local_offset + head)).map_err(|e| Fail::Data(os_error_text(&e)))?;
        let packed = io::BufReader::with_capacity(64 * 1024, file.take(e.packed));
        let mut from: Box<dyn Read> = if e.method == 0 { Box::new(packed) } else { Box::new(flate2::bufread::DeflateDecoder::new(packed)) };
        let mut crc = flate2::Crc::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            crate::stop::check();
            let n = match from.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Fail::Data(format!("inflate error: {e}"))),
            };
            crc.update(&buffer[..n]);
            out.write_all(&buffer[..n]).map_err(Fail::Write)?;
        }
        if crc.sum() == e.crc { Ok(()) } else { Err(Fail::Data(format!("bad CRC {:08x}  (should be {:08x})", crc.sum(), e.crc))) }
    }
}

/// A member's date and time in a listing.
/// @param e: the member. @param tz: the time zone to show it in.
fn date_text(e: &Entry, tz: &TimeZone) -> String {
    let (mut d, mut t) = (e.date, e.time);
    if e.mtime.is_some()
        && let Some(moment) = e.modified(tz)
    {
        (d, t) = crate::zip::dos_stamp(moment, tz);
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}", 1980 + (d >> 9), (d >> 5) & 0xf, d & 0x1f, t >> 11, (t >> 5) & 0x3f)
}

#[derive(Default)]
struct Options {
    list: bool,
    long: bool,
    names: bool,
    test: bool,
    pipe: bool,
    /// `-c`: like `-p`, with a line before each member.
    shown: bool,
    quiet: usize,
    overwrite: Option<bool>,
    /// `-u`, and `-f`, which makes no new file either.
    newer: bool,
    fresh: bool,
    junk: bool,
    any_case: bool,
    keep_dir_time: bool,
    dir: Option<String>,
    archive: Option<String>,
    members: Vec<String>,
    excluded: Vec<String>,
}

/// Reads the options; `Err` says what is wrong with them.
/// @param args: the command line.
fn parse(args: &[&str]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut i = 0;
    let mut excluding = false;
    while i < args.len() {
        let a = args[i];
        i += 1;
        if a == "-Z1" {
            o.names = true;
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            excluding = false;
            for (at, c) in a.char_indices().skip(1) {
                match c {
                    'l' => o.list = true,
                    'v' => (o.list, o.long) = (true, true),
                    't' => o.test = true,
                    'p' => o.pipe = true,
                    'c' => (o.pipe, o.shown) = (true, true),
                    'q' => o.quiet += 1,
                    'o' => o.overwrite = Some(true),
                    'n' => o.overwrite = Some(false),
                    'u' => o.newer = true,
                    'f' => (o.newer, o.fresh) = (true, true),
                    'j' => o.junk = true,
                    'C' => o.any_case = true,
                    'D' => o.keep_dir_time = true,
                    'x' => excluding = true,
                    'd' => {
                        let rest = &a[at + 1..];
                        let dir = if rest.is_empty() {
                            i += 1;
                            args.get(i - 1).ok_or("option -d requires a folder")?
                        } else {
                            rest
                        };
                        o.dir = Some(dir.to_owned());
                        break;
                    }
                    _ => return Err(format!("invalid option -- {c}")),
                }
            }
            continue;
        }
        if o.archive.is_none() {
            o.archive = Some(a.to_owned());
        } else if excluding {
            o.excluded.push(a.to_owned());
        } else {
            o.members.push(a.to_owned());
        }
    }
    Ok(o)
}

/// Whether one of `patterns` matches `name`.
/// @param o: the options. @param patterns: the wildcards. @param name: a member's name.
fn named(o: &Options, patterns: &[String], name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    patterns.iter().any(|p| fnmatch(&p.chars().collect::<Vec<_>>(), &chars, o.any_case))
}

/// Writes `message` to standard error, after what standard output holds.
/// @param io: the command's streams. @param message: what to say.
fn say(io: &mut Io, message: &str) {
    let _ = io.out.flush();
    let _ = writeln!(io.err, "{message}");
}

/// Runs `unzip`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    if io.leave_to_system() {
        return 2;
    }
    let o = match parse(args) {
        Ok(o) => o,
        Err(message) => {
            io.complain("unzip", &message);
            return 10;
        }
    };
    let Some(archive) = o.archive.clone() else {
        let _ = writeln!(io.err, "Usage: unzip [-Z] [-opts[modifiers]] file[.zip] [list] [-x xlist] [-d exdir]");
        return 10;
    };
    let candidates = [archive.clone(), format!("{archive}.zip"), format!("{archive}.ZIP")];
    let Some((shown, file)) = candidates.iter().find_map(|name| {
        let path = io.path(name);
        if path.is_file() { File::open(path).ok().map(|f| (name.clone(), f)) } else { None }
    }) else {
        let _ = writeln!(io.err, "unzip:  cannot find or open {archive}, {archive}.zip or {archive}.ZIP.");
        return 9;
    };
    let Ok(Some(zip)) = Archive::read(file) else {
        let _ = writeln!(io.out, "Archive:  {shown}");
        say(io, "  End-of-central-directory signature not found.  Either this file is not");
        let _ = writeln!(io.err, "  a zipfile, or it constitutes one disk of a multi-part archive.  In the");
        let _ = writeln!(io.err, "  latter case the central directory and zipfile comment will be found on");
        let _ = writeln!(io.err, "  the last disk(s) of this archive.");
        let _ = writeln!(io.err, "unzip:  cannot find zipfile directory in one of {shown} or");
        let _ = writeln!(io.err, "        {shown}.zip, and cannot find {shown}.ZIP, period.");
        return 9;
    };
    // @param e: the member.
    let picked = |e: &&Entry| (o.members.is_empty() || named(&o, &o.members, &e.name)) && !named(&o, &o.excluded, &e.name);
    let selected: Vec<&Entry> = zip.entries.iter().filter(picked).collect();
    if (!o.pipe || o.shown) && !o.names && o.quiet == 0 {
        let _ = writeln!(io.out, "Archive:  {shown}");
    }
    let mut status = if o.names {
        for e in &selected {
            let _ = writeln!(io.out, "{}", e.name);
        }
        0
    } else if o.list {
        list(io, &o, &selected);
        0
    } else if o.test || o.pipe {
        read(io, &o, &zip, &selected, &shown)
    } else {
        extract(io, &o, &zip, &selected)
    };
    for m in &o.members {
        let one = std::slice::from_ref(m);
        if !selected.iter().any(|e| named(&o, one, &e.name)) {
            if !o.list && !o.names && !named(&o, &o.excluded, m) {
                say(io, &format!("caution: filename not matched:  {m}"));
            }
            status = status.max(11);
        }
    }
    let _ = io.out.flush();
    status
}

/// Packed size against size, as `unzip -v` shows it.
/// @param size: the size before. @param packed: the size after.
fn saved(size: u64, packed: u64) -> String {
    let share = (size.saturating_sub(packed) * 100 + size / 2).checked_div(size).unwrap_or(0);
    format!("{share}%")
}

/// `-l` and `-v`.
/// @param io: the command's streams. @param o: the options. @param selected: the members.
fn list(io: &mut Io, o: &Options, selected: &[&Entry]) {
    let (size, packed) = selected.iter().fold((0, 0), |(s, p), e| (s + e.size, p + e.packed));
    let n = selected.len();
    let tz = io.time_zone();
    let files = format!("{n} file{}", if n == 1 { "" } else { "s" });
    if o.long {
        if o.quiet < 2 {
            let _ = writeln!(io.out, " Length   Method    Size  Cmpr    Date    Time   CRC-32   Name");
            let _ = writeln!(io.out, "--------  ------  ------- ---- ---------- ----- --------  ----");
        }
        for e in selected {
            let method = match (e.method, (e.flags >> 1) & 3) {
                (0, _) => "Stored".to_owned(),
                (8, 0) => "Defl:N".to_owned(),
                (8, 1) => "Defl:X".to_owned(),
                (8, 2) => "Defl:F".to_owned(),
                (8, _) => "Defl:S".to_owned(),
                (m, _) => format!("Unk:{m:03}"),
            };
            let share = saved(e.size, e.packed);
            let _ = writeln!(io.out, "{:>8}  {method} {:>8} {share:>4} {} {:08x}  {}", e.size, e.packed, date_text(e, &tz), e.crc, e.name);
        }
        if o.quiet < 2 {
            let _ = writeln!(io.out, "--------          -------  ---                            -------");
            let _ = writeln!(io.out, "{size:>8}         {packed:>8} {:>4}                            {files}", saved(size, packed));
        }
        return;
    }
    if o.quiet < 2 {
        let _ = writeln!(io.out, "  Length      Date    Time    Name");
        let _ = writeln!(io.out, "---------  ---------- -----   ----");
    }
    for e in selected {
        let _ = writeln!(io.out, "{:>9}  {}   {}", e.size, date_text(e, &tz), e.name);
    }
    if o.quiet < 2 {
        let _ = writeln!(io.out, "---------                     -------");
        let _ = writeln!(io.out, "{size:>9}                     {files}");
    }
}

/// Why this `unzip` cannot read the member `e`, with the status that gives.
/// @param e: the member.
fn unreadable(e: &Entry) -> Option<(String, u8)> {
    if e.flags & 1 != 0 {
        return Some((format!("   skipping: {:<23} unable to get password", e.name), 5));
    }
    if !matches!(e.method, 0 | 8) {
        return Some((format!("   skipping: {:<23} unsupported compression method {}", e.name, e.method), 81));
    }
    None
}

/// `-t`, `-p` and `-c`: reads the members; returns the status.
/// @param io: the command's streams. @param o: the options. @param zip: the archive. @param selected: its members to read. @param shown: its name.
fn read(io: &mut Io, o: &Options, zip: &Archive, selected: &[&Entry], shown: &str) -> u8 {
    let mut status = 0;
    for e in selected {
        if let Some((message, code)) = unreadable(e) {
            say(io, &message);
            status = status.max(code);
            continue;
        }
        if o.test {
            let result = zip.copy(e, &mut io::sink());
            if o.quiet == 0 {
                let _ = write!(io.out, "    testing: {:<22}  ", e.name);
            }
            match result {
                Ok(()) if o.quiet == 0 => _ = writeln!(io.out, " OK"),
                Ok(()) => {}
                Err(Fail::Data(why)) => {
                    let _ = if o.quiet == 0 { writeln!(io.out, " {why}") } else { writeln!(io.out, "{:<23} {why}", e.name) };
                    status = status.max(2);
                }
                Err(Fail::Write(_)) => {}
            }
            continue;
        }
        if e.is_dir() {
            continue;
        }
        if o.shown && o.quiet == 0 {
            let verb = if e.method == 0 { " extracting:" } else { "  inflating:" };
            let _ = writeln!(io.out, "{verb} {:<23} ", e.name);
        }
        match zip.copy(e, &mut io.out) {
            Ok(()) => {}
            Err(Fail::Data(why)) => {
                say(io, &format!("{}:  {why}", e.name));
                status = status.max(2);
            }
            Err(Fail::Write(_)) => return status.max(2),
        }
        if o.shown && o.quiet == 0 {
            let _ = writeln!(io.out);
        }
    }
    if o.test && o.quiet < 2 {
        let n = selected.len();
        let s = if n == 1 { "" } else { "s" };
        let _ = if status != 0 {
            writeln!(io.out, "At least one error was detected in {shown}.")
        } else if o.members.is_empty() && o.excluded.is_empty() {
            writeln!(io.out, "No errors detected in compressed data of {shown}.")
        } else {
            writeln!(io.out, "No errors detected in {shown} for the {n} file{s} tested.")
        };
    }
    status
}

/// `name` made safe to unpack: no leading `/`, no `..`; says what it took out.
/// @param io: the command's streams. @param name: the member's name. @param status: raised when something was taken out.
fn safe(io: &mut Io, name: &str, status: &mut u8) -> String {
    let mut rest = name;
    if rest.starts_with('/') {
        say(io, &format!("warning:  stripped absolute path spec from {name}"));
        *status = (*status).max(1);
        rest = rest.trim_start_matches('/');
    }
    if !rest.split('/').any(|part| part == "..") {
        return rest.to_owned();
    }
    say(io, &format!("warning:  skipped \"../\" path component(s) in {name}"));
    *status = (*status).max(1);
    rest.split('/').filter(|part| *part != "..").collect::<Vec<_>>().join("/")
}

/// The permission bits a member's file gets: its own on Unix, and what an MS-DOS file has otherwise.
/// @param e: the member. @param umask: the bits new files lack.
#[cfg(unix)]
fn permissions(e: &Entry, umask: u32) -> u32 {
    let plain = if e.is_dir() { 0o777 } else { 0o666 };
    let read_only = if e.host == 0 && e.external & 1 != 0 { 0o222 } else { 0 };
    e.mode().map_or(plain & !read_only & !umask, |m| m & 0o777)
}

/// Extracts the members; returns the status.
/// @param io: the command's streams. @param o: the options. @param zip: the archive. @param selected: its members to extract.
fn extract(io: &mut Io, o: &Options, zip: &Archive, selected: &[&Entry]) -> u8 {
    let tz = io.time_zone();
    #[cfg(unix)]
    let umask = crate::tar::rights().1;
    let mut status = 0u8;
    let mut asked = false;
    let mut links: Vec<(PathBuf, String, String)> = Vec::new();
    let mut dirs: Vec<(PathBuf, &Entry)> = Vec::new();
    for &e in selected {
        if let Some((message, code)) = unreadable(e) {
            say(io, &message);
            status = status.max(code);
            continue;
        }
        let name = safe(io, &e.name, &mut status);
        if e.is_dir() {
            if o.junk || o.fresh || name.is_empty() {
                continue;
            }
            let target = join(o.dir.as_deref(), &name);
            let path = io.path(&target);
            if !path.is_dir() {
                match std::fs::create_dir_all(&path) {
                    Ok(()) if o.quiet == 0 => _ = writeln!(io.out, "   creating: {target}"),
                    Ok(()) => {}
                    Err(err) => {
                        say(io, &format!("checkdir error:  cannot create {target}\n                 {}", os_error_text(&err)));
                        status = status.max(2);
                        continue;
                    }
                }
                dirs.push((path, e));
            }
            continue;
        }
        let name = if o.junk { name.rsplit('/').next().unwrap_or(&name).to_owned() } else { name };
        let target = join(o.dir.as_deref(), &name);
        let path = io.path(&target);
        if links.iter().any(|(link, ..)| path.starts_with(link)) {
            say(io, &format!("checkdir error:  {target} is under a link of this archive\n                 unable to process {}.", e.name));
            status = status.max(2);
            continue;
        }
        let there = std::fs::symlink_metadata(&path).ok();
        if o.newer {
            // @param t: a time. @returns its seconds since 1970
            let time = |t: SystemTime| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let old = there.as_ref().and_then(|m| m.modified().ok()).map(time);
            let new = e.modified(&tz).map_or(0, time);
            if old.map_or(o.fresh, |old| old >= new) {
                continue;
            }
        }
        if there.is_some() {
            match o.overwrite {
                Some(true) => {}
                Some(false) => continue,
                None => {
                    if !asked {
                        say(io, &format!("replace {target}? [y]es, [n]o, [A]ll, [N]one, [r]ename:  NULL"));
                        let _ = writeln!(io.err, "(EOF or read error, treating as \"[N]one\" ...)");
                        asked = true;
                    }
                    status = status.max(1);
                    continue;
                }
            }
        }
        let made = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| if there.is_some() { std::fs::remove_file(&path) } else { Ok(()) });
        let result = if e.is_link() {
            let mut to = Vec::new();
            made.map_err(Fail::Write).and_then(|()| zip.copy(e, &mut to)).map(|()| {
                let to = String::from_utf8_lossy(&to).into_owned();
                if o.quiet == 0 {
                    let _ = writeln!(io.out, "    linking: {target:<23} -> {to} ");
                }
                links.push((path, target.clone(), to));
            })
        } else {
            made.and_then(|()| File::options().write(true).create_new(true).open(&path)).map_err(Fail::Write).and_then(|mut file| {
                if o.quiet == 0 {
                    let verb = if e.method == 0 { " extracting:" } else { "  inflating:" };
                    let _ = write!(io.out, "{verb} {target:<23} ");
                }
                zip.copy(e, &mut file)?;
                if let Some(time) = e.modified(&tz) {
                    file.set_modified(time).map_err(Fail::Write)?;
                }
                #[cfg(unix)]
                file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(permissions(e, umask))).map_err(Fail::Write)?;
                if o.quiet == 0 {
                    let _ = writeln!(io.out);
                }
                Ok(())
            })
        };
        if result.is_err() {
            status = status.max(2);
        }
        match result {
            Ok(()) => {}
            Err(Fail::Data(why)) => say(io, &if o.quiet == 0 { format!(" {why}") } else { format!("{target:<23}  {why}") }),
            Err(Fail::Write(err)) => say(io, &format!("error:  cannot create {target}\n        {}", os_error_text(&err))),
        }
    }
    if !links.is_empty() && o.quiet == 0 {
        let _ = writeln!(io.out, "finishing deferred symbolic links:");
    }
    for (path, target, to) in links {
        if o.quiet == 0 {
            let _ = writeln!(io.out, "  {target:<22} -> {to}");
        }
        if let Err(err) = crate::tar::symlink(&to, &path) {
            say(io, &format!("symlink error: {}", os_error_text(&err)));
            status = status.max(1);
        }
    }
    for (path, e) in dirs.into_iter().rev() {
        #[cfg(unix)]
        {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(permissions(e, umask));
            let _ = std::fs::set_permissions(&path, mode);
        }
        if let Some(time) = e.modified(&tz).filter(|_| !o.keep_dir_time) {
            let _ = crate::tar::set_dir_time(&path, time);
        }
    }
    status
}

fn join(dir: Option<&str>, name: &str) -> String {
    match dir {
        Some(d) => format!("{}/{name}", d.trim_end_matches('/')),
        None => name.to_owned(),
    }
}

/// The archive at `path`, for tests and [`crate::zip`].
/// @param path: the archive.
pub(crate) fn open(path: &Path) -> io::Result<Option<Archive>> {
    Archive::read(File::open(path)?)
}

#[cfg(test)]
mod tests {
    use jiff::tz::TimeZone;

    use super::{Entry, date_text, extra_time, saved};

    #[test]
    fn dos_dates_read_as_unzip_shows_them() {
        // 2026-12-11 10:01, as Windows wrote it.
        let e = Entry { name: "a".into(), method: 8, date: 0x5d8b, time: 0x5037, ..Entry::default() };
        assert_eq!(date_text(&e, &TimeZone::UTC), "2026-12-11 10:01");
    }

    #[test]
    fn an_exact_time_is_found_behind_other_records() {
        let extra = [0x75, 0x78, 2, 0, 1, 4, 0x55, 0x54, 5, 0, 1, 0x78, 0x56, 0x34, 0x12];
        assert_eq!(extra_time(&extra), Some(0x1234_5678));
        assert_eq!(extra_time(&extra[..12]), None);
    }

    #[test]
    fn shares_round_as_info_zip_rounds_them() {
        assert_eq!([saved(27, 6), saved(64, 22), saved(0, 0), saved(2, 2)], ["78%", "66%", "0%", "0%"]);
    }
}
