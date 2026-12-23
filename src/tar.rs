//! `tar`: archives made, listed and unpacked in-process, a member at a time, with GNU headers and gzip, xz or bzip2.
//! The options, and what becomes of links, modes and owners: `docs/file-tools.md`.

use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::builtin_io::os_error_text;
use crate::fnmatch::fnmatch;
use crate::gzip::{BZIP2, Codec, GZIP, XZ};
use crate::stop::Watched;
use crate::tool::{Io, tool};

tool!(Tar, "tar", "make, list and unpack archives", run);

const BLOCK: usize = 512;
/// GNU tar fills the last record of an archive, 10 KiB.
const RECORD: u64 = 10240;

/// What `--exclude-vcs` leaves out.
const VCS: &[&str] = &[
    "CVS",
    ".cvsignore",
    "RCS",
    "SCCS",
    ".git",
    ".gitignore",
    ".gitattributes",
    ".gitmodules",
    ".svn",
    ".arch-ids",
    "{arch}",
    "=RELEASE-ID",
    "=meta-update",
    "=update",
    ".bzr",
    ".bzrignore",
    ".bzrtags",
    ".hg",
    ".hgignore",
    ".hgtags",
    "_darcs",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Create,
    Extract,
    List,
}

/// What becomes of a member whose file is there already.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Old {
    #[default]
    Replace,
    Refuse,
    Skip,
}

#[derive(Default)]
struct Options {
    mode: Option<Mode>,
    file: Option<String>,
    verbose: usize,
    codec: Option<&'static Codec>,
    by_suffix: bool,
    to_stdout: bool,
    old: Old,
    touch: bool,
    /// `-p`, `--no-same-permissions`; the administrator has it unless told.
    same_mode: Option<bool>,
    same_owner: Option<bool>,
    absolute: bool,
    dereference: bool,
    numeric: bool,
    wildcards: bool,
    strip: usize,
    set_mode: Option<u32>,
    set_uid: Option<u64>,
    set_gid: Option<u64>,
    set_mtime: Option<u64>,
    excludes: Vec<String>,
    exclude_files: Vec<String>,
    /// Operands, each with the folder (`-C`) in force when it was given.
    names: Vec<(Option<String>, String)>,
    name_files: Vec<String>,
    directory: Option<String>,
}

/// `NAME:N`, `+N` or `N` as a number, for `--owner` and `--group`.
/// @param value: the operand.
fn account(value: &str) -> Result<u64, String> {
    let digits = value.rsplit(':').next().unwrap_or(value).trim_start_matches('+');
    if digits == "root" { Ok(0) } else { digits.parse().map_err(|_| format!("'{value}': a number is needed")) }
}

/// `-C DIR` after the ones before it: a relative folder is taken from there.
/// @param before: the folder so far. @param dir: the operand.
fn into(before: Option<&str>, dir: &str) -> String {
    match before {
        Some(b) if !Path::new(dir).is_absolute() && !dir.starts_with('/') => format!("{}/{dir}", b.trim_end_matches('/')),
        _ => dir.to_owned(),
    }
}

/// Reads the options; `Err` says what is wrong with them.
/// @param args: the command line.
fn parse(args: &[&str]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    // `tar czf x.tgz d`: an old-style first word.
    if let Some(first) = args.first()
        && !first.starts_with('-')
        && first.chars().all(|c| "cxtvfzJjCOkpomahPTX".contains(c))
    {
        args[0] = format!("-{first}");
    }
    let mut i = 0;
    let mut options = true;
    while i < args.len() {
        let a = args[i].clone();
        i += 1;
        if !options || a == "-" || !a.starts_with('-') {
            o.names.push((o.directory.clone(), a));
            continue;
        }
        if let Some(long) = a.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v.to_owned())),
                None => (long, None),
            };
            let mut take = || -> Result<String, String> {
                if let Some(v) = &value {
                    return Ok(v.clone());
                }
                i += 1;
                args.get(i - 1).cloned().ok_or(format!("option '--{name}' requires an argument"))
            };
            match name {
                "" => options = false,
                "create" => o.mode = Some(Mode::Create),
                "extract" | "get" => o.mode = Some(Mode::Extract),
                "list" => o.mode = Some(Mode::List),
                "file" => o.file = Some(take()?),
                "verbose" => o.verbose += 1,
                "gzip" | "gunzip" | "ungzip" => o.codec = Some(&GZIP),
                "xz" => o.codec = Some(&XZ),
                "bzip2" => o.codec = Some(&BZIP2),
                "auto-compress" => o.by_suffix = true,
                "directory" => o.directory = Some(into(o.directory.as_deref(), &take()?)),
                "to-stdout" => o.to_stdout = true,
                "keep-old-files" => o.old = Old::Refuse,
                "skip-old-files" => o.old = Old::Skip,
                "strip-components" => o.strip = take()?.parse().map_err(|_| "invalid number of elements".to_owned())?,
                "exclude" => o.excludes.push(take()?),
                "exclude-from" => o.exclude_files.push(take()?),
                "exclude-vcs" => o.excludes.extend(VCS.iter().map(|&s| s.to_owned())),
                "files-from" => o.name_files.push(take()?),
                "touch" => o.touch = true,
                "dereference" => o.dereference = true,
                "absolute-names" => o.absolute = true,
                "wildcards" => o.wildcards = true,
                "numeric-owner" => o.numeric = true,
                "preserve-permissions" | "same-permissions" => o.same_mode = Some(true),
                "no-same-permissions" => o.same_mode = Some(false),
                "same-owner" => o.same_owner = Some(true),
                "no-same-owner" => o.same_owner = Some(false),
                "mode" => {
                    let v = take()?;
                    o.set_mode = Some(u32::from_str_radix(&v, 8).map_err(|_| format!("Invalid mode given on option: '{v}'"))?);
                }
                "owner" => o.set_uid = Some(account(&take()?)?),
                "group" => o.set_gid = Some(account(&take()?)?),
                "mtime" => {
                    let v = take()?;
                    o.set_mtime = Some(v.trim_start_matches('@').parse().map_err(|_| format!("'{v}': a time as @SECONDS is needed"))?);
                }
                "overwrite" | "sort" | "no-acls" | "no-selinux" | "no-xattrs" | "no-wildcards" => {}
                _ => return Err(format!("unrecognized option '{a}'")),
            }
            continue;
        }
        let letters: Vec<char> = a[1..].chars().collect();
        let mut k = 0;
        while k < letters.len() {
            let c = letters[k];
            k += 1;
            let mut value = || -> Result<String, String> {
                if k < letters.len() {
                    let rest: String = letters[k..].iter().collect();
                    k = letters.len();
                    return Ok(rest);
                }
                i += 1;
                args.get(i - 1).cloned().ok_or(format!("option requires an argument -- '{c}'"))
            };
            match c {
                'c' => o.mode = Some(Mode::Create),
                'x' => o.mode = Some(Mode::Extract),
                't' => o.mode = Some(Mode::List),
                'f' => o.file = Some(value()?),
                'C' => o.directory = Some(into(o.directory.as_deref(), &value()?)),
                'T' => o.name_files.push(value()?),
                'X' => o.exclude_files.push(value()?),
                'v' => o.verbose += 1,
                'z' => o.codec = Some(&GZIP),
                'J' => o.codec = Some(&XZ),
                'j' => o.codec = Some(&BZIP2),
                'a' => o.by_suffix = true,
                'h' => o.dereference = true,
                'O' => o.to_stdout = true,
                'P' => o.absolute = true,
                'k' => o.old = Old::Refuse,
                'm' => o.touch = true,
                'p' => o.same_mode = Some(true),
                'o' => o.same_owner = Some(false),
                _ => return Err(format!("invalid option -- '{c}'")),
            }
        }
    }
    Ok(o)
}

/// What a member is, with what a link names.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Symlink(String),
    Hard(String),
    /// A device or a pipe, by its letter in a listing.
    Special(char),
}

/// One archive member's header.
#[derive(Clone, Debug)]
struct Member {
    name: String,
    kind: Kind,
    mode: u32,
    mtime: u64,
    size: u64,
    uid: u64,
    gid: u64,
    user: String,
    group: String,
}

/// Puts `value` in `field` as octal digits, or in base 256 when it is too big.
/// @param field: where to. @param value: the number.
fn number(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    if text.len() <= width {
        field[..width].copy_from_slice(text.as_bytes());
        field[width] = 0;
        return;
    }
    field.fill(0);
    let bytes = value.to_be_bytes();
    let at = field.len().saturating_sub(bytes.len());
    let from = bytes.len() - (field.len() - at);
    field[at..].copy_from_slice(&bytes[from..]);
    field[0] |= 0x80;
}

/// The 512-byte header of `m`, with `flag` as its type.
/// @param m: the member. @param flag: its type.
fn header(m: &Member, flag: u8) -> [u8; BLOCK] {
    let mut h = [0u8; BLOCK];
    // @param field: where to. @param text: what to put there.
    let put = |field: &mut [u8], text: &str| {
        let n = text.len().min(field.len());
        field[..n].copy_from_slice(&text.as_bytes()[..n]);
    };
    put(&mut h[..100], &m.name);
    number(&mut h[100..108], u64::from(m.mode));
    number(&mut h[108..116], m.uid);
    number(&mut h[116..124], m.gid);
    number(&mut h[124..136], m.size);
    number(&mut h[136..148], m.mtime);
    h[156] = flag;
    if let Kind::Symlink(to) | Kind::Hard(to) = &m.kind {
        put(&mut h[157..257], to);
    }
    h[257..265].copy_from_slice(b"ustar  \0");
    put(&mut h[265..296], &m.user);
    put(&mut h[297..328], &m.group);
    h[148..156].fill(b' ');
    let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    h
}

/// NUL bytes that fill up the block `size` bytes end in.
/// @param size: how many bytes there are.
fn padding(size: u64) -> usize {
    usize::try_from(size.next_multiple_of(BLOCK as u64) - size).unwrap_or(0)
}

/// Writes `m`'s header to `out`, with a GNU record first for a name or a link target that does not fit.
/// @param out: where to. @param m: the member.
fn put_header(out: &mut dyn Write, m: &Member) -> io::Result<()> {
    let target = if let Kind::Symlink(to) | Kind::Hard(to) = &m.kind { to.as_str() } else { "" };
    for (text, flag) in [(target, b'K'), (m.name.as_str(), b'L')] {
        if text.len() > 100 {
            let record = Member {
                name: "././@LongLink".into(),
                kind: Kind::File,
                mode: 0o644,
                mtime: 0,
                size: text.len() as u64 + 1,
                uid: 0,
                gid: 0,
                user: "root".into(),
                group: "root".into(),
            };
            out.write_all(&header(&record, flag))?;
            out.write_all(text.as_bytes())?;
            out.write_all(&vec![0; 1 + padding(record.size)])?;
        }
    }
    let flag = match m.kind {
        Kind::File => b'0',
        Kind::Hard(_) => b'1',
        Kind::Symlink(_) => b'2',
        Kind::Special('c') => b'3',
        Kind::Special('b') => b'4',
        Kind::Dir => b'5',
        Kind::Special(_) => b'6',
    };
    out.write_all(&header(m, flag))
}

/// A header field's number: octal digits, or base 256.
/// @param field: the bytes.
fn read_number(field: &[u8]) -> u64 {
    if field[0] & 0x80 != 0 {
        return field.iter().enumerate().fold(0u64, |n, (i, &b)| (n << 8) | u64::from(if i == 0 { b & 0x7f } else { b }));
    }
    let text: String = field.iter().take_while(|&&b| b != 0).map(|&b| b as char).collect();
    u64::from_str_radix(text.trim(), 8).unwrap_or(0)
}

fn text_field(field: &[u8]) -> String {
    String::from_utf8_lossy(&field[..field.iter().position(|&b| b == 0).unwrap_or(field.len())]).into_owned()
}

/// Why an archive could not be read on.
#[derive(Debug)]
enum Bad {
    NotTar,
    Cut,
    Io(io::Error),
}

/// Reads an archive member by member.
struct Archive<'a> {
    from: Box<dyn Read + 'a>,
    /// Bytes of the current member's data not read yet, and its padding.
    left: u64,
    pad: usize,
    started: bool,
}

impl<'a> Archive<'a> {
    /// Reads an archive.
    /// @param from: its bytes.
    fn new(from: Box<dyn Read + 'a>) -> Self {
        Self { from, left: 0, pad: 0, started: false }
    }

    /// The next block; `None` at the end of the data.
    fn block(&mut self) -> Result<Option<[u8; BLOCK]>, Bad> {
        let mut h = [0; BLOCK];
        let mut at = 0;
        while at < BLOCK {
            match self.from.read(&mut h[at..]) {
                Ok(0) if at == 0 => return Ok(None),
                Ok(0) => return Err(if self.started { Bad::Cut } else { Bad::NotTar }),
                Ok(n) => at += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(Bad::Cut),
                Err(e) => return Err(Bad::Io(e)),
            }
        }
        Ok(Some(h))
    }

    /// Copies the current member's data to `out`.
    /// @param out: where to.
    fn copy(&mut self, out: &mut dyn Write) -> Result<(), Copy> {
        let mut buffer = vec![0; 64 * 1024];
        while self.left > 0 {
            let want = buffer.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
            match self.from.read(&mut buffer[..want]) {
                Ok(0) => return Err(Copy::Read(Bad::Cut)),
                Ok(n) => {
                    self.left -= n as u64;
                    out.write_all(&buffer[..n]).map_err(Copy::Write)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(Copy::Read(Bad::Cut)),
                Err(e) => return Err(Copy::Read(Bad::Io(e))),
            }
        }
        Ok(())
    }

    /// Passes over what is left of the current member.
    fn skip(&mut self) -> Result<(), Bad> {
        self.left += std::mem::take(&mut self.pad) as u64;
        match self.copy(&mut io::sink()) {
            Ok(()) => Ok(()),
            Err(Copy::Read(bad)) => Err(bad),
            Err(Copy::Write(e)) => Err(Bad::Io(e)),
        }
    }

    /// The next member, or `None` at the end of the archive.
    fn next(&mut self) -> Result<Option<Member>, Bad> {
        let mut long = Longer::default();
        loop {
            self.skip()?;
            let Some(h) = self.block()? else { return Ok(None) };
            if h.iter().all(|&b| b == 0) {
                return Ok(None);
            }
            let mut check = h;
            check[148..156].fill(b' ');
            if check.iter().map(|&b| u64::from(b)).sum::<u64>() != read_number(&h[148..156]) {
                return Err(Bad::NotTar);
            }
            self.started = true;
            let flag = h[156];
            let size = long.size.unwrap_or_else(|| read_number(&h[124..136]));
            let holds = !matches!(flag, b'1'..=b'6');
            self.left = if holds { size } else { 0 };
            self.pad = padding(self.left);
            if matches!(flag, b'L' | b'K' | b'x' | b'g') {
                let mut body = Vec::new();
                self.copy(&mut body).map_err(|e| if let Copy::Read(bad) = e { bad } else { Bad::Cut })?;
                match flag {
                    b'L' => long.name = Some(text_field(&body)),
                    b'K' => long.target = Some(text_field(&body)),
                    b'x' => long.read(&body),
                    _ => {}
                }
                continue;
            }
            return Ok(Some(long.member(&h, flag, size)));
        }
    }
}

/// Why a member's data was not copied.
enum Copy {
    Read(Bad),
    Write(io::Error),
}

/// What the records before a header say in its place.
#[derive(Default)]
struct Longer {
    name: Option<String>,
    target: Option<String>,
    size: Option<u64>,
    mtime: Option<u64>,
    uid: Option<u64>,
    gid: Option<u64>,
    user: Option<String>,
    group: Option<String>,
}

impl Longer {
    /// Takes the pax records in `body`: `LENGTH KEY=VALUE` and a newline.
    /// @param body: the records.
    fn read(&mut self, mut body: &[u8]) {
        while let Some(space) = body.iter().position(|&b| b == b' ') {
            let Some(length) = std::str::from_utf8(&body[..space]).ok().and_then(|t| t.parse::<usize>().ok()) else { return };
            if length <= space + 1 || length > body.len() {
                return;
            }
            let record = String::from_utf8_lossy(&body[space + 1..length - 1]).into_owned();
            body = &body[length..];
            let Some((key, value)) = record.split_once('=') else { continue };
            let whole = || value.split('.').next().and_then(|v| v.parse().ok());
            match key {
                "path" => self.name = Some(value.to_owned()),
                "linkpath" => self.target = Some(value.to_owned()),
                "size" => self.size = whole(),
                "mtime" => self.mtime = whole(),
                "uid" => self.uid = whole(),
                "gid" => self.gid = whole(),
                "uname" => self.user = Some(value.to_owned()),
                "gname" => self.group = Some(value.to_owned()),
                _ => {}
            }
        }
    }

    /// The member the header `h` describes, with what these records add.
    /// @param h: the header. @param flag: its type. @param size: its size.
    fn member(self, h: &[u8; BLOCK], flag: u8, size: u64) -> Member {
        let prefix = text_field(&h[345..500]);
        let base = text_field(&h[..100]);
        let posix = &h[257..263] == b"ustar\0";
        let name = self.name.unwrap_or_else(|| if prefix.is_empty() || !posix { base } else { format!("{prefix}/{base}") });
        let target = self.target.unwrap_or_else(|| text_field(&h[157..257]));
        let kind = match flag {
            b'1' => Kind::Hard(target),
            b'2' => Kind::Symlink(target),
            b'3' => Kind::Special('c'),
            b'4' => Kind::Special('b'),
            b'6' => Kind::Special('p'),
            b'5' => Kind::Dir,
            _ if name.ends_with('/') => Kind::Dir,
            _ => Kind::File,
        };
        Member {
            size: if kind == Kind::File { size } else { 0 },
            kind,
            mode: u32::try_from(read_number(&h[100..108])).unwrap_or(0o644) & 0o7777,
            mtime: self.mtime.unwrap_or_else(|| read_number(&h[136..148])),
            uid: self.uid.unwrap_or_else(|| read_number(&h[108..116])),
            gid: self.gid.unwrap_or_else(|| read_number(&h[116..124])),
            user: self.user.unwrap_or_else(|| text_field(&h[265..297])),
            group: self.group.unwrap_or_else(|| text_field(&h[297..329])),
            name,
        }
    }
}

/// `name` as an archive stores it: `/` separators, no drive or leading `/`, and nothing up to its last `..`.
/// @param name: the name.
pub(crate) fn stored_name(name: &str) -> String {
    let name = name.replace('\\', "/");
    let name = name.split_once(':').filter(|(d, _)| d.len() == 1).map_or(name.as_str(), |(_, r)| r);
    let mut from = 0;
    let mut at = 0;
    for part in name.split('/') {
        at += part.len() + 1;
        if part == ".." {
            from = at;
        }
    }
    name.get(from..).unwrap_or_default().trim_start_matches('/').to_owned()
}

/// Whether a part of `name` is `..`.
/// @param name: the name.
fn climbs(name: &str) -> bool {
    name.split(['/', '\\']).any(|p| p == "..") || name.split_once(':').is_some_and(|(_, r)| r.starts_with(".."))
}

/// Whether `pattern` matches `name` or a folder in it, from its start or from any `/`, as `--exclude` matches.
/// @param pattern: the pattern. @param name: the member's name.
fn left_out(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.trim_end_matches('/').chars().collect();
    let name: Vec<char> = name.trim_end_matches('/').chars().collect();
    let slashes: Vec<usize> = name.iter().enumerate().filter(|(_, c)| **c == '/').map(|(i, _)| i).collect();
    let starts = std::iter::once(0).chain(slashes.iter().map(|i| i + 1));
    let ends: Vec<usize> = slashes.iter().copied().chain([name.len()]).collect();
    starts.flat_map(|s| ends.iter().filter(move |e| **e > s).map(move |e| (s, *e))).any(|(s, e)| fnmatch(&pattern, &name[s..e], false))
}

/// Whether an `--exclude` matches a name.
/// @param o: the options. @param name: the member's name.
fn excluded(o: &Options, name: &str) -> bool {
    o.excludes.iter().any(|p| left_out(p, name))
}

/// What a member becomes with `--strip-components`: `None` when nothing is left.
fn stripped(name: &str, strip: usize) -> Option<String> {
    if strip == 0 {
        return Some(name.to_owned());
    }
    let parts: Vec<&str> = name.split('/').collect();
    let rest = parts.get(strip..)?.join("/");
    (!rest.is_empty()).then_some(rest)
}

/// A `tar -tv` line, as GNU tar lays it out.
/// @param m: archive member. @param o: the options. @param tz: time zone.
fn long_line(m: &Member, o: &Options, tz: &jiff::tz::TimeZone) -> String {
    let mut when = String::new();
    if let Ok(seconds) = i64::try_from(m.mtime)
        && let Ok(t) = jiff::Timestamp::from_second(seconds)
    {
        when = t.to_zoned(tz.clone()).strftime("%Y-%m-%d %H:%M").to_string();
    }
    let (letter, link) = match &m.kind {
        Kind::File => ('-', String::new()),
        Kind::Dir => ('d', String::new()),
        Kind::Symlink(to) => ('l', format!(" -> {to}")),
        Kind::Hard(to) => ('h', format!(" link to {to}")),
        Kind::Special(c) => (*c, String::new()),
    };
    // @param name: an account. @param id: its number.
    let named = |name: &str, id: u64| if name.is_empty() || o.numeric { id.to_string() } else { name.to_owned() };
    let owner = format!("{}/{}", named(&m.user, m.uid), named(&m.group, m.gid));
    let size = m.size.to_string();
    let width = 19usize.saturating_sub(owner.len() + 1).max(size.len());
    let mode = crate::ls::filemode(m.mode);
    format!("{letter}{} {owner} {size:>width$} {when} {}{link}", &mode[1..], m.name)
}

fn fatal(io: &mut Io, message: &str) -> u8 {
    io.complain("tar", message);
    io.complain("tar", "Error is not recoverable: exiting now");
    2
}

/// Says that earlier errors make the status 2; returns it.
/// @param io: the command's streams.
fn failed(io: &mut Io) -> u8 {
    io.complain("tar", "Exiting with failure status due to previous errors");
    2
}

/// Writes `message` once; `said` holds what was written before.
/// @param io: the command's streams. @param said: what was written. @param message: what to say.
fn once(io: &mut Io, said: &mut Vec<String>, message: String) {
    if !said.contains(&message) {
        let _ = io.out.flush();
        io.complain("tar", &message);
        said.push(message);
    }
}

/// `name` as stored, saying once what was taken off its front.
/// @param io: the command's streams. @param said: messages written. @param name: the name. @param what: what it names, for the message.
fn safe(io: &mut Io, said: &mut Vec<String>, name: &str, what: &str) -> String {
    let stored = stored_name(name);
    let whole = name.replace('\\', "/");
    let gone = &whole[..whole.len() - stored.len()];
    if !gone.is_empty() {
        once(io, said, format!("Removing leading `{gone}' from {what}"));
    }
    if stored.is_empty() { ".".to_owned() } else { stored }
}

/// Runs `tar`; returns the status.
/// @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    if io.leave_to_system() {
        return 2;
    }
    let hint = "Try 'tar --help' or 'tar --usage' for more information.";
    let mut o = match parse(args) {
        Ok(o) => o,
        Err(message) => {
            io.complain("tar", &message);
            let _ = writeln!(io.err, "{hint}");
            return 64;
        }
    };
    let Some(mode) = o.mode else {
        io.complain("tar", "You must specify one of the '-Acdtrux', '--delete' or '--test-label' options");
        let _ = writeln!(io.err, "{hint}");
        return 2;
    };
    for (files, names) in [(std::mem::take(&mut o.exclude_files), false), (std::mem::take(&mut o.name_files), true)] {
        for file in files {
            let text = match io.read_all(&file) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(e) => return fatal(io, &format!("{file}: Cannot open: {}", os_error_text(&e))),
            };
            for line in text.lines().filter(|l| !l.is_empty()) {
                if names { o.names.push((o.directory.clone(), line.to_owned())) } else { o.excludes.push(line.to_owned()) }
            }
        }
    }
    let file = o.file.clone().unwrap_or_else(|| "-".to_owned());
    if mode == Mode::Create {
        return create(io, &o, &file);
    }
    let raw: Box<dyn Read> = if file == "-" {
        let mut bytes = Vec::new();
        if let Err(e) = io.stdin().read_to_end(&mut bytes) {
            return fatal(io, &format!("-: Cannot read: {}", os_error_text(&e)));
        }
        Box::new(io::Cursor::new(bytes))
    } else {
        match File::open(io.path(&file)) {
            Ok(f) => Box::new(Watched(f)),
            Err(e) => return fatal(io, &format!("{file}: Cannot open: {}", os_error_text(&e))),
        }
    };
    let mut raw = BufReader::with_capacity(64 * 1024, raw);
    let codec = match raw.fill_buf() {
        Ok(start) => o.codec.or_else(|| [&GZIP, &XZ, &BZIP2].into_iter().find(|c| start.starts_with(c.magic))),
        Err(e) => return fatal(io, &format!("{file}: Cannot read: {}", os_error_text(&e))),
    };
    let data: Box<dyn Read> = match codec.map(|c| c.name) {
        Some("gzip") => Box::new(flate2::bufread::MultiGzDecoder::new(raw)),
        Some("xz") => Box::new(lzma_rust2::XzReader::new(raw, true)),
        Some(_) => Box::new(bzip2::read::MultiBzDecoder::new(raw)),
        None => Box::new(raw),
    };
    unpack(io, &o, mode, Archive::new(data))
}

/// Lists or extracts what the operands name in `archive`.
/// @param io: the command's streams. @param o: the options. @param mode: list or extract. @param archive: the archive.
fn unpack(io: &mut Io, o: &Options, mode: Mode, mut archive: Archive) -> u8 {
    let target = o.directory.as_deref().map_or_else(|| io.path("."), |d| io.path(d));
    if mode == Mode::Extract
        && let Err(e) = std::fs::metadata(&target)
    {
        return fatal(io, &format!("{}: Cannot open: {}", o.directory.as_deref().unwrap_or("."), os_error_text(&e)));
    }
    let wanted: Vec<&str> = o.names.iter().map(|(_, n)| n.trim_end_matches('/')).collect();
    let mut held = vec![false; wanted.len()];
    let tz = io.time_zone();
    let mut place = Place::new(o, target);
    let mut said = Vec::new();
    let mut status = 0;
    let bad = loop {
        let m = match archive.next() {
            Ok(Some(m)) => m,
            Ok(None) => break None,
            Err(bad) => break Some(bad),
        };
        let bare = m.name.trim_end_matches('/');
        let mut picked = wanted.is_empty();
        for (w, seen) in wanted.iter().zip(&mut held) {
            let hit =
                if o.wildcards { left_out(w, bare) && fnmatch_start(w, bare) } else { bare == *w || bare.starts_with(&format!("{w}/")) };
            *seen |= hit;
            picked |= hit;
        }
        if !picked || excluded(o, &m.name) {
            continue;
        }
        if mode == Mode::List {
            if !o.absolute {
                safe(io, &mut said, &m.name, "member names");
            }
            let line = if o.verbose > 0 { long_line(&m, o, &tz) } else { m.name.clone() };
            if writeln!(io.out, "{line}").is_err() {
                return 2;
            }
            continue;
        }
        let Some(name) = stripped(&m.name, o.strip) else { continue };
        if o.to_stdout {
            match archive.copy(&mut io.out) {
                Ok(()) => continue,
                Err(Copy::Read(bad)) => break Some(bad),
                Err(Copy::Write(_)) => return 2,
            }
        }
        let relative = if o.absolute { name.clone() } else { safe(io, &mut said, &name, "member names") };
        if !o.absolute && climbs(&name) {
            io.complain("tar", &format!("{name}: Member name contains '..'"));
            status = 2;
            continue;
        }
        if o.verbose > 0 {
            let line = if o.verbose > 1 { long_line(&m, o, &tz) } else { m.name.clone() };
            let _ = writeln!(io.out, "{line}");
        }
        match place.put(io, &mut said, &m, &relative, &mut archive) {
            Ok(()) => {}
            Err(Put::Bad(bad)) => break Some(bad),
            Err(Put::Said(message)) => {
                let _ = io.out.flush();
                io.complain("tar", &format!("{name}: {message}"));
                status = 2;
            }
        }
    };
    for message in place.finish() {
        let _ = io.out.flush();
        io.complain("tar", &message);
        status = 2;
    }
    let _ = io.out.flush();
    match bad {
        None => {}
        Some(Bad::NotTar) => {
            io.complain("tar", "This does not look like a tar archive");
            status = 2;
        }
        Some(Bad::Cut) => return fatal(io, "Unexpected EOF in archive"),
        Some(Bad::Io(e)) => return fatal(io, &format!("Cannot read: {}", os_error_text(&e))),
    }
    if !o.wildcards && wanted.iter().zip(&held).any(|(w, seen)| !seen && w.contains(['*', '?', '['])) {
        io.complain("tar", "Pattern matching characters used in file names");
        io.complain("tar", "Use --wildcards to enable pattern matching, or --no-wildcards to suppress this warning");
    }
    for (w, _) in wanted.iter().zip(&held).filter(|(_, seen)| !**seen) {
        io.complain("tar", &format!("{w}: Not found in archive"));
        status = 2;
    }
    if status != 0 { failed(io) } else { 0 }
}

/// Whether `pattern` matches `name`, or a folder it is in, from its start.
/// @param pattern: the pattern. @param name: the member's name.
fn fnmatch_start(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let chars: Vec<char> = name.chars().collect();
    let ends = chars.iter().enumerate().filter(|(_, c)| **c == '/').map(|(i, _)| i).chain([chars.len()]);
    ends.into_iter().any(|e| fnmatch(&pattern, &chars[..e], false))
}

/// Why a member was not put in its place.
enum Put {
    /// The archive cannot be read on.
    Bad(Bad),
    /// What to say of this member; the next one follows.
    Said(String),
}

/// Puts members in their places under a folder.
struct Place<'a> {
    o: &'a Options,
    root: PathBuf,
    /// Whether a member's mode is taken as it is, and its owner too; Windows has none to set.
    #[cfg(unix)]
    same_mode: bool,
    #[cfg(unix)]
    same_owner: bool,
    #[cfg(unix)]
    umask: u32,
    /// Links made last, so that no member is written through one: where,
    /// what it names, and its time.
    links: Vec<(PathBuf, String, Member)>,
    /// Folders whose mode and time are set last, as their files change both.
    dirs: Vec<(PathBuf, Member)>,
}

impl<'a> Place<'a> {
    /// A place to extract to.
    /// @param o: the options. @param root: the folder.
    fn new(o: &'a Options, root: PathBuf) -> Self {
        #[cfg(unix)]
        let (admin, umask) = rights();
        Self {
            o,
            root,
            #[cfg(unix)]
            same_mode: o.same_mode.unwrap_or(admin),
            #[cfg(unix)]
            same_owner: o.same_owner.unwrap_or(admin),
            #[cfg(unix)]
            umask,
            links: Vec::new(),
            dirs: Vec::new(),
        }
    }

    /// The mode a member gets.
    /// @param m: the member.
    #[cfg(unix)]
    fn mode(&self, m: &Member) -> u32 {
        if self.same_mode { m.mode } else { m.mode & 0o777 & !self.umask }
    }

    /// Makes `relative` from the member `m`, whose data `archive` holds next.
    /// @param io: the command's streams. @param said: messages written. @param m: the member. @param relative: its place. @param archive: the archive.
    fn put(&mut self, io: &mut Io, said: &mut Vec<String>, m: &Member, relative: &str, archive: &mut Archive) -> Result<(), Put> {
        // @param what: what was tried. @param e: why it failed.
        let cannot = |what: &str, e: &io::Error| Put::Said(format!("Cannot {what}: {}", os_error_text(e)));
        let path = brush_core::path_in(&self.root, Path::new(relative));
        if self.links.iter().any(|(link, ..)| path.starts_with(link) && path != *link) {
            return Err(cannot("open", &io::Error::from(io::ErrorKind::NotADirectory)));
        }
        self.links.retain(|(link, ..)| *link != path);
        if m.kind == Kind::Dir {
            std::fs::create_dir_all(&path).map_err(|e| cannot("mkdir", &e))?;
            self.dirs.push((path, m.clone()));
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| cannot("open", &e))?;
        }
        if std::fs::symlink_metadata(&path).is_ok() {
            match self.o.old {
                Old::Skip => return Ok(()),
                Old::Refuse => return Err(cannot("open", &io::Error::from(io::ErrorKind::AlreadyExists))),
                Old::Replace => crate::builtin_io::remove(&path).map_err(|e| cannot("open", &e))?,
            }
        }
        match &m.kind {
            Kind::Symlink(to) => {
                self.links.push((path, to.clone(), m.clone()));
                Ok(())
            }
            Kind::Hard(to) => {
                let to = if self.o.absolute { to.clone() } else { safe(io, said, to, "hard link targets") };
                let Some(to) = stripped(&to, self.o.strip) else { return Ok(()) };
                let from = brush_core::path_in(&self.root, Path::new(&to));
                if let Some((_, target, link)) = self.links.iter().find(|(link, ..)| *link == from) {
                    let again = (path, target.clone(), link.clone());
                    self.links.push(again);
                    return Ok(());
                }
                std::fs::hard_link(&from, &path)
                    .or_else(|_| std::fs::copy(&from, &path).map(|_| ()))
                    .map_err(|e| cannot(&format!("hard link to '{to}'"), &e))
            }
            Kind::Special(c) => Err(Put::Said(format!("Cannot make a file of type '{c}'"))),
            Kind::File | Kind::Dir => {
                let mut options = File::options();
                options.write(true).create_new(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                let mut file = options.open(&path).map_err(|e| cannot("open", &e))?;
                match archive.copy(&mut file) {
                    Ok(()) => {}
                    Err(Copy::Read(bad)) => return Err(Put::Bad(bad)),
                    Err(Copy::Write(e)) => return Err(cannot("write", &e)),
                }
                #[cfg(unix)]
                {
                    self.own(&path, m);
                    let mode = std::os::unix::fs::PermissionsExt::from_mode(self.mode(m));
                    file.set_permissions(mode).map_err(|e| cannot("change mode", &e))?;
                }
                if !self.o.touch {
                    file.set_modified(moment(m.mtime)).map_err(|e| cannot("utime", &e))?;
                }
                Ok(())
            }
        }
    }

    /// Gives `path` the member's owner, where that is asked for and allowed.
    /// @param path: the file. @param m: the member.
    #[cfg(unix)]
    fn own(&self, path: &Path, m: &Member) {
        if self.same_owner {
            // @param n: an account number.
            let id = |n: u64| u32::try_from(n).ok();
            let _ = std::os::unix::fs::lchown(path, id(m.uid), id(m.gid));
        }
    }

    /// Makes the links, then sets the folders' modes and times, the deepest
    /// first; returns what could not be done.
    fn finish(&mut self) -> Vec<String> {
        let mut trouble = Vec::new();
        for (path, to, m) in std::mem::take(&mut self.links) {
            match symlink(&to, &path) {
                Ok(()) => {
                    #[cfg(unix)]
                    self.own(&path, &m);
                    if !self.o.touch {
                        let _ = set_link_time(&path, moment(m.mtime));
                    }
                }
                Err(e) => trouble.push(format!("{}: Cannot create symlink to '{to}': {}", m.name.trim_end_matches('/'), os_error_text(&e))),
            }
        }
        for (path, m) in std::mem::take(&mut self.dirs).into_iter().rev() {
            #[cfg(unix)]
            {
                self.own(&path, &m);
                let mode = std::os::unix::fs::PermissionsExt::from_mode(self.mode(&m));
                let _ = std::fs::set_permissions(&path, mode);
            }
            if !self.o.touch {
                let _ = set_dir_time(&path, moment(m.mtime));
            }
        }
        trouble
    }
}

/// A time as the system gives it.
/// @param seconds: since 1970.
fn moment(seconds: u64) -> SystemTime {
    UNIX_EPOCH.checked_add(Duration::from_secs(seconds)).unwrap_or(UNIX_EPOCH)
}

/// Sets a folder's time.
/// @param path: the folder. @param time: the time.
pub(crate) fn set_dir_time(path: &Path, time: SystemTime) -> io::Result<()> {
    let mut options = File::options();
    #[cfg(unix)]
    options.read(true);
    #[cfg(windows)]
    {
        std::os::windows::fs::OpenOptionsExt::access_mode(&mut options, windows_sys::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES);
        std::os::windows::fs::OpenOptionsExt::custom_flags(
            &mut options,
            windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
        );
    }
    options.open(path)?.set_modified(time)
}

/// Sets the time of a link itself.
/// @param path: the link; @param time: its time.
#[cfg(unix)]
fn set_link_time(path: &Path, time: SystemTime) -> io::Result<()> {
    let name = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))?;
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    // SAFETY: zeroed is a valid `timespec`.
    let mut at: libc::timespec = unsafe { std::mem::zeroed() };
    at.tv_sec = libc::time_t::try_from(since.as_secs()).unwrap_or(0);
    at.tv_nsec = since.subsec_nanos().into();
    // SAFETY: a NUL-terminated path and two times, all read only.
    let done = unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), [at, at].as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Sets the time of a link itself.
/// @param path: the link; @param time: its time.
#[cfg(windows)]
fn set_link_time(path: &Path, time: SystemTime) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES};
    let flags = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;
    File::options().access_mode(FILE_WRITE_ATTRIBUTES).custom_flags(flags).open(path)?.set_modified(time)
}

/// Whether this process is the administrator's, and the mask of the shell that this command runs in: its thread has it.
#[cfg(unix)]
pub(crate) fn rights() -> (bool, u32) {
    let status = std::fs::read_to_string("/proc/thread-self/status").unwrap_or_default();
    let told = status.lines().find_map(|l| u32::from_str_radix(l.strip_prefix("Umask:")?.trim(), 8).ok());
    let umask = told.unwrap_or_else(|| {
        // SAFETY: sets this process's umask and puts it back.
        unsafe {
            let umask = libc::umask(0o077);
            libc::umask(umask);
            umask
        }
    });
    // SAFETY: only asks for this process's user.
    (unsafe { libc::geteuid() } == 0, umask)
}

/// Makes `path` a symbolic link to `to`; where the system does not allow that, a copy of what `to` names.
/// @param to: what it names. @param path: where to make it.
pub(crate) fn symlink(to: &str, path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(to, path);
    #[cfg(windows)]
    {
        let from = path.parent().map_or_else(|| PathBuf::from(to), |p| p.join(to));
        let native = to.replace('/', "\\");
        let dir = from.is_dir();
        let made = if dir { std::os::windows::fs::symlink_dir(&native, path) } else { std::os::windows::fs::symlink_file(&native, path) };
        made.or_else(|_| copy_all(&from, path))
    }
}

/// Copies the file or folder `from` to `to`.
/// @param from: what to copy. @param to: the copy.
#[cfg(windows)]
fn copy_all(from: &Path, to: &Path) -> io::Result<()> {
    if !from.is_dir() {
        return std::fs::copy(from, to).map(|_| ());
    }
    let names: Vec<_> = std::fs::read_dir(from)?.flatten().map(|e| e.file_name()).collect();
    std::fs::create_dir(to)?;
    names.into_iter().try_for_each(|name| copy_all(&from.join(&name), &to.join(&name)))
}

/// Where an archive being made goes, compressed on its way.
enum Sink<'a> {
    Plain(Box<dyn Write + 'a>),
    Gzip(flate2::write::GzEncoder<Box<dyn Write + 'a>>),
    Xz(Box<lzma_rust2::XzWriter<Box<dyn Write + 'a>>>),
    Bzip2(bzip2::write::BzEncoder<Box<dyn Write + 'a>>),
}

impl<'a> Sink<'a> {
    /// Packs what is written to it.
    /// @param codec: the format, if any. @param to: where to.
    fn new(codec: Option<&Codec>, to: Box<dyn Write + 'a>) -> io::Result<Self> {
        Ok(match codec.map(|c| c.name) {
            None => Self::Plain(to),
            Some("gzip") => Self::Gzip(flate2::GzBuilder::new().operating_system(3).write(to, flate2::Compression::new(6))),
            Some("xz") => Self::Xz(Box::new(lzma_rust2::XzWriter::new(to, lzma_rust2::XzOptions::with_preset(6))?)),
            Some(_) => Self::Bzip2(bzip2::write::BzEncoder::new(to, bzip2::Compression::new(9))),
        })
    }

    fn finish(self) -> io::Result<()> {
        match self {
            Self::Plain(w) => Ok(w),
            Self::Gzip(e) => e.finish(),
            Self::Xz(e) => e.finish(),
            Self::Bzip2(e) => e.finish(),
        }?
        .flush()
    }
}

impl Write for Sink<'_> {
    /// Packs bytes.
    /// @param data: the bytes.
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(w) => w.write(data),
            Self::Gzip(w) => w.write(data),
            Self::Xz(w) => w.write(data),
            Self::Bzip2(w) => w.write(data),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What is to go in an archive: each file's path and header, in order.
#[derive(Default)]
struct Gathered {
    list: Vec<(PathBuf, Member)>,
    /// Files with other names, by device and number, and the first name met.
    #[cfg(unix)]
    seen: std::collections::HashMap<(u64, u64), String>,
    trouble: Vec<String>,
}

impl Gathered {
    /// Adds the file or folder `path`, stored as `name`, and what it holds.
    /// @param o: the options. @param path: where it is. @param name: its name in the archive. @param shown: its name in messages. @param skip: the archive itself, left out.
    fn add(&mut self, o: &Options, path: &Path, name: &str, shown: &str, skip: Option<&Path>) {
        if excluded(o, shown) || skip.is_some_and(|s| s == path) {
            return;
        }
        let meta = if o.dereference { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) };
        let meta = match meta {
            Ok(m) => m,
            Err(e) => return self.trouble.push(format!("{shown}: Cannot stat: {}", os_error_text(&e))),
        };
        let mut m = describe(o, &meta, name);
        if meta.is_dir() {
            if !m.name.ends_with('/') {
                m.name.push('/');
            }
            let stored = m.name.clone();
            m.kind = Kind::Dir;
            self.list.push((path.to_owned(), m));
            let mut entries: Vec<String> = match std::fs::read_dir(path) {
                Ok(d) => d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
                Err(e) => return self.trouble.push(format!("{shown}: Cannot open: {}", os_error_text(&e))),
            };
            entries.sort();
            for entry in entries {
                let shown = format!("{}/{entry}", shown.trim_end_matches('/'));
                self.add(o, &path.join(&entry), &format!("{stored}{entry}"), &shown, skip);
            }
            return;
        }
        if meta.is_symlink() {
            match std::fs::read_link(path) {
                Ok(to) => m.kind = Kind::Symlink(to.to_string_lossy().replace('\\', "/")),
                Err(e) => return self.trouble.push(format!("{shown}: Cannot readlink: {}", os_error_text(&e))),
            }
        } else if !meta.is_file() {
            m.kind = Kind::Special('p');
        } else {
            m.size = meta.len();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() > 1 {
                match self.seen.entry((meta.dev(), meta.ino())) {
                    std::collections::hash_map::Entry::Occupied(first) => {
                        m.kind = Kind::Hard(first.get().clone());
                        m.size = 0;
                    }
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(m.name.clone());
                    }
                }
            }
        }
        self.list.push((path.to_owned(), m));
    }
}

/// The header of the file `meta` describes, stored as `name`.
/// @param o: the options. @param meta: what the system says of the file. @param name: its name in the archive.
fn describe(o: &Options, meta: &Metadata, name: &str) -> Member {
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let mut m = Member {
        name: name.to_owned(),
        kind: Kind::File,
        mode: if meta.is_dir() {
            0o755
        } else if meta.permissions().readonly() {
            0o444
        } else {
            0o644
        },
        mtime: o.set_mtime.unwrap_or(mtime),
        size: 0,
        uid: 0,
        gid: 0,
        user: "root".into(),
        group: "root".into(),
    };
    #[cfg(unix)]
    {
        let s = crate::ls::win::from_metadata(meta, true);
        m.mode = s.mode.unwrap_or(m.mode) & 0o7777;
        (m.uid, m.gid) = (s.owner_id, s.group_id);
        (m.user, m.group) = (s.owner.unwrap_or_default(), s.group.unwrap_or_default());
    }
    if let Some(uid) = o.set_uid {
        (m.uid, m.user) = (uid, if uid == 0 { "root".into() } else { String::new() });
    }
    if let Some(gid) = o.set_gid {
        (m.gid, m.group) = (gid, if gid == 0 { "root".into() } else { String::new() });
    }
    if o.numeric {
        (m.user, m.group) = (String::new(), String::new());
    }
    m.mode = o.set_mode.unwrap_or(m.mode);
    m
}

/// Writes an archive; returns the status.
/// @param io: the command's streams. @param o: the options. @param file: the archive, or `-`.
fn create(io: &mut Io, o: &Options, file: &str) -> u8 {
    if o.names.is_empty() {
        io.complain("tar", "Cowardly refusing to create an empty archive");
        let _ = writeln!(io.err, "Try 'tar --help' or 'tar --usage' for more information.");
        return 2;
    }
    let to_stdout = file == "-";
    let archive = (!to_stdout).then(|| io.path(file));
    let mut said = Vec::new();
    let mut found = Gathered::default();
    for (dir, name) in &o.names {
        let base = dir.as_deref().map_or_else(|| io.path("."), |d| io.path(d));
        let stored = if o.absolute { name.replace('\\', "/") } else { safe(io, &mut said, name, "member names") };
        found.add(o, &brush_core::path_in(&base, Path::new(name)), &stored, name, archive.as_deref());
    }
    let mut codec = o.codec;
    if o.by_suffix && codec.is_none() {
        // @param c: a format.
        let is = |c: &&&'static Codec| file.ends_with(c.suffix) || c.tar_suffixes.iter().any(|s| file.ends_with(s));
        codec = [&GZIP, &XZ, &BZIP2].iter().find(is).copied();
    }
    if o.verbose > 0 {
        let tz = io.time_zone();
        for (_, m) in &found.list {
            let line = if o.verbose > 1 { long_line(m, o, &tz) } else { m.name.clone() };
            let _ = if to_stdout { writeln!(io.err, "{line}") } else { writeln!(io.out, "{line}") };
        }
        let _ = io.out.flush();
    }
    for message in std::mem::take(&mut found.trouble) {
        io.complain("tar", &message);
        said.push(String::new());
        found.trouble.push(message);
    }
    let made = match &archive {
        Some(path) => File::create(path)
            .map_err(|e| format!("{file}: Cannot open: {}", os_error_text(&e)))
            .and_then(|f| store(&found.list, codec, Box::new(io::BufWriter::with_capacity(64 * 1024, f)))),
        None => store(&found.list, codec, Box::new(&mut io.out)),
    };
    match made {
        Err(message) => fatal(io, &message),
        Ok(messages) => {
            for message in &messages {
                io.complain("tar", message);
            }
            if messages.is_empty() && found.trouble.is_empty() { 0 } else { failed(io) }
        }
    }
}

/// Writes the archive holding `list`; returns what went wrong with single files, or as an error what stopped it.
/// @param list: the files and their headers. @param codec: how to compress. @param to: where it goes.
fn store(list: &[(PathBuf, Member)], codec: Option<&'static Codec>, to: Box<dyn Write + '_>) -> Result<Vec<String>, String> {
    // @param e: why it failed.
    let cannot = |e: io::Error| format!("Cannot write: {}", os_error_text(&e));
    let mut out = Sink::new(codec, to).map_err(cannot)?;
    let mut trouble = Vec::new();
    let mut total = 0u64;
    for (path, m) in list {
        let mut from = None;
        if m.kind == Kind::File {
            match File::open(path) {
                Ok(f) => from = Some(Watched(f).take(m.size)),
                Err(e) => {
                    trouble.push(format!("{}: Cannot open: {}", m.name, os_error_text(&e)));
                    continue;
                }
            }
        }
        put_header(&mut out, m).map_err(cannot)?;
        let mut copied = 0;
        if let Some(from) = &mut from {
            copied = io::copy(from, &mut out).map_err(cannot)?;
            if copied < m.size {
                trouble.push(format!("{}: File shrank by {} bytes; padding with zeros", m.name, m.size - copied));
            }
        }
        io::copy(&mut io::repeat(0).take(m.size - copied + padding(m.size) as u64), &mut out).map_err(cannot)?;
        let target = if let Kind::Symlink(to) | Kind::Hard(to) = &m.kind { to.len() } else { 0 };
        for length in [target, m.name.len()].into_iter().filter(|n| *n > 100) {
            total += (BLOCK + (length + 1).next_multiple_of(BLOCK)) as u64;
        }
        total += BLOCK as u64 + m.size.next_multiple_of(BLOCK as u64);
    }
    let end = (total + 2 * BLOCK as u64).next_multiple_of(RECORD) - total;
    io::copy(&mut io::repeat(0).take(end), &mut out).map_err(cannot)?;
    out.finish().map_err(cannot)?;
    Ok(trouble)
}

#[cfg(test)]
mod tests {
    use super::{Archive, Kind, Member, climbs, left_out, padding, parse, put_header, stored_name, stripped};
    use std::io::Write;

    #[test]
    fn members_stay_under_the_folder_they_are_unpacked_in() {
        for bad in ["..\\..\\x", "a/../../x", "../x", "C:..\\x", "/../x"] {
            assert!(climbs(bad), "{bad}");
        }
        assert_eq!((climbs("/abs/x"), stored_name("/abs/x")), (false, "abs/x".into()));
        assert_eq!((climbs("C:\\x\\y"), stored_name("C:\\x\\y")), (false, "x/y".into()));
        assert_eq!((climbs("d/..e/f.."), stored_name("d/..e/f..")), (false, "d/..e/f..".into()));
        assert_eq!(stored_name("../../a/b"), "a/b");
    }

    /// A member for the tests.
    /// @param name: its name. @param kind: what it is. @param size: its size.
    fn member(name: &str, kind: Kind, size: u64) -> Member {
        Member { name: name.into(), kind, mode: 0o640, mtime: 1, size, uid: 7, gid: 1 << 40, user: "u".into(), group: "g".into() }
    }

    #[test]
    fn members_read_back_as_written() {
        let long = format!("{}/f.txt", "d".repeat(120));
        let mut out = Vec::new();
        for (name, kind, data) in [
            ("d/", Kind::Dir, &b""[..]),
            ("d/a.txt", Kind::File, &b"a\n"[..]),
            (long.as_str(), Kind::File, &b"x"[..]),
            ("s", Kind::Symlink(long.clone()), &b""[..]),
            ("h", Kind::Hard("d/a.txt".into()), &b""[..]),
        ] {
            put_header(&mut out, &member(name, kind, data.len() as u64)).unwrap();
            out.write_all(data).unwrap();
            out.write_all(&vec![0; padding(data.len() as u64)]).unwrap();
        }
        out.resize(out.len() + 1024, 0);
        let mut archive = Archive::new(Box::new(out.as_slice()));
        let mut back = Vec::new();
        while let Some(m) = archive.next().unwrap() {
            let mut data = Vec::new();
            assert!(archive.copy(&mut data).is_ok());
            back.push((m, data));
        }
        let names: Vec<&str> = back.iter().map(|(m, _)| m.name.as_str()).collect();
        assert_eq!(names, ["d/", "d/a.txt", long.as_str(), "s", "h"]);
        assert_eq!((back[1].1.as_slice(), back[2].1.as_slice()), (&b"a\n"[..], &b"x"[..]));
        assert_eq!((&back[3].0.kind, &back[4].0.kind), (&Kind::Symlink(long.clone()), &Kind::Hard("d/a.txt".into())));
        let m = &back[1].0;
        assert_eq!((m.mode, m.uid, m.gid, m.user.as_str()), (0o640, 7, 1 << 40, "u"));
    }

    #[test]
    fn exclusions_match_a_name_from_any_folder_and_what_is_in_it() {
        for (pattern, name, want) in [
            ("*.o", "d/a.o", true),
            ("node_modules", "a/node_modules/b/c", true),
            ("sub/b", "d/sub/b", true),
            ("./d/a", "d/a", false),
            ("b", "d/ab", false),
        ] {
            assert_eq!(left_out(pattern, name), want, "{pattern} {name}");
        }
    }

    #[test]
    fn old_style_words_and_attached_values() {
        let o = parse(&["czf", "a.tgz", "d"]).unwrap();
        assert!(o.verbose == 0 && o.codec.is_some() && o.file.as_deref() == Some("a.tgz"));
        let o = parse(&["-xf", "a.tar", "-C", "out", "-C", "in", "--strip-components=1"]).unwrap();
        assert_eq!((o.file.as_deref(), o.directory.as_deref(), o.strip), (Some("a.tar"), Some("out/in"), 1));
        assert_eq!(stripped("a/b/c", 1).as_deref(), Some("b/c"));
        assert_eq!(stripped("a/", 1), None);
    }
}
