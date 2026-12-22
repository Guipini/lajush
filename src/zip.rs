//! `zip`: packs files into a zip archive, writing Info-ZIP's `adding:` and `updating:` lines. Options: `-r` (into folders), `-q`, `-j` (names without folders), `-0` to `-9`. A member is deflated when that makes it smaller, else stored.
//! An archive already there keeps the members not added again. No zip64, encryption or comments. Exit status: 0, 12 (nothing to add), 15 (the archive could not be written), 16 (bad arguments).

use std::io::Write;
use std::path::Path;

use flate2::Compression;
use flate2::write::DeflateEncoder;

use crate::tar::stored_name;
use crate::tool::{Io, tool};

tool!(Zip, "zip", "package files in a zip archive", run);

/// MS-DOS date and time of `moment`, in local time.
/// @param moment: instant to convert.
fn dos_stamp(moment: std::time::SystemTime) -> (u16, u16) {
    let Ok(ts) = jiff::Timestamp::try_from(moment) else { return (0x21, 0) };
    let z = ts.to_zoned(jiff::tz::TimeZone::system());
    let year = u16::try_from(z.year() - 1980).unwrap_or(0).min(127);
    // @param v: a part of the date or time.
    let part = |v: i8| u16::try_from(v).unwrap_or(0);
    ((year << 9) | (part(z.month()) << 5) | part(z.day()), (part(z.hour()) << 11) | (part(z.minute()) << 5) | (part(z.second()) / 2))
}

/// Writes to stderr after what stdout holds so far, so the two stay in order when they go to one place.
/// @param io: the command's streams. @param message: what to say.
fn say(io: &mut Io, message: &str) {
    let _ = io.out.flush();
    let _ = writeln!(io.err, "{message}");
}

struct Options {
    recurse: bool,
    quiet: bool,
    junk: bool,
    level: u32,
    archive: Option<String>,
    paths: Vec<String>,
}

/// A member to write: its name, its bytes, and its MS-DOS date and time.
struct Member {
    name: String,
    data: Vec<u8>,
    stamp: (u16, u16),
}

/// @param o: options; with `-j` a folder itself is not stored, only what it holds with `-r`. @param path: file or folder to add.
/// @param name: what it is stored as. @param out: members so far.
fn gather(o: &Options, path: &Path, name: &str, out: &mut Vec<Member>) -> std::io::Result<()> {
    let meta = std::fs::metadata(path)?;
    let stamp = dos_stamp(meta.modified().unwrap_or(std::time::UNIX_EPOCH));
    let name = name.trim_end_matches('/');
    if !meta.is_dir() {
        let shown = if o.junk { name.rsplit('/').next().unwrap_or(name) } else { name };
        out.push(Member { name: shown.to_owned(), data: std::fs::read(path)?, stamp });
        return Ok(());
    }
    if !o.junk {
        out.push(Member { name: format!("{name}/"), data: Vec::new(), stamp });
    }
    if o.recurse {
        let mut names: Vec<String> = std::fs::read_dir(path)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        for entry in names {
            gather(o, &path.join(&entry), &format!("{name}/{entry}"), out)?;
        }
    }
    Ok(())
}

/// @param args: the arguments of the command.
fn parse(args: &[&str]) -> Result<Options, String> {
    let mut o = Options { recurse: false, quiet: false, junk: false, level: 6, archive: None, paths: Vec::new() };
    for a in args {
        if a.len() > 1 && a.starts_with('-') {
            for c in a[1..].chars() {
                match c {
                    'r' => o.recurse = true,
                    'q' => o.quiet = true,
                    'j' => o.junk = true,
                    '0'..='9' => o.level = c.to_digit(10).unwrap_or(6),
                    _ => return Err(format!("zip error: Invalid command arguments (no such option: {c})")),
                }
            }
        } else if o.archive.is_none() {
            o.archive = Some((*a).to_owned());
        } else {
            o.paths.push((*a).to_owned());
        }
    }
    Ok(o)
}

/// @param data: bytes of a member. @param level: how hard to deflate, 0 for not at all.
/// @returns the method and bytes it is stored with, the smaller ones, and how Info-ZIP says so.
fn pack(data: &[u8], level: u32) -> (u16, Vec<u8>, String) {
    let deflated = (level > 0 && !data.is_empty())
        .then(|| {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(level));
            encoder.write_all(data).and_then(|()| encoder.finish()).ok()
        })
        .flatten()
        .filter(|d| d.len() < data.len());
    match deflated {
        Some(d) => {
            let saved = (data.len() - d.len()) * 100 / data.len();
            (8, d, format!("deflated {saved}%"))
        }
        None => (0, data.to_vec(), "stored 0%".to_owned()),
    }
}

/// @param members: what to store, in order. @param level: how hard to deflate. @returns the archive: its entries have no extra field
/// or comment, its directory says MS-DOS and zip 2.0 made it, with the MS-DOS attribute of a folder or of an archive for each.
fn archive_bytes(members: &[Member], level: u32) -> Vec<u8> {
    let (mut out, mut central) = (Vec::new(), Vec::new());
    for m in members {
        let (method, packed, _) = pack(&m.data, level);
        let mut crc = flate2::Crc::new();
        crc.update(&m.data);
        let offset = u32::try_from(out.len()).unwrap_or(u32::MAX);
        let flags: u16 = if m.name.is_ascii() { 0 } else { 0x0800 };
        let (date, time) = m.stamp;
        let mut common = Vec::with_capacity(26);
        common.extend_from_slice(&20u16.to_le_bytes());
        common.extend_from_slice(&flags.to_le_bytes());
        common.extend_from_slice(&method.to_le_bytes());
        common.extend_from_slice(&time.to_le_bytes());
        common.extend_from_slice(&date.to_le_bytes());
        common.extend_from_slice(&crc.sum().to_le_bytes());
        common.extend_from_slice(&u32::try_from(packed.len()).unwrap_or(u32::MAX).to_le_bytes());
        common.extend_from_slice(&u32::try_from(m.data.len()).unwrap_or(u32::MAX).to_le_bytes());
        common.extend_from_slice(&u16::try_from(m.name.len()).unwrap_or(u16::MAX).to_le_bytes());
        common.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&common);
        out.extend_from_slice(m.name.as_bytes());
        out.extend_from_slice(&packed);
        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&common);
        central.extend_from_slice(&[0; 6]);
        let external: u32 = if m.name.ends_with('/') { 0x10 } else { 0x20 };
        central.extend_from_slice(&external.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(m.name.as_bytes());
    }
    let count = u16::try_from(members.len()).unwrap_or(u16::MAX);
    let central_at = u32::try_from(out.len()).unwrap_or(u32::MAX);
    let central_len = u32::try_from(central.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_len.to_le_bytes());
    out.extend_from_slice(&central_at.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// @param io: the command's streams. @param args: its arguments. @returns the exit status.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let o = match parse(args) {
        Ok(o) => o,
        Err(message) => {
            say(io, &message);
            return 16;
        }
    };
    let Some(mut archive) = o.archive.clone() else {
        say(io, "zip error: Invalid command arguments (nothing to select from)");
        return 16;
    };
    if !archive.rsplit(['/', '\\']).next().unwrap_or(&archive).contains('.') {
        archive.push_str(".zip");
    }
    let mut added = Vec::new();
    for p in &o.paths {
        let name = stored_name(p);
        let name = name.trim_start_matches("./");
        if gather(&o, &io.path(p), name, &mut added).is_err() {
            say(io, &format!("\tzip warning: name not matched: {p}"));
        }
    }
    if added.is_empty() {
        say(io, &format!("\nzip error: Nothing to do! ({archive})"));
        return 12;
    }
    let target = io.path(&archive);
    let old = std::fs::read(&target).unwrap_or_default();
    let mut members = Vec::new();
    let mut there = Vec::new();
    for e in crate::unzip::entries(&old).unwrap_or_default() {
        there.push(e.name.clone());
        if added.iter().any(|m| m.name == e.name) {
            continue;
        }
        match crate::unzip::unpack(&old, &e) {
            Ok(data) => members.push(Member { name: e.name, data, stamp: (e.date, e.time) }),
            Err(why) => say(io, &format!("\tzip warning: {}: {why}", e.name)),
        }
    }
    for m in added {
        if !o.quiet {
            let verb = if there.contains(&m.name) { "updating" } else { "  adding" };
            let (_, _, how) = pack(&m.data, o.level);
            let _ = writeln!(io.out, "{verb}: {} ({how})", m.name);
        }
        members.push(m);
    }
    if let Err(e) = std::fs::write(&target, archive_bytes(&members, o.level)) {
        say(io, &format!("zip I/O error: {e}\nzip error: Could not create output file ({archive})"));
        return 15;
    }
    let _ = io.out.flush();
    0
}

#[cfg(test)]
mod tests {
    use super::{Member, archive_bytes};

    #[test]
    fn what_zip_writes_unzip_reads() {
        let members = [
            Member { name: "d/".into(), data: Vec::new(), stamp: (0x5b8b, 0x6e6e) },
            Member { name: "d/y.txt".into(), data: b"y\n".repeat(1000), stamp: (0x5b8b, 0x6e6e) },
        ];
        let zip = archive_bytes(&members, 6);
        let entries = crate::unzip::entries(&zip).expect("a readable archive");
        assert_eq!(entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["d/", "d/y.txt"]);
        assert_eq!(entries[1].method, 8);
        assert_eq!(crate::unzip::unpack(&zip, &entries[1]).unwrap(), b"y\n".repeat(1000));
    }
}
