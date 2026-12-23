//! `touch` after GNU coreutils 9.12: options, messages, statuses, and going on with the next file after one that fails. See `docs/commands.md`.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};

use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};

use crate::builtin_io::{gnu_quote, os_error_text, quote, unix_error};
use crate::getopt::{Item, Spec, argmatch, scan};
use crate::tool::{Io, tool};

tool!(Touch, "touch", "change file times, or make empty files", run);

const SPEC: Spec = Spec {
    flags: "acfhm",
    valued: "drt",
    long: &[
        ("time", true),
        ("no-create", false),
        ("date", true),
        ("reference", true),
        ("no-dereference", false),
        ("help", false),
        ("version", false),
    ],
    optional: &[],
};

const USAGE: &str = "Usage: touch [OPTION]... FILE...
Update the access and modification times of each FILE to the current time.

A FILE argument that does not exist is created empty, unless -c or -h
is supplied.

A FILE argument string of - is handled specially and causes touch to
change the times of the file associated with standard output.

Mandatory arguments to long options are mandatory for short options too.
  -a
         change only the access time
  -c, --no-create
         do not create any files
  -d, --date=STRING
         parse STRING and use it instead of current time
  -f
         (ignored)
  -h, --no-dereference
         affect each symbolic link instead of any referenced file;
         useful only on systems that can change the timestamps of a symlink
  -m
         change only the modification time
  -r, --reference=FILE
         use this file's times instead of current time
  -t [[CC]YY]MMDDhhmm[.ss]
         use specified time instead of current time,
         with a date-time format that differs from -d's
      --time=WORD
         specify which time to change:
         access time (-a): 'access', 'atime', 'use';
         modification time (-m): 'modify', 'mtime'
      --help
         display this help and exit
      --version
         output version information and exit

";

/// The times `--time` and `-a`/`-m` name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    Access,
    Modification,
}

/// What a file gets for one of its times.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stamp {
    /// What it has.
    Kept,
    /// The present, which anyone who may write to the file may set.
    Now,
    At(Timestamp),
}

/// The options that change what each file gets.
struct Options {
    no_create: bool,
    no_dereference: bool,
    access: Stamp,
    modification: Stamp,
}

/// Why `touch` ends before the first file: a message, and whether it points to `--help`.
struct Refusal(String, bool);

/// Runs `touch`; returns its status.
/// @param io: the command's streams. @param args: its arguments.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let (options, files) = match read(io, args) {
        Ok(Some(read)) => read,
        Ok(None) => return 0,
        Err(Refusal(message, usage)) => {
            io.complain("touch", &message);
            if usage {
                let _ = writeln!(io.err, "Try 'touch --help' for more information.");
            }
            return 1;
        }
    };
    let mut status = 0;
    for file in &files {
        if let Err(message) = touch(io, file, &options) {
            io.complain("touch", &message);
            status = 1;
        }
    }
    status
}

/// Reads the command line; nothing if it only asked for the help or the version. `-d now` is the present itself, and not a time that happens to be the same.
/// @param io: the command's streams. @param args: its arguments.
fn read(io: &mut Io, args: &[&str]) -> Result<Option<(Options, Vec<String>)>, Refusal> {
    let (mut no_create, mut no_dereference) = (false, false);
    let (mut access, mut modification) = (false, false);
    let (mut date, mut reference, mut stamp) = (None, None, None);
    let mut files = Vec::new();
    let zone = io.time_zone();
    for item in scan(args, &SPEC) {
        match item.map_err(|message| Refusal(message, true))? {
            Item::Short('a', _) => access = true,
            Item::Short('m', _) => modification = true,
            Item::Short('c', _) | Item::Long("no-create", _) => no_create = true,
            Item::Short('h', _) | Item::Long("no-dereference", _) => no_dereference = true,
            Item::Short('d', value) | Item::Long("date", value) => date = value,
            Item::Short('r', value) | Item::Long("reference", value) => reference = value,
            Item::Short('t', value) => {
                let text = value.unwrap_or_default();
                stamp = Some(posix_time(&text, &zone).ok_or_else(|| invalid(&text))?);
            }
            Item::Long("time", value) => {
                let words = [
                    ("atime", Which::Access),
                    ("access", Which::Access),
                    ("use", Which::Access),
                    ("mtime", Which::Modification),
                    ("modify", Which::Modification),
                ];
                match argmatch("--time", &value.unwrap_or_default(), &words).map_err(|message| Refusal(message, true))? {
                    Which::Access => access = true,
                    Which::Modification => modification = true,
                }
            }
            Item::Long("help", _) => {
                let _ = io.out.write_all(USAGE.as_bytes());
                return Ok(None);
            }
            Item::Long(..) => {
                let _ = writeln!(io.out, "touch (lajush) {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            Item::Operand(file) => files.push(file),
            Item::Short(..) => {}
        }
    }
    if access == modification {
        (access, modification) = (true, true);
    }
    if stamp.is_some() && (date.is_some() || reference.is_some()) {
        return Err(Refusal("cannot specify times from more than one source".to_owned(), true));
    }
    let (atime, mtime) = match (&reference, &date) {
        (Some(file), _) => {
            let path = io.path(file);
            let meta = if no_dereference { path.symlink_metadata() } else { path.metadata() };
            // @param e: why the reference has no times.
            let failed = |e: io::Error| Refusal(format!("failed to get attributes of {}: {}", quote(file), os_error_text(&e)), false);
            let meta = meta.map_err(failed)?;
            // @param time: one of the reference's times; @param is_asked: whether the files get it.
            let given = |time: io::Result<SystemTime>, is_asked: bool| -> Result<Stamp, Refusal> {
                let time = Timestamp::try_from(time.map_err(failed)?).map_err(|e| failed(io::Error::other(e)))?;
                Ok(match date.as_ref().filter(|_| is_asked) {
                    Some(date) => Stamp::At(relative(date, time, &zone).ok_or_else(|| invalid(date))?),
                    None => Stamp::At(time),
                })
            };
            (given(meta.accessed(), access)?, given(meta.modified(), modification)?)
        }
        (None, Some(date)) => {
            let now = Timestamp::now();
            let time = relative(date, now, &zone).ok_or_else(|| invalid(date))?;
            let later = now.checked_add(Duration::from_nanos(1)).ok().filter(|_| time == now && access && modification);
            let is_now = later.is_some_and(|later| relative(date, later, &zone) == Some(later));
            let stamp = if is_now { Stamp::Now } else { Stamp::At(time) };
            (stamp, stamp)
        }
        (None, None) => {
            let stamp = stamp.map_or(Stamp::Now, Stamp::At);
            (stamp, stamp)
        }
    };
    if files.is_empty() {
        return Err(Refusal("missing file operand".to_owned(), true));
    }
    let options = Options {
        no_create,
        no_dereference,
        access: if access { atime } else { Stamp::Kept },
        modification: if modification { mtime } else { Stamp::Kept },
    };
    Ok(Some((options, files)))
}

/// @param text: what is no date.
fn invalid(text: &str) -> Refusal {
    Refusal(format!("invalid date format {}", gnu_quote(text.as_bytes())), false)
}

/// The time a text of `touch -d` or `find -newermt` means, seen from another time; an empty one is that day's beginning.
/// @param text: the text; @param from: that time; @param zone: the shell's time zone.
pub(crate) fn relative(text: &str, from: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
    let from = Zoned::new(from, zone.clone());
    let text = if text.trim().is_empty() { "00:00" } else { text };
    parse_datetime::parse_datetime_at_date(from, text).ok()?.as_zoned().map(Zoned::timestamp)
}

/// The time a `-t` stamp means, `[[CC]YY]MMDDhhmm[.ss]`; none in an hour that summer time leaves out. @param text: the stamp; @param zone: the shell's time zone.
fn posix_time(text: &str, zone: &TimeZone) -> Option<Timestamp> {
    let (date, seconds) = text.split_once('.').map_or((text, None), |(date, seconds)| (date, Some(seconds)));
    // @param text: some of the stamp.
    let is_number = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    if !matches!(date.len(), 8 | 10 | 12) || !is_number(date) || seconds.is_some_and(|s| s.len() != 2 || !is_number(s)) {
        return None;
    }
    let (year, rest) = date.split_at(date.len() - 8);
    let year: i16 = match (year.len(), year.parse()) {
        (4, Ok(year)) => year,
        (2, Ok(year @ 0..=68)) => 2000 + year,
        (2, Ok(year)) => 1900 + year,
        _ => Timestamp::now().to_zoned(zone.clone()).year(),
    };
    // @param at: which two digits.
    let pair = |at: usize| rest.get(at..at + 2)?.parse::<i8>().ok();
    let seconds: i8 = seconds.map_or(Some(0), |s| s.parse().ok()).filter(|s| *s <= 60)?;
    let time = jiff::civil::DateTime::new(year, pair(0)?, pair(2)?, pair(4)?, pair(6)?, seconds.min(59), 0).ok()?;
    let zoned = zone.to_ambiguous_zoned(time).compatible().ok()?;
    let zoned = Some(zoned).filter(|z| z.datetime() == time)?;
    zoned.timestamp().checked_add(Duration::from_secs(u64::from(seconds == 60))).ok()
}

/// Makes a file if there is none, and sets its times; returns the message if that fails.
/// @param io: the command's streams. @param name: the operand. @param options: what the file gets.
fn touch(io: &Io, name: &str, options: &Options) -> Result<(), String> {
    if name == "-" {
        let set = match io.stdout_file() {
            Err(_) if options.no_create => Ok(()),
            Err(e) => Err(e),
            Ok(file) => file.map_or(Ok(()), |file| set_times(&file, options)),
        };
        return set.map_err(|e| format!("setting times of {}: {}", quote(name), os_error_text(&e)));
    }
    let path = io.path(name);
    let opened = match options.no_create || options.no_dereference {
        true => None,
        false => Some(create(&path)),
    };
    let set = match &opened {
        Some(Ok(file)) => set_times(file, options),
        _ => set_times_of(&path, options),
    };
    let set = set.map_err(|e| unix_error(&path, e));
    match (set, opened) {
        (Ok(()), _) => Ok(()),
        (Err(e), _) if options.no_create && e.kind() == io::ErrorKind::NotFound => Ok(()),
        (Err(_), Some(Err(e))) if e.kind() != io::ErrorKind::IsADirectory && !path.is_dir() => {
            Err(format!("cannot touch {}: {}", quote(name), os_error_text(&unix_error(&path, e))))
        }
        (Err(e), _) => Err(format!("setting times of {}: {}", quote(name), os_error_text(&e))),
    }
}

/// Opens a file for writing, making it if there is none; a pipe is not waited for. @param path: the file.
fn create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK | libc::O_NOCTTY);
    options.open(path)
}

/// The two times as the system takes them. @param options: what the file gets.
#[cfg(unix)]
fn times(options: &Options) -> [libc::timespec; 2] {
    [options.access, options.modification].map(|stamp| {
        // SAFETY: zeroed is a valid `timespec`.
        let mut at: libc::timespec = unsafe { std::mem::zeroed() };
        match stamp {
            Stamp::Kept => at.tv_nsec = libc::UTIME_OMIT,
            Stamp::Now => at.tv_nsec = libc::UTIME_NOW,
            Stamp::At(time) => {
                let nanoseconds = time.as_nanosecond();
                at.tv_sec = libc::time_t::try_from(nanoseconds.div_euclid(1_000_000_000)).unwrap_or(0);
                at.tv_nsec = libc::c_long::try_from(nanoseconds.rem_euclid(1_000_000_000)).unwrap_or(0);
            }
        }
        at
    })
}

/// Sets the times of an open file. @param file: the file; @param options: what it gets.
#[cfg(unix)]
fn set_times(file: &File, options: &Options) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: an open descriptor and two times, read only.
    let done = unsafe { libc::futimens(file.as_raw_fd(), times(options).as_ptr()) };
    if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Sets the times of a file by its name, or a link's own. @param path: the file; @param options: what it gets.
#[cfg(unix)]
fn set_times_of(path: &Path, options: &Options) -> io::Result<()> {
    let name = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))?;
    let flags = if options.no_dereference { libc::AT_SYMLINK_NOFOLLOW } else { 0 };
    // SAFETY: a NUL-terminated path and two times, all read only.
    let done = unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), times(options).as_ptr(), flags) };
    if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Sets the times of an open file. @param file: the file; @param options: what it gets.
#[cfg(windows)]
fn set_times(file: &File, options: &Options) -> io::Result<()> {
    let now = SystemTime::now();
    // @param stamp: what the file gets.
    let time = |stamp: Stamp| match stamp {
        Stamp::Kept => None,
        Stamp::Now => Some(now),
        Stamp::At(time) => Some(SystemTime::from(time)),
    };
    let mut times = std::fs::FileTimes::new();
    if let Some(at) = time(options.access) {
        times = times.set_accessed(at);
    }
    if let Some(at) = time(options.modification) {
        times = times.set_modified(at);
    }
    file.set_times(times)
}

/// Sets the times of a file by its name, or a link's own; a folder and a read-only file may be opened for that alone. @param path: the file; @param options: what it gets.
#[cfg(windows)]
fn set_times_of(path: &Path, options: &Options) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES};
    let link = if options.no_dereference { FILE_FLAG_OPEN_REPARSE_POINT } else { 0 };
    let file = File::options().access_mode(FILE_WRITE_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS | link).open(path)?;
    set_times(&file, options)
}
