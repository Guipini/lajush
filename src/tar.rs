//! `tar`: archives made, listed and unpacked in-process, as GNU tar does:
//! ustar headers (GNU `L` records for long names; pax `path` and GNU `L`
//! read back), compressed with `-z`/`-J`/`-j` (gzip, xz, bzip2) and found
//! compressed by their first bytes when read.
//!
//! Modes: `-c` (create), `-x` (extract), `-t` (list); `-f FILE` (`-` or none:
//! standard input/output), `-v`, `-C DIR`, `-O` (extract to standard output),
//! `--strip-components=N`, `--exclude=GLOB`, `-k`/`--keep-old-files`. The
//! first word may hold the letters without a `-` (`tar czf a.tgz d`).
//! Windows files have no Unix modes: folders are stored as 0755, files as
//! 0644 (0444 when read-only), owned by uid and gid 0. Links are not
//! stored. Status: 0; 2 for a fatal error (as GNU tar).

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::fnmatch::fnmatch;
use crate::gzip::{BZIP2, Codec, GZIP, XZ};
use crate::tool::{Io, tool};

tool!(Tar, "tar", "make, list and unpack archives", run);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Create,
    Extract,
    List,
}

#[derive(Default)]
struct Options {
    mode: Option<Mode>,
    file: Option<String>,
    verbose: bool,
    codec: Option<&'static Codec>,
    to_stdout: bool,
    keep_old: bool,
    strip: usize,
    excludes: Vec<String>,
    /// Operands, each with the folder (`-C`) in force when it was given.
    names: Vec<(Option<String>, String)>,
    directory: Option<String>,
}

fn parse(args: &[&str]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    // `tar czf x.tgz d`: an old-style first word.
    if let Some(first) = args.first()
        && !first.starts_with('-')
        && first.chars().all(|c| "cxtvfzJjCOk".contains(c))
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
                "verbose" => o.verbose = true,
                "gzip" | "gunzip" | "ungzip" => o.codec = Some(&GZIP),
                "xz" => o.codec = Some(&XZ),
                "bzip2" => o.codec = Some(&BZIP2),
                "directory" => o.directory = Some(take()?),
                "to-stdout" => o.to_stdout = true,
                "keep-old-files" | "skip-old-files" => o.keep_old = true,
                "strip-components" => o.strip = take()?.parse().map_err(|_| "invalid number of elements".to_owned())?,
                "exclude" => o.excludes.push(take()?),
                "no-same-owner" | "no-same-permissions" | "preserve-permissions" | "numeric-owner" | "overwrite" => {}
                _ => return Err(format!("unrecognized option '{a}'")),
            }
            continue;
        }
        let letters: Vec<char> = a[1..].chars().collect();
        let mut k = 0;
        while k < letters.len() {
            let c = letters[k];
            k += 1;
            // `f` and `C` take the rest of the word, or the next one.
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
                'C' => o.directory = Some(value()?),
                'v' => o.verbose = true,
                'z' => o.codec = Some(&GZIP),
                'J' => o.codec = Some(&XZ),
                'j' => o.codec = Some(&BZIP2),
                'O' => o.to_stdout = true,
                'k' => o.keep_old = true,
                'p' | 'o' | 'm' => {}
                _ => return Err(format!("invalid option -- '{c}'")),
            }
        }
    }
    Ok(o)
}

/// One archive member.
struct Member {
    name: String,
    dir: bool,
    mode: u32,
    mtime: u64,
    data: Vec<u8>,
    owner: String,
}

fn octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    let text = &text.as_bytes()[text.len().saturating_sub(width)..];
    field[..width].copy_from_slice(text);
    field[width] = 0;
}

/// A 512-byte header for `name`, with `flag` as its type.
fn header(name: &str, flag: u8, mode: u32, size: u64, mtime: u64) -> [u8; 512] {
    let mut h = [0u8; 512];
    let bytes = name.as_bytes();
    h[..bytes.len().min(100)].copy_from_slice(&bytes[..bytes.len().min(100)]);
    octal(&mut h[100..108], u64::from(mode));
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], size);
    octal(&mut h[136..148], mtime);
    h[156] = flag;
    h[257..263].copy_from_slice(b"ustar ");
    h[263..265].copy_from_slice(b" \0");
    h[265..269].copy_from_slice(b"root");
    h[297..301].copy_from_slice(b"root");
    h[148..156].fill(b' ');
    let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
    let text = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(text.as_bytes());
    h
}

fn pad(out: &mut Vec<u8>) {
    let rest = out.len() % 512;
    if rest != 0 {
        out.resize(out.len() + 512 - rest, 0);
    }
}

/// Adds `member` to the archive `out`, with a GNU long-name record first
/// when its name does not fit.
fn append(out: &mut Vec<u8>, member: &Member) {
    if member.name.len() > 100 {
        let mut long = member.name.as_bytes().to_vec();
        long.push(0);
        out.extend_from_slice(&header("././@LongLink", b'L', 0o644, long.len() as u64, 0));
        out.extend_from_slice(&long);
        pad(out);
    }
    let flag = if member.dir { b'5' } else { b'0' };
    out.extend_from_slice(&header(&member.name, flag, member.mode, member.data.len() as u64, member.mtime));
    out.extend_from_slice(&member.data);
    pad(out);
}

fn read_octal(field: &[u8]) -> u64 {
    let text: String = field.iter().take_while(|&&b| b != 0).map(|&b| b as char).collect();
    u64::from_str_radix(text.trim(), 8).unwrap_or(0)
}

fn text_field(field: &[u8]) -> String {
    String::from_utf8_lossy(&field[..field.iter().position(|&b| b == 0).unwrap_or(field.len())]).into_owned()
}

/// The members of an archive, in order.
fn members(data: &[u8]) -> Result<Vec<Member>, String> {
    let mut list = Vec::new();
    let mut at = 0;
    let mut long_name: Option<String> = None;
    while at + 512 <= data.len() {
        let h = &data[at..at + 512];
        if h.iter().all(|&b| b == 0) {
            break;
        }
        let stored: u64 = h[148..156].iter().take_while(|&&b| b != 0 && b != b' ').fold(0, |n, &b| n * 8 + u64::from(b.wrapping_sub(b'0')));
        let mut check = h.to_vec();
        check[148..156].fill(b' ');
        if check.iter().map(|&b| u64::from(b)).sum::<u64>() != stored {
            return Err("This does not look like a tar archive".to_owned());
        }
        let size = usize::try_from(read_octal(&h[124..136])).map_err(|_| "member too large".to_owned())?;
        let start = at + 512;
        let end = start.checked_add(size).filter(|&e| e <= data.len()).ok_or("Unexpected EOF in archive")?;
        let body = &data[start..end];
        at = start + size.div_ceil(512) * 512;
        let flag = h[156];
        match flag {
            b'L' => {
                long_name = Some(text_field(body));
                continue;
            }
            b'x' => {
                for record in String::from_utf8_lossy(body).lines() {
                    if let Some(path) = record.split_once(' ').and_then(|(_, kv)| kv.strip_prefix("path=")) {
                        long_name = Some(path.to_owned());
                    }
                }
                continue;
            }
            b'g' => continue,
            _ => {}
        }
        let prefix = text_field(&h[345..500]);
        let base = text_field(&h[..100]);
        let posix = &h[257..263] == b"ustar\0";
        let name = long_name.take().unwrap_or_else(|| if prefix.is_empty() || !posix { base } else { format!("{prefix}/{base}") });
        let owner = format!("{}/{}", text_field(&h[265..297]), text_field(&h[297..329]));
        let owner = if owner == "/" { format!("{}/{}", read_octal(&h[108..116]), read_octal(&h[116..124])) } else { owner };
        list.push(Member {
            dir: flag == b'5' || name.ends_with('/'),
            mode: u32::try_from(read_octal(&h[100..108])).unwrap_or(0o644),
            mtime: read_octal(&h[136..148]),
            data: if flag == b'0' || flag == 0 || flag == b'7' { body.to_vec() } else { Vec::new() },
            owner,
            name,
        });
    }
    Ok(list)
}

/// `name` as stored: `/` separators, no drive or leading `/`.
pub(crate) fn stored_name(name: &str) -> String {
    let name = name.replace('\\', "/");
    let name = name.split_once(':').filter(|(d, _)| d.len() == 1).map_or(name.as_str(), |(_, r)| r);
    name.trim_start_matches('/').to_owned()
}

/// Where a member goes, under the folder it is unpacked in: its stored name,
/// with `\` read as `/`; `None` when a part of it is `..`.
fn place_of(name: &str) -> Option<String> {
    let relative = stored_name(name);
    (!relative.split('/').any(|p| p == "..")).then_some(relative)
}

fn glob(pattern: &str, name: &str) -> bool {
    fnmatch(&pattern.chars().collect::<Vec<_>>(), &name.chars().collect::<Vec<_>>(), false)
}

fn excluded(o: &Options, name: &str) -> bool {
    let trimmed = name.trim_end_matches('/');
    o.excludes.iter().any(|p| glob(p, trimmed) || trimmed.rsplit('/').next().is_some_and(|base| glob(p, base)))
}

fn mtime_of(meta: &std::fs::Metadata) -> u64 {
    meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())
}

/// Adds the file or folder `path`, stored as `name`, and what it holds.
fn gather(o: &Options, path: &Path, name: &str, list: &mut Vec<Member>) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("{name}: Cannot stat: {}", crate::builtin_io::os_error_text(&e)))?;
    if excluded(o, name) {
        return Ok(());
    }
    if meta.is_dir() {
        let shown = if name.ends_with('/') || name.is_empty() { name.to_owned() } else { format!("{name}/") };
        if !shown.is_empty() {
            let owner = "0/0".to_owned();
            list.push(Member { name: shown.clone(), dir: true, mode: 0o755, mtime: mtime_of(&meta), data: Vec::new(), owner });
        }
        let mut entries: Vec<String> = std::fs::read_dir(path)
            .map_err(|e| format!("{name}: Cannot open: {}", crate::builtin_io::os_error_text(&e)))?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        for entry in entries {
            gather(o, &path.join(&entry), &format!("{shown}{entry}"), list)?;
        }
    } else {
        let data = std::fs::read(path).map_err(|e| format!("{name}: Cannot open: {}", crate::builtin_io::os_error_text(&e)))?;
        let mode = if meta.permissions().readonly() { 0o444 } else { 0o644 };
        list.push(Member { name: name.to_owned(), dir: false, mode, mtime: mtime_of(&meta), data, owner: "0/0".into() });
    }
    Ok(())
}

fn mode_text(m: &Member) -> String {
    let mut s = String::from(if m.dir { "d" } else { "-" });
    for shift in [6, 3, 0] {
        let bits = (m.mode >> shift) & 7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        s.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    s
}

/// A `tar -tv` line, as GNU tar lays it out.
/// @param m: archive member.
/// @param tz: time zone.
fn long_line(m: &Member, tz: &jiff::tz::TimeZone) -> String {
    let when = i64::try_from(m.mtime)
        .ok()
        .and_then(|s| jiff::Timestamp::from_second(s).ok())
        // @param t: member timestamp.
        .map(|t| t.to_zoned_datetime(tz.clone()).strftime("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default();
    let size = m.data.len().to_string();
    let width = 19usize.saturating_sub(m.owner.len() + 1).max(size.len());
    format!("{} {} {size:>width$} {when} {}", mode_text(m), m.owner, m.name)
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

/// Writes a file member at `path`, with its time.
fn write_member(path: &Path, m: &Member) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, &m.data)?;
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(m.mtime);
    std::fs::File::options().write(true).open(path)?.set_modified(when)
}

fn fatal(io: &mut Io, message: &str) -> u8 {
    io.complain("tar", message);
    io.complain("tar", "Error is not recoverable: exiting now");
    2
}

fn run(io: &mut Io, args: &[&str]) -> u8 {
    let o = match parse(args) {
        Ok(o) => o,
        Err(message) => {
            io.complain("tar", &message);
            let _ = writeln!(io.err, "Try 'tar --help' or 'tar --usage' for more information.");
            return 2;
        }
    };
    let Some(mode) = o.mode else {
        io.complain("tar", "You must specify one of the '-Acdtrux', '--delete' or '--test-label' options");
        let _ = writeln!(io.err, "Try 'tar --help' or 'tar --usage' for more information.");
        return 2;
    };
    let file = o.file.clone().unwrap_or_else(|| "-".to_owned());
    if mode == Mode::Create {
        return create(io, &o, &file);
    }
    let raw = if file == "-" { io.read_all("-") } else { std::fs::read(io.path(&file)) };
    let raw = match raw {
        Ok(r) => r,
        Err(e) => return fatal(io, &format!("{file}: Cannot open: {}", crate::builtin_io::os_error_text(&e))),
    };
    let codec = o.codec.or_else(|| [&GZIP, &XZ, &BZIP2].into_iter().find(|c| raw.starts_with(c.magic)));
    let data = match codec {
        Some(c) => match (c.expand)(&raw) {
            Ok(d) => d,
            Err(e) => return fatal(io, &format!("{file}: {e}")),
        },
        None => raw,
    };
    let list = match members(&data) {
        Ok(l) => l,
        Err(message) => return fatal(io, &message),
    };
    let wanted: Vec<&str> = o.names.iter().map(|(_, n)| n.trim_end_matches('/')).collect();
    let picked = |m: &Member| {
        let name = m.name.trim_end_matches('/');
        wanted.is_empty() || wanted.iter().any(|w| name == *w || name.starts_with(&format!("{w}/")))
    };
    let tz = crate::ls::time_zone(None);
    let target = o.directory.as_deref().map_or_else(|| io.path("."), |d| io.path(d));
    let mut status = 0;
    for m in list.iter().filter(|m| picked(m) && !excluded(&o, &m.name)) {
        if mode == Mode::List {
            let line = if o.verbose { long_line(m, &tz) } else { m.name.clone() };
            let _ = writeln!(io.out, "{line}");
            continue;
        }
        let Some(name) = stripped(&m.name, o.strip) else { continue };
        if o.to_stdout {
            let _ = io.out.write_all(&m.data);
            continue;
        }
        if o.verbose {
            let _ = writeln!(io.out, "{}", m.name);
        }
        let Some(relative) = place_of(&name) else {
            io.complain("tar", &format!("{name}: Member name contains '..'"));
            status = 2;
            continue;
        };
        let path = target.join(relative);
        let result = if m.dir {
            std::fs::create_dir_all(&path)
        } else if o.keep_old && path.exists() {
            Ok(())
        } else {
            write_member(&path, m)
        };
        if let Err(e) = result {
            io.complain("tar", &format!("{name}: Cannot open: {}", crate::builtin_io::os_error_text(&e)));
            status = 2;
        }
    }
    let held = |w: &str| list.iter().any(|m| m.name.trim_end_matches('/') == w || m.name.starts_with(&format!("{w}/")));
    let missing: Vec<&str> = wanted.iter().copied().filter(|w| !held(w)).collect();
    for w in &missing {
        io.complain("tar", &format!("{w}: Not found in archive"));
    }
    if !missing.is_empty() {
        io.complain("tar", "Exiting with failure status due to previous errors");
        status = 2;
    }
    status
}

fn create(io: &mut Io, o: &Options, file: &str) -> u8 {
    if o.names.is_empty() {
        return fatal(io, "Cowardly refusing to create an empty archive");
    }
    let mut list = Vec::new();
    let mut status = 0;
    for (dir, name) in &o.names {
        let base = dir.as_deref().map_or_else(|| io.path("."), |d| io.path(d));
        let path: PathBuf = base.join(name);
        let stored = stored_name(name);
        if stored != name.replace('\\', "/") {
            io.complain("tar", "Removing leading `/' from member names");
        }
        if let Err(message) = gather(o, &path, &stored, &mut list) {
            io.complain("tar", &message);
            status = 2;
        }
    }
    let mut archive = Vec::new();
    for m in &list {
        append(&mut archive, m);
    }
    archive.resize(archive.len() + 1024, 0);
    // GNU tar fills the last 10 KiB record.
    let record = 10240;
    archive.resize(archive.len().div_ceil(record) * record, 0);
    let archive = match o.codec {
        Some(c) => match (c.compress)(&archive, 6) {
            Ok(a) => a,
            Err(e) => return fatal(io, &format!("{file}: {e}")),
        },
        None => archive,
    };
    let to_stdout = file == "-";
    if o.verbose {
        for m in &list {
            let line = m.name.clone();
            let _ = if to_stdout { writeln!(io.err, "{line}") } else { writeln!(io.out, "{line}") };
        }
    }
    let written = if to_stdout { io.out.write_all(&archive) } else { std::fs::write(io.path(file), &archive) };
    if let Err(e) = written {
        return fatal(io, &format!("{file}: Cannot write: {}", crate::builtin_io::os_error_text(&e)));
    }
    if status != 0 {
        io.complain("tar", "Exiting with failure status due to previous errors");
    }
    status
}

#[cfg(test)]
mod tests {
    use super::{Member, append, members, parse, place_of, stripped};

    #[test]
    fn members_stay_under_the_folder_they_are_unpacked_in() {
        for bad in ["..\\..\\x", "a/../../x", "../x", "C:..\\x", "/../x"] {
            assert_eq!(place_of(bad), None, "{bad}");
        }
        assert_eq!(place_of("/abs/x").as_deref(), Some("abs/x"));
        assert_eq!(place_of("C:\\x\\y").as_deref(), Some("x/y"));
        assert_eq!(place_of("d/..e/f..").as_deref(), Some("d/..e/f.."));
    }

    #[test]
    fn members_read_back_as_written() {
        let mut out = Vec::new();
        let long = format!("{}/f.txt", "d".repeat(120));
        for (name, dir, data) in [("d/", true, &b""[..]), ("d/a.txt", false, &b"a\n"[..]), (long.as_str(), false, &b"x"[..])] {
            let m = Member { name: name.to_owned(), dir, mode: 0o644, mtime: 1, data: data.to_vec(), owner: "0/0".into() };
            append(&mut out, &m);
        }
        out.resize(out.len() + 1024, 0);
        let back = members(&out).unwrap();
        let names: Vec<&str> = back.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["d/", "d/a.txt", long.as_str()]);
        assert_eq!(back[1].data, b"a\n");
    }

    #[test]
    fn old_style_words_and_attached_values() {
        let o = parse(&["czf", "a.tgz", "d"]).unwrap();
        assert!(!o.verbose && o.codec.is_some() && o.file.as_deref() == Some("a.tgz"));
        let o = parse(&["-xf", "a.tar", "-C", "out", "--strip-components=1"]).unwrap();
        assert_eq!((o.file.as_deref(), o.directory.as_deref(), o.strip), (Some("a.tar"), Some("out"), 1));
        assert_eq!(stripped("a/b/c", 1).as_deref(), Some("b/c"));
        assert_eq!(stripped("a/", 1), None);
    }
}
