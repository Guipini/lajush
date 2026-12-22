//! GNU coreutils 9.12's `sort` in its `C.UTF-8` locale: text compares byte by byte, classes are ASCII-only, numbers use `.` and no thousands separator, months are `JAN`..`DEC`.
//! All input is held in memory, so `-S`, `-T`, `--batch-size` and `--compress-program` are checked and then change nothing. `-g` reads numbers as `f64`, GNU as `long double`.

mod rank;

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::OpenFile;
use brush_core::rawbytes;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher, DefaultHasher, Hasher, RandomState};
use std::io::{self, BufWriter, Read, Write};

use crate::builtin_io::{BROKEN_PIPE_STATUS, CHUNK, describe, device, gnu_quote, maybe_quote, os_error_text, quote};
use crate::getopt::{Item, Spec, argmatch, scan};
use crate::stop::{Here, Watched, caught, check as check_stop, turn};

const SPEC: Spec = Spec {
    flags: "bcCdfghimMnrRsuVz",
    valued: "koStTy",
    long: &[
        ("ignore-leading-blanks", false),
        ("check", false),
        ("compress-program", true),
        ("debug", false),
        ("dictionary-order", false),
        ("ignore-case", false),
        ("files0-from", true),
        ("general-numeric-sort", false),
        ("ignore-nonprinting", false),
        ("key", true),
        ("merge", false),
        ("month-sort", false),
        ("numeric-sort", false),
        ("human-numeric-sort", false),
        ("version-sort", false),
        ("random-sort", false),
        ("random-source", true),
        ("sort", true),
        ("output", true),
        ("reverse", false),
        ("stable", false),
        ("batch-size", true),
        ("buffer-size", true),
        ("field-separator", true),
        ("temporary-directory", true),
        ("unique", false),
        ("zero-terminated", false),
        ("parallel", true),
        ("help", false),
        ("version", false),
    ],
    optional: &["check"],
};

/// The least lines worth a thread of their own, and the most threads that GNU's uses by itself.
const SHARE: usize = 1 << 13;
const THREADS: usize = 8;

/// The status for a failure; a check that finds disorder gives 1.
const FAILURE: u8 = 2;

/// GNU's `SIZE_MAX` in a key: no field given.
const NONE: usize = usize::MAX;

const SORTS: [(&str, u8); 6] =
    [("general-numeric", b'g'), ("human-numeric", b'h'), ("month", b'M'), ("numeric", b'n'), ("random", b'R'), ("version", b'V')];

/// Long options that set a global ordering option, and its letter.
const ORDERINGS: [(&str, u8); 11] = [
    ("ignore-leading-blanks", b'b'),
    ("dictionary-order", b'd'),
    ("ignore-case", b'f'),
    ("general-numeric-sort", b'g'),
    ("human-numeric-sort", b'h'),
    ("ignore-nonprinting", b'i'),
    ("month-sort", b'M'),
    ("numeric-sort", b'n'),
    ("reverse", b'r'),
    ("random-sort", b'R'),
    ("version-sort", b'V'),
];

const CHECKS: [(&str, u8); 3] = [("quiet", b'C'), ("silent", b'C'), ("diagnose-first", b'c')];

/// Month names as `C.UTF-8` abbreviates them, in byte order.
const MONTHS: [(&[u8], i32); 12] = [
    (b"APR", 4),
    (b"AUG", 8),
    (b"DEC", 12),
    (b"FEB", 2),
    (b"JAN", 1),
    (b"JUL", 7),
    (b"JUN", 6),
    (b"MAR", 3),
    (b"MAY", 5),
    (b"NOV", 11),
    (b"OCT", 10),
    (b"SEP", 9),
];

/// Bytes a key leaves out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ignore {
    /// `-d`: all but blanks and ASCII letters and digits.
    Nondictionary,
    /// `-i`: all but printable ASCII.
    Nonprinting,
}

impl Ignore {
    fn drops(self, b: u8) -> bool {
        match self {
            Ignore::Nondictionary => !blank(b) && !b.is_ascii_alphanumeric(),
            Ignore::Nonprinting => !(0x20..=0x7e).contains(&b),
        }
    }
}

/// A sort key, as GNU's `struct keyfield`: fields and characters counted
/// from 0, [`NONE`] where not given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    sword: usize,
    schar: usize,
    eword: usize,
    echar: usize,
    skipsblanks: bool,
    skipeblanks: bool,
    ignore: Option<Ignore>,
    translate: bool,
    numeric: bool,
    general_numeric: bool,
    human_numeric: bool,
    month: bool,
    random: bool,
    version: bool,
    reverse: bool,
    traditional_used: bool,
}

impl Key {
    /// GNU's `key_init`.
    fn new() -> Self {
        Key {
            sword: 0,
            schar: 0,
            eword: NONE,
            echar: 0,
            skipsblanks: false,
            skipeblanks: false,
            ignore: None,
            translate: false,
            numeric: false,
            general_numeric: false,
            human_numeric: false,
            month: false,
            random: false,
            version: false,
            reverse: false,
            traditional_used: false,
        }
    }

    fn numeric_any(&self) -> bool {
        self.numeric || self.general_numeric || self.human_numeric
    }

    /// GNU's `default_key_compare`: no option that changes how text compares.
    fn plain(&self) -> bool {
        !(self.ignore.is_some()
            || self.translate
            || self.skipsblanks
            || self.skipeblanks
            || self.numeric_any()
            || self.month
            || self.version
            || self.random)
    }

    /// Whether it compares as text.
    fn is_text(&self) -> bool {
        !(self.numeric_any() || self.month || self.version || self.random)
    }

    /// What it keeps of its text, and how. @param text: the text.
    fn kept(self, text: &[u8]) -> impl Iterator<Item = u8> {
        let kept = text.iter().copied().filter(move |&c| !self.ignore.is_some_and(|ignore| ignore.drops(c)));
        kept.map(move |c| if self.translate { c.to_ascii_uppercase() } else { c })
    }

    /// Whether it compares its text other than as it is.
    fn alters(&self) -> bool {
        self.ignore.is_some() || self.translate
    }

    /// GNU's `key_to_opts`.
    fn opts(&self) -> String {
        let mut s = String::new();
        let flags = [
            (self.skipsblanks || self.skipeblanks, 'b'),
            (self.ignore == Some(Ignore::Nondictionary), 'd'),
            (self.translate, 'f'),
            (self.general_numeric, 'g'),
            (self.human_numeric, 'h'),
            (self.ignore == Some(Ignore::Nonprinting), 'i'),
            (self.month, 'M'),
            (self.numeric, 'n'),
            (self.random, 'R'),
            (self.reverse, 'r'),
            (self.version, 'V'),
        ];
        s.extend(flags.iter().filter(|(on, _)| *on).map(|&(_, c)| c));
        s
    }
}

/// Which end of a key a `b` applies to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Blanks {
    Start,
    End,
    Both,
}

/// GNU's `set_ordering`: applies the option letters `s` starts with,
/// returning the rest.
fn set_ordering<'a>(mut s: &'a [u8], key: &mut Key, blanks: Blanks) -> &'a [u8] {
    while let Some((&c, rest)) = s.split_first() {
        match c {
            b'b' => {
                key.skipsblanks |= blanks != Blanks::End;
                key.skipeblanks |= blanks != Blanks::Start;
            }
            b'd' => key.ignore = Some(Ignore::Nondictionary),
            b'f' => key.translate = true,
            b'g' => key.general_numeric = true,
            b'h' => key.human_numeric = true,
            b'i' => {
                if key.ignore.is_none() {
                    key.ignore = Some(Ignore::Nonprinting);
                }
            }
            b'M' => key.month = true,
            b'n' => key.numeric = true,
            b'R' => key.random = true,
            b'r' => key.reverse = true,
            b'V' => key.version = true,
            _ => return s,
        }
        s = rest;
    }
    s
}

/// Blank as GNU `sort` counts it: space, tab and newline.
fn blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n')
}

/// The byte at `i`, or NUL past the end: C string reading.
fn at(s: &[u8], i: usize) -> u8 {
    s.get(i).copied().unwrap_or(0)
}

/// `s` up to its first NUL, as a C function taking a string sees it.
fn c_str(s: &[u8]) -> &[u8] {
    memchr::memchr(0, s).map_or(s, |n| &s[..n])
}

/// How `xstrtoumax` ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Conv {
    Ok,
    Invalid,
    BadSuffix,
    Overflow,
    /// Too large, and followed by a bad suffix: GNU names the suffix.
    OverflowBadSuffix,
}

/// gnulib's `xstrtoumax` in base 10 with `valid` suffixes: the result, the
/// value and where the number (with its suffix) ends.
fn xstrtoumax(s: &[u8], valid: &[u8]) -> (Conv, u64, usize) {
    let space = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r');
    let mut p = 0;
    while space(at(s, p)) {
        p += 1;
    }
    if at(s, p) == b'-' {
        return (Conv::Invalid, 0, 0);
    }
    if at(s, p) == b'+' {
        p += 1;
    }
    let digits = p;
    let mut overflow = false;
    let mut n: u64 = 0;
    while at(s, p).is_ascii_digit() {
        match n.checked_mul(10).and_then(|n| n.checked_add(u64::from(at(s, p) - b'0'))) {
            Some(v) => n = v,
            None => overflow = true,
        }
        p += 1;
    }
    let mut end = p;
    if p == digits {
        if p < s.len() && valid.contains(&s[p]) {
            n = 1;
        } else {
            return (Conv::Invalid, 0, 0);
        }
    }
    if overflow {
        n = u64::MAX;
    }
    if end < s.len() {
        let c = s[end];
        let bad = if overflow { Conv::OverflowBadSuffix } else { Conv::BadSuffix };
        if !valid.contains(&c) {
            return (bad, n, end);
        }
        let power = match c {
            b'k' | b'K' => 1,
            b'm' | b'M' => 2,
            b'g' | b'G' => 3,
            b't' | b'T' => 4,
            b'P' => 5,
            b'E' => 6,
            b'Z' => 7,
            b'Y' => 8,
            b'R' => 9,
            b'Q' => 10,
            _ => return (bad, n, end),
        };
        for _ in 0..power {
            match n.checked_mul(1024) {
                Some(v) => n = v,
                None => {
                    overflow = true;
                    n = u64::MAX;
                }
            }
        }
        end += 1;
        if end < s.len() {
            return (if overflow { Conv::OverflowBadSuffix } else { Conv::BadSuffix }, n, end);
        }
    }
    (if overflow { Conv::Overflow } else { Conv::Ok }, n, end)
}

/// gnulib's `xstrtol_fatal` text for option `name` (`-S` or `--parallel`).
fn conv_error(conv: Conv, name: &str, value: &str) -> String {
    let v = gnu_quote(&rawbytes::encode(value));
    match conv {
        Conv::BadSuffix | Conv::OverflowBadSuffix => format!("invalid suffix in {name} argument {v}"),
        Conv::Overflow => format!("{name} argument {v} too large"),
        _ => format!("invalid {name} argument {v}"),
    }
}

/// GNU's `parse_field_count`: the count (overflow giving [`NONE`]) and the
/// rest, or `None` where no number starts.
fn field_count(s: &[u8]) -> Option<(usize, &[u8])> {
    match xstrtoumax(s, b"") {
        (Conv::Invalid, ..) => None,
        (Conv::Overflow | Conv::OverflowBadSuffix, _, end) => Some((NONE, &s[end..])),
        (_, n, end) => Some((usize::try_from(n).unwrap_or(NONE), &s[end..])),
    }
}

/// [`field_count`], with GNU's message where no number starts.
fn field_count_or<'a>(s: &'a [u8], what: &str) -> Result<(usize, &'a [u8]), String> {
    field_count(s).ok_or_else(|| format!("{what}: invalid count at start of {}", gnu_quote(s)))
}

/// A `-k` value, as GNU parses it.
fn parse_key(spec: &str) -> Result<Key, String> {
    let bytes = rawbytes::encode(spec);
    let bad = |why: &str| format!("{why}: invalid field specification {}", gnu_quote(&bytes));
    let mut key = Key::new();
    let (sword, mut s) = field_count_or(&bytes, "invalid number at field start")?;
    if sword == 0 {
        return Err(bad("field number is zero"));
    }
    key.sword = sword - 1;
    if s.first() == Some(&b'.') {
        let (schar, rest) = field_count_or(&s[1..], "invalid number after '.'")?;
        if schar == 0 {
            return Err(bad("character offset is zero"));
        }
        key.schar = schar - 1;
        s = rest;
    }
    if key.sword == 0 && key.schar == 0 {
        key.sword = NONE;
    }
    s = set_ordering(s, &mut key, Blanks::Start);
    if s.first() == Some(&b',') {
        let (eword, rest) = field_count_or(&s[1..], "invalid number after ','")?;
        if eword == 0 {
            return Err(bad("field number is zero"));
        }
        key.eword = eword - 1;
        s = rest;
        if s.first() == Some(&b'.') {
            let (echar, rest) = field_count_or(&s[1..], "invalid number after '.'")?;
            key.echar = echar;
            s = rest;
        }
        s = set_ordering(s, &mut key, Blanks::End);
    } else {
        key.eword = NONE;
        key.echar = 0;
    }
    if !s.is_empty() {
        return Err(bad("stray character in field spec"));
    }
    Ok(key)
}

/// The start of an obsolete `+POS` key, or `None` when the argument is a
/// file name instead.
fn traditional_start(arg: &str) -> Option<Key> {
    let bytes = rawbytes::encode(arg);
    let mut key = Key::new();
    let (sword, mut s) = field_count(&bytes[1..])?;
    key.sword = sword;
    if s.first() == Some(&b'.') {
        let (schar, rest) = field_count(&s[1..])?;
        key.schar = schar;
        s = rest;
    }
    if key.sword == 0 && key.schar == 0 {
        key.sword = NONE;
    }
    set_ordering(s, &mut key, Blanks::Start).is_empty().then_some(key)
}

/// An obsolete key's `-POS` end, applied to `key`.
fn traditional_end(mut key: Key, arg: &str) -> Result<Key, String> {
    let bytes = rawbytes::encode(arg);
    let (eword, mut s) = field_count_or(&bytes[1..], "invalid number after '-'")?;
    key.eword = eword;
    if s.first() == Some(&b'.') {
        let (echar, rest) = field_count_or(&s[1..], "invalid number after '.'")?;
        key.echar = echar;
        s = rest;
    }
    if key.echar == 0 && key.eword != 0 {
        key.eword -= 1;
    }
    if !set_ordering(s, &mut key, Blanks::End).is_empty() {
        return Err(format!("stray character in field spec: invalid field specification {}", gnu_quote(&bytes)));
    }
    Ok(key)
}

/// What the command line asked for, before GNU's checks that follow it.
#[derive(Debug)]
struct Options {
    gkey: Key,
    keys: Vec<Key>,
    check: Option<u8>,
    merge: bool,
    unique: bool,
    stable: bool,
    debug: bool,
    tab: Option<u8>,
    eol: u8,
    output: Option<String>,
    files: Vec<String>,
    files_from: Option<String>,
    random_source: Option<String>,
    threads: Option<usize>,
}

/// Why parsing ended without a plan.
#[derive(Debug, PartialEq, Eq)]
enum Stop {
    Help,
    Version,
    /// A message followed by the `--help` hint, and the status.
    Usage(String, u8),
    /// A message, exiting with [`FAILURE`].
    Fatal(String),
}

/// A run of arguments, or an obsolete `+POS [-POS]` key between runs.
enum Piece {
    Args(Vec<String>),
    Traditional(Result<Key, String>),
}

/// Splits `args` at obsolete keys, which GNU reads in place of option
/// scanning, and drops `-y` with what it swallows.
fn pieces(args: &[String]) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut run = Vec::new();
    let mut i = 0;
    let mut ended = false;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if ended || arg == "-" {
            run.push(arg.clone());
        } else if arg == "--" {
            ended = true;
            run.push(arg.clone());
        } else if let Some(long) = arg.strip_prefix("--") {
            run.push(arg.clone());
            if !long.contains('=') {
                let exact = SPEC.long.iter().find(|(l, _)| *l == long);
                let mut matches = SPEC.long.iter().filter(|(l, _)| l.starts_with(long));
                let found = exact.or_else(|| matches.next().filter(|_| matches.next().is_none()));
                if found.is_some_and(|(_, value)| *value) && i < args.len() {
                    run.push(args[i].clone());
                    i += 1;
                }
            }
        } else if let Some(cluster) = arg.strip_prefix('-') {
            let mut kept = String::from("-");
            let mut takes_next = false;
            for (at, c) in cluster.char_indices() {
                if !SPEC.valued.contains(c) {
                    kept.push(c);
                    continue;
                }
                let attached = &cluster[at + c.len_utf8()..];
                if c != 'y' {
                    kept.push_str(&cluster[at..]);
                    takes_next = attached.is_empty();
                } else if attached.is_empty() {
                    // GNU's `-y` swallows the next argument only if it is
                    // all digits, and needs one to be there.
                    match args.get(i) {
                        Some(next) if next.bytes().all(|b| b.is_ascii_digit()) => i += 1,
                        Some(_) => {}
                        None => kept.push('y'),
                    }
                }
                break;
            }
            if kept != "-" {
                run.push(kept);
            }
            if takes_next && i < args.len() {
                run.push(args[i].clone());
                i += 1;
            }
        } else if let Some(key) = arg.starts_with('+').then(|| traditional_start(arg)).flatten() {
            out.push(Piece::Args(std::mem::take(&mut run)));
            let end = args.get(i).filter(|n| n.as_bytes().first() == Some(&b'-') && n.as_bytes().get(1).is_some_and(u8::is_ascii_digit));
            let key = match end {
                Some(end) => {
                    i += 1;
                    traditional_end(key, end)
                }
                None => Ok(key),
            };
            out.push(Piece::Traditional(key.map(|k| Key { traditional_used: true, ..k })));
        } else {
            run.push(arg.clone());
        }
    }
    out.push(Piece::Args(run));
    out
}

/// @param args: the command line.
fn parse(args: &[String]) -> Result<Options, Stop> {
    let mut o = Options {
        gkey: Key { sword: NONE, ..Key::new() },
        keys: Vec::new(),
        check: None,
        merge: false,
        unique: false,
        stable: false,
        debug: false,
        tab: None,
        eol: b'\n',
        output: None,
        files: Vec::new(),
        files_from: None,
        random_source: None,
        threads: None,
    };
    let mut compress: Option<String> = None;
    let usage = |m: String| Stop::Usage(m, FAILURE);
    for piece in pieces(args) {
        let run = match piece {
            Piece::Traditional(key) => {
                o.keys.push(key.map_err(Stop::Fatal)?);
                continue;
            }
            Piece::Args(run) => run,
        };
        let refs: Vec<&str> = run.iter().map(String::as_str).collect();
        for item in scan(&refs, &SPEC) {
            let item = item.map_err(usage)?;
            let long_ordering = match &item {
                Item::Long(name, None) => ORDERINGS.iter().find(|(n, _)| n == name).map(|&(_, c)| c),
                _ => None,
            };
            if let Some(c) = long_ordering {
                set_ordering(&[c], &mut o.gkey, Blanks::Both);
                continue;
            }
            match item {
                Item::Operand(f) => o.files.push(f),
                Item::Short(c @ ('b' | 'd' | 'f' | 'g' | 'h' | 'i' | 'M' | 'n' | 'r' | 'R' | 'V'), _) => {
                    set_ordering(&[c as u8], &mut o.gkey, Blanks::Both);
                }
                Item::Long("sort", Some(v)) => {
                    let c = argmatch("--sort", &v, &SORTS).map_err(|m| Stop::Usage(m, 1))?;
                    set_ordering(&[c], &mut o.gkey, Blanks::Both);
                }
                item @ (Item::Short('c' | 'C', _) | Item::Long("check", _)) => {
                    let c = match item {
                        Item::Short(c, _) => c as u8,
                        Item::Long(_, Some(v)) => argmatch("--check", &v, &CHECKS).map_err(|m| Stop::Usage(m, 1))?,
                        _ => b'c',
                    };
                    if o.check.is_some_and(|k| k != c) {
                        return Err(Stop::Fatal("options '-cC' are incompatible".to_string()));
                    }
                    o.check = Some(c);
                }
                Item::Long("compress-program", Some(v)) => {
                    if compress.as_ref().is_some_and(|p| *p != v) {
                        return Err(Stop::Fatal("multiple compress programs specified".to_string()));
                    }
                    compress = Some(v);
                }
                Item::Long("debug", _) => o.debug = true,
                Item::Long("files0-from", Some(v)) => o.files_from = Some(v),
                Item::Short('k', Some(v)) | Item::Long("key", Some(v)) => o.keys.push(parse_key(&v).map_err(Stop::Fatal)?),
                Item::Short('m', _) | Item::Long("merge", _) => o.merge = true,
                Item::Long("batch-size", Some(v)) => batch_size(&v).map_err(Stop::Fatal)?,
                Item::Short('o', Some(v)) | Item::Long("output", Some(v)) => {
                    if o.output.as_ref().is_some_and(|p| *p != v) {
                        return Err(Stop::Fatal("multiple output files specified".to_string()));
                    }
                    o.output = Some(v);
                }
                Item::Long("random-source", Some(v)) => {
                    if o.random_source.as_ref().is_some_and(|p| *p != v) {
                        return Err(Stop::Fatal("multiple random sources specified".to_string()));
                    }
                    o.random_source = Some(v);
                }
                Item::Short('s', _) | Item::Long("stable", _) => o.stable = true,
                Item::Short('S', Some(v)) => buffer_size(&v, "-S").map_err(Stop::Fatal)?,
                Item::Long("buffer-size", Some(v)) => buffer_size(&v, "--buffer-size").map_err(Stop::Fatal)?,
                Item::Short('t', Some(v)) | Item::Long("field-separator", Some(v)) => {
                    let bytes = rawbytes::encode(&v);
                    let tab = match bytes.as_ref() {
                        [] => return Err(Stop::Fatal("empty tab".to_string())),
                        [one] => *one,
                        b"\\0" => 0,
                        many => return Err(Stop::Fatal(format!("multi-character tab {}", gnu_quote(many)))),
                    };
                    if o.tab.is_some_and(|t| t != tab) {
                        return Err(Stop::Fatal("incompatible tabs".to_string()));
                    }
                    o.tab = Some(tab);
                }
                Item::Short('T', _) | Item::Long("temporary-directory", _) | Item::Short('y', _) => {}
                Item::Long("parallel", Some(v)) => o.threads = Some(parallel(&v).map_err(Stop::Fatal)?),
                Item::Short('u', _) | Item::Long("unique", _) => o.unique = true,
                Item::Short('z', _) | Item::Long("zero-terminated", _) => o.eol = 0,
                Item::Long("help", _) => return Err(Stop::Help),
                Item::Long("version", _) => return Err(Stop::Version),
                other => return Err(usage(format!("unexpected option {other:?}"))),
            }
        }
    }
    Ok(o)
}

/// GNU's `specify_sort_size`: checked, then unused.
fn buffer_size(v: &str, name: &str) -> Result<(), String> {
    let s = rawbytes::encode(v);
    let (mut conv, n, end) = xstrtoumax(&s, b"EgGkKmMPQRtTYZ");
    let after_digit = end > 0 && s[end - 1].is_ascii_digit();
    if conv == Conv::Ok && after_digit && n.checked_mul(1024).is_none() {
        conv = Conv::Overflow;
    }
    if conv == Conv::BadSuffix && after_digit && end + 1 == s.len() && matches!(s[end], b'b' | b'%') {
        conv = Conv::Ok;
    }
    if conv == Conv::Ok { Ok(()) } else { Err(conv_error(conv, name, v)) }
}

/// GNU's `specify_nthreads`. @param v: the option's value. @returns the most threads to use.
fn parallel(v: &str) -> Result<usize, String> {
    match xstrtoumax(&rawbytes::encode(v), b"") {
        (Conv::Overflow, ..) => Ok(usize::MAX),
        (Conv::Ok, 0, _) => Err("number in parallel must be nonzero".to_string()),
        (Conv::Ok, threads, _) => Ok(usize::try_from(threads).unwrap_or(usize::MAX)),
        (conv, ..) => Err(conv_error(conv, "--parallel", v)),
    }
}

/// GNU's `specify_nmerge`: checked, then unused. With no temporary files
/// there is no open-file limit to stay under, only `unsigned int`'s.
fn batch_size(v: &str) -> Result<(), String> {
    let quoted = gnu_quote(&rawbytes::encode(v));
    match xstrtoumax(&rawbytes::encode(v), b"") {
        (Conv::Ok, n, _) if n < 2 => {
            Err(format!("invalid --batch-size argument {quoted}\nsort: minimum --batch-size argument is {}", gnu_quote(b"2")))
        }
        (Conv::Ok, n, _) if u32::try_from(n).is_ok() => Ok(()),
        (Conv::Ok | Conv::Overflow, ..) => Err(format!(
            "--batch-size argument {quoted} too large\nsort: maximum --batch-size argument with current rlimit is {}",
            u32::MAX
        )),
        (conv, ..) => Err(conv_error(conv, "--batch-size", v)),
    }
}

/// How lines compare: the keys (after GNU's inheritance) and the switches
/// `compare` reads.
struct Order {
    keys: Vec<Key>,
    tab: Option<u8>,
    unique: bool,
    stable: bool,
    reverse: bool,
    seed: [u8; 16],
}

/// GNU's `begfield`: where `key` starts in `line`.
fn begfield(line: &[u8], key: &Key, tab: Option<u8>) -> usize {
    let lim = line.len();
    let mut ptr = 0;
    let mut sword = key.sword;
    while ptr < lim && sword > 0 {
        sword -= 1;
        match tab {
            Some(t) => {
                ptr = memchr::memchr(t, &line[ptr..lim]).map_or(lim, |n| ptr + n);
                if ptr < lim {
                    ptr += 1;
                }
            }
            None => {
                while ptr < lim && blank(line[ptr]) {
                    ptr += 1;
                }
                while ptr < lim && !blank(line[ptr]) {
                    ptr += 1;
                }
            }
        }
    }
    if key.skipsblanks {
        while ptr < lim && blank(line[ptr]) {
            ptr += 1;
        }
    }
    if key.schar < lim - ptr { ptr + key.schar } else { lim }
}

/// GNU's `limfield`: where `key` ends in `line`.
fn limfield(line: &[u8], key: &Key, tab: Option<u8>) -> usize {
    let lim = line.len();
    let mut ptr = 0;
    let echar = key.echar;
    let mut eword = if echar == 0 { key.eword.wrapping_add(1) } else { key.eword };
    while ptr < lim && eword > 0 {
        eword -= 1;
        match tab {
            Some(t) => {
                ptr = memchr::memchr(t, &line[ptr..lim]).map_or(lim, |n| ptr + n);
                if ptr < lim && (eword > 0 || echar != 0) {
                    ptr += 1;
                }
            }
            None => {
                while ptr < lim && blank(line[ptr]) {
                    ptr += 1;
                }
                while ptr < lim && !blank(line[ptr]) {
                    ptr += 1;
                }
            }
        }
    }
    if echar != 0 {
        if key.skipeblanks {
            while ptr < lim && blank(line[ptr]) {
                ptr += 1;
            }
        }
        ptr = if echar < lim - ptr { ptr + echar } else { lim };
    }
    ptr
}

/// The part of `line` that `key` compares.
fn key_text<'a>(line: &'a [u8], key: &Key, tab: Option<u8>) -> &'a [u8] {
    let lim = if key.eword == NONE { line.len() } else { limfield(line, key, tab) };
    let beg = if key.sword == NONE {
        let mut p = 0;
        if key.skipsblanks {
            while p < lim && blank(line[p]) {
                p += 1;
            }
        }
        p
    } else {
        begfield(line, key, tab)
    };
    &line[beg..lim.max(beg)]
}

/// gnulib's `numcompare` from `strnumcmp-in.h`, with `.` as the decimal
/// point and no thousands separator: the sign of the result is what counts.
fn strnumcmp(a: &[u8], b: &[u8]) -> i32 {
    let (mut i, mut j) = (0, 0);
    let mut ta = at(a, 0);
    let mut tb = at(b, 0);
    let digit = |c: u8| c.is_ascii_digit();
    if ta == b'-' {
        loop {
            i += 1;
            ta = at(a, i);
            if ta != b'0' {
                break;
            }
        }
        if tb != b'-' {
            if ta == b'.' {
                loop {
                    i += 1;
                    ta = at(a, i);
                    if ta != b'0' {
                        break;
                    }
                }
            }
            if digit(ta) {
                return -1;
            }
            while tb == b'0' {
                j += 1;
                tb = at(b, j);
            }
            if tb == b'.' {
                loop {
                    j += 1;
                    tb = at(b, j);
                    if tb != b'0' {
                        break;
                    }
                }
            }
            return -i32::from(digit(tb));
        }
        loop {
            j += 1;
            tb = at(b, j);
            if tb != b'0' {
                break;
            }
        }
        while ta == tb && digit(ta) {
            i += 1;
            ta = at(a, i);
            j += 1;
            tb = at(b, j);
        }
        if (ta == b'.' && !digit(tb)) || (tb == b'.' && !digit(ta)) {
            return fraccompare(b, j, a, i);
        }
        let tmp = i32::from(tb) - i32::from(ta);
        let (log_a, log_b) = (digit_run(a, &mut i), digit_run(b, &mut j));
        if log_a != log_b {
            return if log_a < log_b { 1 } else { -1 };
        }
        return if log_a == 0 { 0 } else { tmp };
    }
    if tb == b'-' {
        loop {
            j += 1;
            tb = at(b, j);
            if tb != b'0' {
                break;
            }
        }
        if tb == b'.' {
            loop {
                j += 1;
                tb = at(b, j);
                if tb != b'0' {
                    break;
                }
            }
        }
        if digit(tb) {
            return 1;
        }
        while ta == b'0' {
            i += 1;
            ta = at(a, i);
        }
        if ta == b'.' {
            loop {
                i += 1;
                ta = at(a, i);
                if ta != b'0' {
                    break;
                }
            }
        }
        return i32::from(digit(ta));
    }
    while ta == b'0' {
        i += 1;
        ta = at(a, i);
    }
    while tb == b'0' {
        j += 1;
        tb = at(b, j);
    }
    while ta == tb && digit(ta) {
        i += 1;
        ta = at(a, i);
        j += 1;
        tb = at(b, j);
    }
    if (ta == b'.' && !digit(tb)) || (tb == b'.' && !digit(ta)) {
        return fraccompare(a, i, b, j);
    }
    let tmp = i32::from(ta) - i32::from(tb);
    let (log_a, log_b) = (digit_run(a, &mut i), digit_run(b, &mut j));
    if log_a != log_b {
        return if log_a < log_b { -1 } else { 1 };
    }
    if log_a == 0 { 0 } else { tmp }
}

/// How many digits start at `*i`, moving `*i` past them.
fn digit_run(s: &[u8], i: &mut usize) -> usize {
    let start = *i;
    while at(s, *i).is_ascii_digit() {
        *i += 1;
    }
    *i - start
}

/// gnulib's `fraccompare`: the fractions starting at `a[i]` and `b[j]`.
fn fraccompare(a: &[u8], mut i: usize, b: &[u8], mut j: usize) -> i32 {
    let digit = |c: u8| c.is_ascii_digit();
    let trailing = |s: &[u8], mut k: usize| {
        while at(s, k) == b'0' {
            k += 1;
        }
        i32::from(digit(at(s, k)))
    };
    if at(a, i) == b'.' && at(b, j) == b'.' {
        loop {
            i += 1;
            j += 1;
            if at(a, i) != at(b, j) {
                break;
            }
            if !digit(at(a, i)) {
                return 0;
            }
        }
        let (x, y) = (at(a, i), at(b, j));
        if digit(x) && digit(y) {
            return i32::from(x) - i32::from(y);
        }
        if digit(x) {
            return trailing(a, i);
        }
        if digit(y) {
            return -trailing(b, j);
        }
        return 0;
    }
    if at(a, i) == b'.' {
        return trailing(a, i + 1);
    }
    if at(b, j) == b'.' {
        return -trailing(b, j + 1);
    }
    0
}

/// `-h`'s order of a suffix letter.
fn unit_order(c: u8) -> i32 {
    match c {
        b'K' | b'k' => 1,
        b'M' => 2,
        b'G' => 3,
        b'T' => 4,
        b'P' => 5,
        b'E' => 6,
        b'Z' => 7,
        b'Y' => 8,
        b'R' => 9,
        b'Q' => 10,
        _ => 0,
    }
}

/// GNU's `traverse_raw_number` from `start`: the largest digit (0 when
/// none) and where the number ends.
fn traverse_raw_number(s: &[u8], start: usize) -> (u8, usize) {
    let mut p = start;
    let mut max = 0;
    let mut ch;
    loop {
        ch = at(s, p);
        p += 1;
        if !ch.is_ascii_digit() {
            break;
        }
        max = max.max(ch);
    }
    if ch == b'.' {
        loop {
            ch = at(s, p);
            p += 1;
            if !ch.is_ascii_digit() {
                break;
            }
            max = max.max(ch);
        }
    }
    (max, p - 1)
}

/// GNU's `find_unit_order`.
fn find_unit_order(s: &[u8]) -> i32 {
    let minus = at(s, 0) == b'-';
    let (max, end) = traverse_raw_number(s, usize::from(minus));
    if max > b'0' {
        let order = unit_order(at(s, end));
        if minus { -order } else { order }
    } else {
        0
    }
}

fn skip_blanks(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|&&b| blank(b)).count();
    &s[n..]
}

/// glibc's `strtold` read of the start of `s`: the value and where it ends,
/// or `None` where no number starts. Read as `f64`.
fn strtod_prefix(s: &[u8]) -> Option<(f64, usize)> {
    let mut i = 0;
    while matches!(at(s, i), b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let negative = at(s, i) == b'-';
    if matches!(at(s, i), b'-' | b'+') {
        i += 1;
    }
    let signed = |v: f64| if negative { -v } else { v };
    let lower = |k: usize| at(s, k).to_ascii_lowercase();
    let word = |k: usize, w: &[u8]| w.iter().enumerate().all(|(n, &c)| lower(k + n) == c);
    if word(i, b"inf") {
        let n = if word(i, b"infinity") { 8 } else { 3 };
        return Some((signed(f64::INFINITY), i + n));
    }
    if word(i, b"nan") {
        let mut end = i + 3;
        if at(s, end) == b'(' {
            let mut k = end + 1;
            while at(s, k).is_ascii_alphanumeric() || at(s, k) == b'_' {
                k += 1;
            }
            if at(s, k) == b')' {
                end = k + 1;
            }
        }
        return Some((signed(f64::NAN), end));
    }
    let hex = |c: u8| c.is_ascii_hexdigit();
    if at(s, i) == b'0' && lower(i + 1) == b'x' && (hex(at(s, i + 2)) || (at(s, i + 2) == b'.' && hex(at(s, i + 3)))) {
        let mut k = i + 2;
        let mut mantissa = 0f64;
        let mut exp: i64 = 0;
        while hex(at(s, k)) {
            mantissa = mantissa * 16.0 + f64::from((at(s, k) as char).to_digit(16).unwrap_or(0));
            k += 1;
        }
        if at(s, k) == b'.' {
            k += 1;
            while hex(at(s, k)) {
                mantissa = mantissa * 16.0 + f64::from((at(s, k) as char).to_digit(16).unwrap_or(0));
                exp -= 4;
                k += 1;
            }
        }
        if lower(k) == b'p' {
            let mut e = k + 1;
            let minus = at(s, e) == b'-';
            if matches!(at(s, e), b'-' | b'+') {
                e += 1;
            }
            if at(s, e).is_ascii_digit() {
                let mut p: i64 = 0;
                while at(s, e).is_ascii_digit() {
                    p = (p * 10 + i64::from(at(s, e) - b'0')).min(1 << 20);
                    e += 1;
                }
                exp += if minus { -p } else { p };
                k = e;
            }
        }
        let mut v = mantissa;
        let mut e = exp;
        while e > 1000 {
            v *= 2f64.powi(1000);
            e -= 1000;
        }
        while e < -1000 {
            v *= 2f64.powi(-1000);
            e += 1000;
        }
        return Some((signed(v * 2f64.powi(e as i32)), k));
    }
    let start = i;
    let mut k = i;
    while at(s, k).is_ascii_digit() {
        k += 1;
    }
    let mut digits = k - start;
    if at(s, k) == b'.' {
        k += 1;
        let f = k;
        while at(s, k).is_ascii_digit() {
            k += 1;
        }
        digits += k - f;
    }
    if digits == 0 {
        return None;
    }
    if lower(k) == b'e' {
        let mut e = k + 1;
        if matches!(at(s, e), b'-' | b'+') {
            e += 1;
        }
        if at(s, e).is_ascii_digit() {
            while at(s, e).is_ascii_digit() {
                e += 1;
            }
            k = e;
        }
    }
    let text = std::str::from_utf8(&s[start..k]).ok()?;
    let v: f64 = text.parse().ok()?;
    Some((signed(v), k))
}

/// GNU's `general_numcompare`.
fn general_numcompare(a: &[u8], b: &[u8]) -> Ordering {
    match (strtod_prefix(a), strtod_prefix(b)) {
        (None, None) => Ordering::Equal,
        (None, _) => Ordering::Less,
        (_, None) => Ordering::Greater,
        (Some((x, _)), Some((y, _))) => {
            if let Some(o) = x.partial_cmp(&y) {
                o
            } else if !y.is_nan() {
                Ordering::Less
            } else if !x.is_nan() {
                Ordering::Greater
            } else {
                // printf shows "-nan" and "nan"; "-nan" sorts first.
                y.is_sign_negative().cmp(&x.is_sign_negative())
            }
        }
    }
}

/// GNU's `getmonth`: the month (0 for none) and where its name ends.
fn getmonth(s: &[u8]) -> (i32, usize) {
    let mut m = 0;
    while blank(at(s, m)) {
        m += 1;
    }
    let (mut lo, mut hi) = (0, MONTHS.len());
    while lo < hi {
        let ix = (lo + hi) / 2;
        let (name, val) = MONTHS[ix];
        let mut k = 0;
        loop {
            if k == name.len() {
                return (val, m + k);
            }
            let c = at(s, m + k).to_ascii_uppercase();
            if c < name[k] {
                hi = ix;
                break;
            }
            if c > name[k] {
                lo = ix + 1;
                break;
            }
            k += 1;
        }
    }
    (0, 0)
}

/// gnulib's `order` for `verrevcmp`.
fn ver_order(s: &[u8], pos: usize) -> i32 {
    match s.get(pos) {
        None => -1,
        Some(c) if c.is_ascii_digit() => 0,
        Some(&c) if c.is_ascii_alphabetic() => i32::from(c),
        Some(&b'~') => -2,
        Some(&c) => i32::from(c) + 256,
    }
}

/// gnulib's `verrevcmp`.
fn verrevcmp(a: &[u8], b: &[u8]) -> i32 {
    let (mut i, mut j) = (0, 0);
    let digit = |s: &[u8], k: usize| s.get(k).is_some_and(u8::is_ascii_digit);
    while i < a.len() || j < b.len() {
        let mut first_diff = 0;
        while (i < a.len() && !digit(a, i)) || (j < b.len() && !digit(b, j)) {
            let (x, y) = (ver_order(a, i), ver_order(b, j));
            if x != y {
                return x - y;
            }
            i += 1;
            j += 1;
        }
        while i < a.len() && a[i] == b'0' {
            i += 1;
        }
        while j < b.len() && b[j] == b'0' {
            j += 1;
        }
        while digit(a, i) && digit(b, j) {
            if first_diff == 0 {
                first_diff = i32::from(a[i]) - i32::from(b[j]);
            }
            i += 1;
            j += 1;
        }
        if digit(a, i) {
            return 1;
        }
        if digit(b, j) {
            return -1;
        }
        if first_diff != 0 {
            return first_diff;
        }
    }
    0
}

/// gnulib's `file_prefixlen`: the length without a suffix like `.tar.gz`.
fn file_prefixlen(s: &[u8]) -> usize {
    let n = s.len();
    let mut prefixlen = 0;
    let mut i = 0;
    loop {
        if i == n {
            return prefixlen;
        }
        i += 1;
        prefixlen = i;
        while i + 1 < n && s[i] == b'.' && (s[i + 1].is_ascii_alphabetic() || s[i + 1] == b'~') {
            i += 2;
            while i < n && (s[i].is_ascii_alphanumeric() || s[i] == b'~') {
                i += 1;
            }
        }
    }
}

/// gnulib's `filenvercmp`.
pub(crate) fn filenvercmp(a: &[u8], b: &[u8]) -> i32 {
    if a.is_empty() {
        return -i32::from(!b.is_empty());
    }
    if b.is_empty() {
        return 1;
    }
    if a[0] == b'.' {
        if b[0] != b'.' {
            return -1;
        }
        let (adot, bdot) = (a.len() == 1, b.len() == 1);
        if adot {
            return -i32::from(!bdot);
        }
        if bdot {
            return 1;
        }
        let (adotdot, bdotdot) = (a == b"..", b == b"..");
        if adotdot {
            return -i32::from(!bdotdot);
        }
        if bdotdot {
            return 1;
        }
    } else if b[0] == b'.' {
        return 1;
    }
    let (ap, bp) = (file_prefixlen(a), file_prefixlen(b));
    let one_pass_only = ap == a.len() && bp == b.len();
    let result = verrevcmp(&a[..ap], &b[..bp]);
    if result != 0 || one_pass_only { result } else { verrevcmp(a, b) }
}

/// `-R` orders keys by a hash seeded for this run. @param text: a key. @param seed: the seed.
fn random_hash(text: &[u8], seed: &[u8; 16]) -> u64 {
    let mut h = DefaultHasher::new();
    h.write(seed);
    h.write(text);
    h.finish()
}

fn sign(n: i32) -> Ordering {
    n.cmp(&0)
}

/// How two texts of one key compare. @param a: one text. @param b: the other. @param key: the key. @param seed: for `-R`, where equal keys stay together.
fn compare_key(a: &[u8], b: &[u8], key: &Key, seed: &[u8; 16]) -> Ordering {
    if key.is_text() {
        return if key.alters() { key.kept(a).cmp(key.kept(b)) } else { a.cmp(b) };
    }
    let (a, b) = (altered(a, key), altered(b, key));
    if key.numeric {
        sign(strnumcmp(skip_blanks(c_str(&a)), skip_blanks(c_str(&b))))
    } else if key.general_numeric {
        general_numcompare(c_str(&a), c_str(&b))
    } else if key.human_numeric {
        let (a, b) = (skip_blanks(c_str(&a)), skip_blanks(c_str(&b)));
        find_unit_order(a).cmp(&find_unit_order(b)).then_with(|| sign(strnumcmp(a, b)))
    } else if key.month {
        getmonth(c_str(&a)).0.cmp(&getmonth(c_str(&b)).0)
    } else if key.random {
        random_hash(&a, seed).cmp(&random_hash(&b, seed)).then_with(|| a.cmp(&b))
    } else {
        sign(filenvercmp(&a, &b))
    }
}

/// @param text: a key's text. @param key: the key. @returns what the key compares of it.
fn altered<'a>(text: &'a [u8], key: &Key) -> Cow<'a, [u8]> {
    if key.alters() { key.kept(text).collect::<Vec<u8>>().into() } else { text.into() }
}

/// @param text: a key's text. @param key: the key. @param seed: for `-R`. @returns its rank, in the order of [`compare_key`].
fn rank_of(text: &[u8], key: &Key, seed: &[u8; 16]) -> u128 {
    if key.is_text() {
        if !key.alters() {
            return rank::text(text);
        }
        let mut head = [0; 16];
        let len = key.kept(text).zip(&mut head).map(|(from, to)| *to = from).count();
        return rank::text(&head[..len]);
    }
    let text = altered(text, key);
    if key.numeric {
        rank::number(skip_blanks(c_str(&text)))
    } else if key.general_numeric {
        rank::general(strtod_prefix(c_str(&text)).map(|(number, _)| number))
    } else if key.human_numeric {
        let text = skip_blanks(c_str(&text));
        rank::human(find_unit_order(text), rank::number(text))
    } else if key.month {
        rank::place(getmonth(c_str(&text)).0)
    } else if key.random {
        rank::hash(random_hash(&text, seed))
    } else {
        let class = match &*text {
            b"" => 0,
            b"." => 1,
            b".." => 2,
            [b'.', ..] => 3,
            _ => 4,
        };
        rank::version(class, &text[..file_prefixlen(&text)], ver_order)
    }
}

/// A line with what its first key compares.
struct Ranked<'a> {
    rank: u128,
    key: &'a [u8],
    line: &'a [u8],
}

impl Order {
    /// GNU's `keycompare`. @param keys: the keys. @param a: a line. @param b: another.
    fn keycompare(&self, keys: &[Key], a: &[u8], b: &[u8]) -> Ordering {
        for key in keys {
            let diff = compare_key(key_text(a, key, self.tab), key_text(b, key, self.tab), key, &self.seed);
            if diff != Ordering::Equal {
                return if key.reverse { diff.reverse() } else { diff };
            }
        }
        Ordering::Equal
    }

    /// GNU's `compare`. @param a: a line. @param b: another.
    fn compare(&self, a: &[u8], b: &[u8]) -> Ordering {
        turn();
        self.last_resort(self.keycompare(&self.keys, a, b), a, b)
    }

    /// @param diff: what the keys say. @param a: a line. @param b: another. @returns that, or how the whole lines compare where they decide.
    fn last_resort(&self, diff: Ordering, a: &[u8], b: &[u8]) -> Ordering {
        if diff != Ordering::Equal || !self.keys.is_empty() && (self.unique || self.stable) {
            return diff;
        }
        if self.reverse { b.cmp(a) } else { a.cmp(b) }
    }

    /// @param line: a line. @returns it with its first key, or itself where there is none.
    fn ranked<'a>(&self, line: &'a [u8]) -> Ranked<'a> {
        let Some(key) = self.keys.first() else { return Ranked { rank: rank::text(line), key: line, line } };
        let text = key_text(line, key, self.tab);
        Ranked { rank: rank_of(text, key, &self.seed), key: text, line }
    }

    /// [`Order::compare`] by rank first. @param a: a line. @param b: another.
    fn compare_ranked(&self, a: &Ranked, b: &Ranked) -> Ordering {
        turn();
        let by_rank = a.rank.cmp(&b.rank);
        let open = a.rank & 1 == 1;
        let Some((key, others)) = self.keys.split_first() else {
            let diff = by_rank.then_with(|| if open { a.line.cmp(b.line) } else { Ordering::Equal });
            return if self.reverse { diff.reverse() } else { diff };
        };
        let diff = by_rank.then_with(|| if open { compare_key(a.key, b.key, key, &self.seed) } else { Ordering::Equal });
        let diff = if key.reverse { diff.reverse() } else { diff };
        self.last_resort(diff.then_with(|| self.keycompare(others, a.line, b.line)), a.line, b.line)
    }

    /// Ranks and sorts lines. Those in order, or in the opposite order, are seen to be before they are shared out: halves cannot tell.
    /// @param lines: the lines, not ranked yet. @param threads: how many to use. @param here: what this thread does.
    fn sort(&self, lines: &mut [Ranked], threads: usize, here: &Here) {
        share_out(lines, threads, here, &|lines: &mut [Ranked]| lines.iter_mut().for_each(|line| *line = self.ranked(line.line)), &|_| ());
        if lines.is_sorted_by(|a, b| self.compare_ranked(a, b) != Ordering::Greater) {
            return;
        }
        if lines.is_sorted_by(|a, b| self.compare_ranked(a, b) == Ordering::Greater) {
            return lines.reverse();
        }
        // @param lines: ranked lines.
        let sort = |lines: &mut [Ranked]| lines.sort_by(|a, b| self.compare_ranked(a, b));
        share_out(lines, threads, here, &sort, &sort);
    }
}

/// Works on lines in as many parts at the same time as there are threads. @param lines: the lines. @param threads: how many to use.
/// @param here: what this thread does. @param part: the work on each part. @param join: the work on two parts that are done, together.
fn share_out<'a>(
    lines: &mut [Ranked<'a>],
    threads: usize,
    here: &Here,
    part: &(impl Fn(&mut [Ranked<'a>]) + Sync),
    join: &(impl Fn(&mut [Ranked<'a>]) + Sync),
) {
    if threads < 2 {
        return part(lines);
    }
    let (left, right) = lines.split_at_mut(lines.len() / threads * (threads / 2));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let _before = here.clone().enter();
            caught(|| share_out(left, threads / 2, here, part, join))
        });
        share_out(right, threads - threads / 2, here, part, join);
    });
    check_stop();
    join(lines);
}

/// GNU's `key_warnings`, for `--debug`.
fn key_warnings(gkey: &Key, gkey_only: bool, o: &Order) -> Vec<String> {
    let mut out = Vec::new();
    let mut ugkey = *gkey;
    let (mut basic_field, mut general_field, mut basic_span, mut general_span) = (false, false, false, false);
    for (n, key) in o.keys.iter().enumerate() {
        let keynum = n + 1;
        if key.numeric_any() {
            if key.general_numeric {
                general_field = true;
            } else {
                basic_field = true;
            }
        }
        if key.traditional_used {
            let sword = key.sword.wrapping_add(usize::from(key.sword == NONE));
            let mut old = format!("+{sword}");
            let mut new = format!("-k {}", sword + 1);
            if key.eword != NONE {
                old.push_str(&format!(" -{}", key.eword + 1));
                new.push_str(&format!(",{}", key.eword + 1 + usize::from(key.echar == NONE)));
            }
            out.push(format!("obsolescent key {} used; consider {} instead", gnu_quote(old.as_bytes()), gnu_quote(new.as_bytes())));
        }
        let zero_width = key.sword != NONE && key.eword < key.sword;
        if zero_width {
            out.push(format!("key {keynum} has zero width and will be ignored"));
        }
        let implicit_skip = key.numeric_any() || key.month;
        let line_offset = key.eword == 0 && key.echar != 0;
        if !zero_width
            && !gkey_only
            && o.tab.is_none()
            && !line_offset
            && ((!key.skipsblanks && !implicit_skip) || (!key.skipsblanks && key.schar != 0) || (!key.skipeblanks && key.echar != 0))
        {
            out.push(format!("leading blanks are significant in key {keynum}; consider also specifying 'b'"));
        }
        if !gkey_only && key.numeric_any() {
            let sword = key.sword.wrapping_add(1).max(1);
            let eword = key.eword.wrapping_add(1);
            if eword == 0 || sword < eword {
                out.push(format!("key {keynum} is numeric and spans multiple fields"));
                if key.general_numeric {
                    general_span = true;
                } else {
                    basic_span = true;
                }
            }
        }
        if ugkey.ignore.is_some() && ugkey.ignore == key.ignore {
            ugkey.ignore = None;
        }
        if ugkey.translate && key.translate {
            ugkey.translate = false;
        }
        ugkey.skipsblanks &= !key.skipsblanks;
        ugkey.skipeblanks &= !key.skipeblanks;
        ugkey.month &= !key.month;
        ugkey.numeric &= !key.numeric;
        ugkey.general_numeric &= !key.general_numeric;
        ugkey.human_numeric &= !key.human_numeric;
        ugkey.random &= !key.random;
        ugkey.version &= !key.version;
        ugkey.reverse &= !key.reverse;
    }
    // C.UTF-8 has no thousands separator, so only the decimal point and the
    // signs can be taken for a field separator.
    let mut number_locale_warned = false;
    if basic_span || general_span {
        let separator = |c: u8, what: &str| format!("field separator {} is treated as a {what} in numbers", gnu_quote(&[c]));
        match o.tab {
            Some(b'.') => {
                out.push(separator(b'.', "decimal point"));
                number_locale_warned = true;
            }
            Some(b'-') => out.push(separator(b'-', "minus sign")),
            Some(b'+') if general_span => out.push(separator(b'+', "plus sign")),
            _ => {}
        }
    }
    if (basic_field || general_field) && !number_locale_warned {
        out.push(format!("numbers use {} as a decimal point in this locale", gnu_quote(b".")));
    }
    let unique_or_stable = o.stable || o.unique;
    if !ugkey.plain() || (ugkey.reverse && unique_or_stable && !o.keys.is_empty()) {
        let mut shown = ugkey;
        if !unique_or_stable {
            shown.reverse = false;
        }
        let opts = shown.opts();
        out.push(if opts.len() == 1 { format!("option '-{opts}' is ignored") } else { format!("options '-{opts}' are ignored") });
    }
    if ugkey.reverse && !unique_or_stable && !o.keys.is_empty() {
        out.push("option '-r' only applies to last-resort comparison".to_string());
    }
    out
}

/// gnulib's `mbsnwidth` in a UTF-8 locale, plus one column per tab: how
/// wide `--debug` draws `s`.
fn debug_width(s: &[u8]) -> usize {
    let mut width = 0;
    let mut i = 0;
    while i < s.len() {
        let b = s[i];
        if b == b'\t' || (0x20..0x7f).contains(&b) {
            width += 1;
            i += 1;
        } else if b < 0x20 || b == 0x7f {
            i += 1;
        } else {
            let (n, c) = crate::utf8::step(&s[i..]);
            width += c.map_or(1, |c| usize::try_from(crate::wc::display_width(c)).unwrap_or(1));
            i += n;
        }
    }
    width
}

/// GNU's `debug_key`: the underline for `key` (the whole line for `None`).
fn debug_key(line: &[u8], key: Option<&Key>, tab: Option<u8>) -> String {
    let mut beg = 0;
    let mut lim = line.len();
    if let Some(key) = key {
        if key.sword != NONE {
            beg = begfield(line, key, tab);
        }
        if key.eword != NONE {
            lim = limfield(line, key, tab).max(beg);
        }
        if (key.skipsblanks && key.sword == NONE) || key.month || key.numeric_any() {
            let s = c_str(&line[..lim]);
            while blank(at(s, beg)) {
                beg += 1;
            }
            let mut tighter = beg;
            let rest = s.get(beg..).unwrap_or_default();
            if key.month {
                let (month, end) = getmonth(rest);
                if month != 0 {
                    tighter = beg + end;
                }
            } else if key.general_numeric {
                tighter = strtod_prefix(rest).map_or(beg, |(_, end)| beg + end);
            } else if key.numeric || key.human_numeric {
                let p = beg + usize::from(beg < lim && at(s, beg) == b'-');
                let (max, end) = traverse_raw_number(s, p);
                if max >= b'0' {
                    tighter = end + usize::from(key.human_numeric && unit_order(at(s, end)) != 0);
                }
            } else {
                tighter = lim;
            }
            lim = tighter;
        }
    }
    let (offset, width) = (debug_width(&line[..beg]), debug_width(&line[beg..lim.max(beg)]));
    let mut out = " ".repeat(offset);
    if width == 0 {
        out.push_str("^ no match for key\n");
    } else {
        out.push_str(&"_".repeat(width));
        out.push('\n');
    }
    out
}

/// Where lines go, and how.
struct Writer<'o, W> {
    out: W,
    order: &'o Order,
    eol: u8,
    debug: bool,
}

impl<W: Write> Writer<'_, W> {
    /// GNU's `write_line`.
    fn line(&mut self, line: &[u8]) -> io::Result<()> {
        if !self.debug {
            self.out.write_all(line)?;
            return self.out.write_all(&[self.eol]);
        }
        let shown: Vec<u8> = line.iter().map(|&c| if c == b'\t' { b'>' } else { c }).chain(*b"\n").collect();
        self.out.write_all(&shown)?;
        let o = self.order;
        let mut marks = String::new();
        if o.keys.is_empty() {
            marks.push_str(&debug_key(line, None, o.tab));
        } else {
            for key in &o.keys {
                marks.push_str(&debug_key(line, Some(key), o.tab));
            }
            if !(o.unique || o.stable) {
                marks.push_str(&debug_key(line, None, o.tab));
            }
        }
        self.out.write_all(marks.as_bytes())
    }
}

/// @param data: an input. @param eol: what ends a line. @returns its lines, without that.
fn lines(data: &[u8], eol: u8) -> impl Iterator<Item = &[u8]> {
    let last = data.last().is_some_and(|&b| b != eol).then_some(data.len());
    let mut start = 0;
    memchr::memchr_iter(eol, data).chain(last).map(move |end| {
        let line = &data[start..end];
        start = end + 1;
        line
    })
}

/// A failure reported as `sort: <message>`, exiting with [`FAILURE`].
struct Fatal(String);

/// Where `-o` writes.
enum Output {
    /// A file, emptied only once every input is read.
    File(File),
    /// A device name such as `/dev/null`: see [`device`].
    Device(OpenFile),
}

/// Everything `run` needs from the shell.
struct Io<'c, 'a, SE: ShellExtensions> {
    context: &'c ExecutionContext<'a, SE>,
}

impl<SE: ShellExtensions> Io<'_, '_, SE> {
    fn path(&self, name: &str) -> std::path::PathBuf {
        self.context.shell.absolute_path(name)
    }

    /// One input's bytes; `-` is standard input. @param name: the input. @param what: what to say of one that cannot be opened.
    fn read(&self, name: &str, what: &str) -> Result<Vec<u8>, Fatal> {
        let mut data = Vec::new();
        let failed = |e: io::Error| Fatal(format!("{what}: {}: {}", maybe_quote(name), os_error_text(&e)));
        if name == "-" {
            Watched(self.context.stdin()).read_to_end(&mut data).map_err(|e| Fatal(format!("read failed: -: {}", os_error_text(&e))))?;
            return Ok(data);
        }
        if let Some(file) = device(self.context, name) {
            Watched(file)
                .read_to_end(&mut data)
                .map_err(|e| Fatal(format!("read failed: {}: {}", maybe_quote(name), os_error_text(&e))))?;
            return Ok(data);
        }
        let path = self.path(name);
        if std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
            return Err(Fatal(format!("read failed: {}: Is a directory", maybe_quote(name))));
        }
        let file = File::open(&path).map_err(failed)?;
        let _ = data.try_reserve_exact(file.metadata().map_or(0, |m| usize::try_from(m.len()).unwrap_or(0)));
        Watched(file).read_to_end(&mut data).map_err(|e| Fatal(format!("read failed: {}: {}", maybe_quote(name), os_error_text(&e))))?;
        Ok(data)
    }
}

/// The NUL-separated names `--files0-from` gives.
fn files_from<SE: ShellExtensions>(io: &Io<'_, '_, SE>, from: &str, operands: &[String]) -> Result<Vec<String>, Stop> {
    if let Some(first) = operands.first() {
        return Err(Stop::Usage(format!("extra operand {}\nfile operands cannot be combined with --files0-from", quote(first)), FAILURE));
    }
    let data = io.read(from, "open failed").map_err(|Fatal(m)| Stop::Fatal(m))?;
    let mut names: Vec<&[u8]> = data.split(|&b| b == 0).collect();
    if names.last().is_some_and(|n| n.is_empty()) {
        names.pop();
    }
    if names.is_empty() {
        return Err(Stop::Fatal(format!("no input from {}", quote(from))));
    }
    let mut files = Vec::new();
    for (n, name) in names.iter().enumerate() {
        if *name == b"-" {
            return Err(Stop::Fatal(format!("when reading file names from standard input, no file name of {} allowed", quote("-"))));
        }
        if name.is_empty() {
            return Err(Stop::Fatal(format!("{}:{}: invalid zero-length file name", maybe_quote(from), n + 1)));
        }
        files.push(rawbytes::decode(name));
    }
    Ok(files)
}

/// GNU's checks after option parsing, then the work. @param context: the running command. @param o: the options. @returns the status.
fn run<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, mut o: Options) -> Result<u8, Stop> {
    let io = Io { context };
    if let Some(from) = o.files_from.clone() {
        o.files = files_from(&io, &from, &o.files)?;
    }
    let g = o.gkey;
    for key in &mut o.keys {
        if key.plain() && !key.reverse {
            key.ignore = g.ignore;
            key.translate = g.translate;
            key.skipsblanks = g.skipsblanks;
            key.skipeblanks = g.skipeblanks;
            key.month = g.month;
            key.numeric = g.numeric;
            key.general_numeric = g.general_numeric;
            key.human_numeric = g.human_numeric;
            key.version = g.version;
            key.random = g.random;
            key.reverse = g.reverse;
        }
    }
    let gkey_only = o.keys.is_empty() && !g.plain();
    if gkey_only {
        o.keys.push(g);
    }
    for key in &o.keys {
        let kinds = [key.numeric, key.general_numeric, key.human_numeric, key.month, key.version || key.random || key.ignore.is_some()];
        if kinds.iter().filter(|&&k| k).count() > 1 {
            let shown = Key { skipsblanks: false, skipeblanks: false, reverse: false, ..*key };
            return Err(Stop::Fatal(format!("options '-{}' are incompatible", shown.opts())));
        }
    }
    let mut order = Order { keys: o.keys, tab: o.tab, unique: o.unique, stable: o.stable, reverse: g.reverse, seed: [0; 16] };
    let mut err = context.stderr();
    if o.debug {
        if let Some(c) = o.check.or(o.output.as_ref().map(|_| b'o')) {
            return Err(Stop::Fatal(format!("options '-{} --debug' are incompatible", c as char)));
        }
        // lajush orders text as GNU does in its C.UTF-8 locale.
        let _ = writeln!(err, "sort: text ordering performed using 'C.UTF-8' sorting rules");
        for warning in key_warnings(&g, gkey_only, &order) {
            let _ = writeln!(err, "sort: {warning}");
        }
    }
    if order.keys.iter().any(|k| k.random) {
        order.seed = seed(&io, o.random_source.as_deref()).map_err(|Fatal(m)| Stop::Fatal(m))?;
    }
    if o.files.is_empty() {
        o.files.push("-".to_string());
    }
    if let Some(c) = o.check {
        if let Some(extra) = o.files.get(1) {
            return Err(Stop::Fatal(format!("extra operand {} not allowed with -{}", quote(extra), c as char)));
        }
        if o.output.is_some() {
            return Err(Stop::Fatal(format!("options '-{}o' are incompatible", c as char)));
        }
        return check(&io, &o.files[0], c == b'c', o.eol, &order).map_err(|Fatal(m)| Stop::Fatal(m));
    }
    for name in o.files.iter().filter(|n| *n != "-" && device(io.context, n).is_none()) {
        let path = io.path(name);
        let readable = match std::fs::metadata(&path) {
            Ok(m) if m.is_dir() => Ok(()),
            _ => File::open(&path).map(drop),
        };
        if let Err(e) = readable {
            return Err(Stop::Fatal(format!("cannot read: {}: {}", maybe_quote(name), os_error_text(&e))));
        }
    }
    let output = match &o.output {
        None => None,
        Some(name) => match device(io.context, name) {
            Some(file) => Some((name.clone(), Output::Device(file))),
            None => {
                let path = io.path(name);
                let opened = if std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
                    Err(io::Error::other("Is a directory"))
                } else {
                    OpenOptions::new().write(true).create(true).truncate(false).open(&path)
                };
                let file = opened.map_err(|e| Stop::Fatal(format!("open failed: {}: {}", maybe_quote(name), os_error_text(&e))))?;
                Some((name.clone(), Output::File(file)))
            }
        },
    };
    let read = o.files.iter().map(|name| io.read(name, "open failed")).collect::<Result<Vec<_>, _>>().map_err(|Fatal(m)| Stop::Fatal(m))?;
    let written = if o.merge {
        let inputs: Vec<Vec<_>> = read.iter().map(|data| lines(data, o.eol).collect()).collect();
        write_to(output, context, (o.eol, o.debug), &order, merge(&inputs, &order).into_iter())
    } else {
        let mut all = Vec::with_capacity(read.iter().map(|data| memchr::memchr_iter(o.eol, data).count() + 1).sum());
        all.extend(read.iter().flat_map(|data| lines(data, o.eol)).map(|line| Ranked { rank: 0, key: line, line }));
        let threads = o.threads.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from).min(THREADS));
        let threads = threads.min(all.len() / SHARE);
        order.sort(&mut all, threads, &Here::now());
        if order.unique {
            all.dedup_by(|later, kept| order.compare_ranked(kept, later) == Ordering::Equal);
        }
        write_to(output, context, (o.eol, o.debug), &order, all.iter().map(|line| line.line))
    };
    match written {
        Ok(()) => Ok(0),
        Err((_, e)) if e.kind() == io::ErrorKind::BrokenPipe => Ok(BROKEN_PIPE_STATUS),
        Err((name, e)) => Err(Stop::Fatal(format!("write failed: {}: {}", maybe_quote(&name), describe(&e)))),
    }
}

/// Writes the sorted lines; an error comes with the name of what could not be written. @param output: what `-o` names, or standard output.
/// @param context: has standard output. @param eol: ends each line; @param debug: `--debug`. @param order: how lines compare, for that. @param lines: the lines.
fn write_to<'a, SE: ShellExtensions>(
    output: Option<(String, Output)>,
    context: &ExecutionContext<'_, SE>,
    (eol, debug): (u8, bool),
    order: &Order,
    lines: impl Iterator<Item = &'a [u8]>,
) -> Result<(), (String, io::Error)> {
    match output {
        Some((name, Output::Device(file))) => {
            write_all(BufWriter::with_capacity(CHUNK, file), order, eol, false, lines).map_err(|e| (name, e))
        }
        Some((name, Output::File(file))) => {
            let result = file.set_len(0).and_then(|()| write_all(BufWriter::with_capacity(CHUNK, &file), order, eol, false, lines));
            result.map_err(|e| (name, e))
        }
        None => write_all(BufWriter::with_capacity(CHUNK, context.stdout()), order, eol, debug, lines)
            .map_err(|e| ("standard output".to_string(), e)),
    }
}

/// @param out: where to. @param order: how lines compare, for `debug`. @param eol: ends each line. @param debug: whether to mark the keys. @param lines: the lines.
fn write_all<'a, W: Write>(out: W, order: &Order, eol: u8, debug: bool, lines: impl Iterator<Item = &'a [u8]>) -> io::Result<()> {
    let mut w = Writer { out, order, eol, debug };
    for line in lines {
        w.line(line)?;
    }
    w.out.flush()
}

/// GNU's `mergefps`: repeatedly the least of each input's next line, the earlier input first on a tie; with `-u`, the first of each equal run. @param inputs: the lines of each. @param order: how they compare.
fn merge<'a>(inputs: &[Vec<&'a [u8]>], order: &Order) -> Vec<&'a [u8]> {
    let mut next = vec![0; inputs.len()];
    let mut out: Vec<&[u8]> = Vec::new();
    let mut saved: Option<&[u8]> = None;
    loop {
        let mut best: Option<(usize, &[u8])> = None;
        for (i, lines) in inputs.iter().enumerate() {
            if let Some(&line) = lines.get(next[i])
                && best.is_none_or(|(_, b)| order.compare(line, b) == Ordering::Less)
            {
                best = Some((i, line));
            }
        }
        let Some((i, line)) = best else { break };
        next[i] += 1;
        if order.unique {
            if saved.is_some_and(|s| order.compare(s, line) != Ordering::Equal) {
                out.extend(saved.take());
            }
            saved.get_or_insert(line);
        } else {
            out.push(line);
        }
    }
    out.extend(saved);
    out
}

/// GNU's `check`. @param io: reads the input. @param name: the input. @param report: whether to show the first bad line. @param eol: what ends a line. @param order: how lines compare. @returns 0 when ordered, else 1.
fn check<SE: ShellExtensions>(io: &Io<'_, '_, SE>, name: &str, report: bool, eol: u8, order: &Order) -> Result<u8, Fatal> {
    let data = io.read(name, "open failed")?;
    let worst = if order.unique { Ordering::Equal } else { Ordering::Greater };
    for (n, (a, b)) in lines(&data, eol).zip(lines(&data, eol).skip(1)).enumerate() {
        if order.compare(a, b) >= worst {
            if report {
                let mut message = format!("sort: {}:{}: disorder: ", rawbytes::lossy(name), n + 2).into_bytes();
                message.extend_from_slice(b);
                message.push(eol);
                let _ = io.context.stderr().write_all(&message);
            }
            return Ok(1);
        }
    }
    Ok(0)
}

/// The seed for `-R`: from `--random-source`'s first 16 bytes, or fresh.
fn seed<SE: ShellExtensions>(io: &Io<'_, '_, SE>, source: Option<&str>) -> Result<[u8; 16], Fatal> {
    let mut seed = [0; 16];
    let Some(name) = source else {
        let state = RandomState::new();
        seed[..8].copy_from_slice(&state.hash_one(1u8).to_le_bytes());
        seed[8..].copy_from_slice(&state.hash_one(2u8).to_le_bytes());
        return Ok(seed);
    };
    let mut file = File::open(io.path(name)).map_err(|e| Fatal(format!("open failed: {}: {}", maybe_quote(name), os_error_text(&e))))?;
    let mut got = 0;
    while got < seed.len() {
        match file.read(&mut seed[got..]) {
            Ok(0) => return Err(Fatal(format!("{}: end of file", gnu_quote(&rawbytes::encode(name))))),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Fatal(format!("{}: read error: {}", gnu_quote(&rawbytes::encode(name)), os_error_text(&e)))),
        }
    }
    Ok(seed)
}

/// The `sort` builtin.
pub struct Sort {
    args: Vec<CommandArg>,
}

impl ParseArgs for Sort {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - sort lines of text files\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

const USAGE: &str = "Usage: sort [OPTION]... [FILE]...
  or:  sort [OPTION]... --files0-from=F
Write sorted concatenation of all FILE(s) to standard output.

With no FILE, or when FILE is -, read standard input.

Mandatory arguments to long options are mandatory for short options too.
Ordering options:

  -b, --ignore-leading-blanks
         ignore leading blanks when finding sort keys in each line
  -d, --dictionary-order
         consider only blanks and alphanumeric characters
  -f, --ignore-case
         fold lower case to upper case characters
  -g, --general-numeric-sort
         compare according to general numerical value
  -i, --ignore-nonprinting
         consider only printable characters
  -M, --month-sort
         compare (unknown) < 'JAN' < ... < 'DEC'
  -h, --human-numeric-sort
         compare human readable numbers (e.g., 2K 1G)
  -n, --numeric-sort
         compare according to string numerical value;
         see full documentation for supported strings
  -R, --random-sort
         shuffle, but group identical keys.  See also shuf(1)
      --random-source=FILE
         get random bytes from FILE
  -r, --reverse
         reverse the result of comparisons
      --sort=WORD
         sort according to WORD:
           general-numeric -g, human-numeric -h, month -M,
           numeric -n, random -R, version -V
  -V, --version-sort
         natural sort of (version) numbers within text

Other options:

      --batch-size=NMERGE
         merge at most NMERGE inputs at once; for more use temp files
  -c, --check, --check=diagnose-first
         check for sorted input; do not sort
  -C, --check=quiet, --check=silent
         like -c, but do not report first bad line
      --compress-program=PROG
         compress temporaries with PROG; decompress them with PROG -d
      --debug
         annotate the part of the line used to sort,
         and warn about questionable usage to standard error
      --files0-from=F
         read input from the files specified by NUL-terminated names in file F;
         If F is -, read names from standard input
  -k, --key=KEYDEF
         sort via a key; KEYDEF gives location and type
  -m, --merge
         merge already sorted files; do not sort
  -o, --output=FILE
         write result to FILE instead of standard output
  -s, --stable
         stabilize sort by disabling last-resort comparison
  -S, --buffer-size=SIZE
         use SIZE for main memory buffer
  -t, --field-separator=SEP
         use SEP instead of non-blank to blank transition
  -T, --temporary-directory=DIR
         use DIR for temporaries, not $TMPDIR or /tmp;
         multiple options specify multiple directories
      --parallel=N
         change the number of sorts run concurrently to N
  -u, --unique
         output only the first of lines with equal keys;
         with -c, check for strict ordering
  -z, --zero-terminated
         line delimiter is NUL, not newline
      --help        display this help and exit
      --version     output version information and exit

KEYDEF is F[.C][OPTS][,F[.C][OPTS]] for start and stop position, where F is a
field number and C a character position in the field; both are origin 1, and
the stop position defaults to the line's end.  If neither -t nor -b is in
effect, characters in a field are counted from the beginning of the preceding
whitespace.  OPTS is one or more single-letter ordering options [bdfgiMhnRrV],
which override global ordering options for that key.  If no key is given, use
the entire line as the key.  Use --debug to diagnose incorrect key usage.

SIZE may be followed by the following multiplicative suffixes:
% 1% of memory, b 1, K 1024 (default), and so on for M, G, T, P, E, Z, Y, R, Q.

*** WARNING ***
The locale specified by the environment affects sort order.
Set LC_ALL=C to get the traditional sort order that uses
native byte values.
";

impl<SE: ShellExtensions> Builtin<SE> for Sort {
    type Error = brush_core::Error;

    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        // The raw text: `-t` and the keys take the bytes the shell carries.
        let args: Vec<String> = self.args.iter().map(ToString::to_string).collect();
        let result = parse(&args).and_then(|o| run(&context, o));
        let status = match result {
            Ok(status) => status,
            Err(Stop::Help) => print(&context, USAGE),
            Err(Stop::Version) => print(&context, &format!("sort (lajush) {}\n", env!("CARGO_PKG_VERSION"))),
            Err(Stop::Usage(message, status)) => {
                let _ = writeln!(context.stderr(), "sort: {message}\nTry 'sort --help' for more information.");
                status
            }
            Err(Stop::Fatal(message)) => {
                let _ = writeln!(context.stderr(), "sort: {message}");
                FAILURE
            }
        };
        Ok(ExecutionResult::new(status))
    }
}

fn print<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, text: &str) -> u8 {
    let mut out = context.stdout();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => 0,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => BROKEN_PIPE_STATUS,
        Err(e) => {
            let _ = writeln!(context.stderr(), "sort: write failed: 'standard output': {}", describe(&e));
            FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(keys: &[&str], tab: Option<u8>) -> Order {
        Order {
            keys: keys.iter().map(|k| parse_key(k).unwrap()).collect(),
            tab,
            unique: false,
            stable: false,
            reverse: false,
            seed: [0; 16],
        }
    }

    #[test]
    fn numbers_compare_as_gnu_strnumcmp() {
        let less = [("-10", "-1"), ("-1", "0"), ("0.5", "1"), (".5", "1.25"), ("1.25", "1.5"), ("9", "10"), ("-.25", "-0")];
        for (a, b) in less {
            assert!(strnumcmp(a.as_bytes(), b.as_bytes()) < 0, "{a} < {b}");
            assert!(strnumcmp(b.as_bytes(), a.as_bytes()) > 0, "{b} > {a}");
        }
        for (a, b) in [("007", "7"), ("-0", "0.0"), ("1.0", "1"), ("abc", "")] {
            assert_eq!(strnumcmp(a.as_bytes(), b.as_bytes()), 0, "{a} = {b}");
        }
    }

    /// The next of a fixed run of random numbers. @param seed: where the run is.
    fn random(seed: &mut u64) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed >> 8) as usize
    }

    #[test]
    fn a_rank_never_says_otherwise_than_the_keys() {
        let parts: [&[u8]; 25] = [
            b"0",
            b"0",
            b"00000000000",
            b"1",
            b"9",
            b"12345678901234567",
            b"99999999999999999999",
            b".",
            b".",
            b"-",
            b" ",
            b"\t",
            b"a",
            b"B",
            b"_",
            b"k",
            b"M",
            b"e",
            b"nan",
            b"inf",
            b"jan",
            b"~",
            b"..",
            b".gz",
            b"\xc3\xa9",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        let mut texts: Vec<Vec<u8>> = (0..260)
            .map(|_| (0..random(&mut seed) % 6).flat_map(|_| parts[random(&mut seed) % parts.len()].to_vec()).collect::<Vec<u8>>())
            .collect();
        for count in [254, 255, 256, 300] {
            texts.extend(["", "-", "0.", "1", "-1"].map(|start| [start.as_bytes(), &vec![b'7'; count][..]].concat()));
        }
        for options in ["", "f", "d", "i", "df", "b", "n", "g", "h", "hf", "gf", "M", "V", "Vf", "R", "Rf"] {
            let key = parse_key(&format!("1{options}")).unwrap();
            let ranks: Vec<u128> = texts.iter().map(|text| rank_of(text, &key, &[7; 16])).collect();
            for (a, rank_a) in texts.iter().zip(&ranks) {
                for (b, rank_b) in texts.iter().zip(&ranks) {
                    let (by_key, by_rank) = (compare_key(a, b, &key, &[7; 16]), rank_a.cmp(rank_b));
                    let agree = by_rank == by_key || by_rank == Ordering::Equal && rank_a & 1 == 1;
                    assert!(agree, "{options}: {:?} {:?}", String::from_utf8_lossy(a), String::from_utf8_lossy(b));
                }
            }
        }
    }

    /// Nor does the way the lines come: those already in order, or the other way round, take a shorter path.
    #[test]
    fn threads_do_not_change_the_order() {
        let mut seed = 88_172_645_463_325_252;
        let texts: Vec<Vec<u8>> =
            (0..5_000).map(|n| format!("{} word{} {n}", random(&mut seed) % 900, random(&mut seed) % 40).into_bytes()).collect();
        for (keys, unique, stable, reverse) in [
            (vec![], false, false, false),
            (vec![], true, false, true),
            (vec!["1,1n"], false, false, true),
            (vec!["1,1nr"], false, true, false),
            (vec!["2,2f"], true, false, false),
            (vec!["2,2", "1,1n"], false, true, false),
        ] {
            let order = Order { unique, stable, reverse, ..order(&keys, None) };
            let mut input: Vec<&[u8]> = texts.iter().map(Vec::as_slice).collect();
            for form in ["mixed", "in order", "in the opposite order"] {
                let mut want = input.clone();
                want.sort_by(|a, b| order.compare(a, b));
                for threads in [0, 1, 2, 3, 7, 8] {
                    let mut got: Vec<_> = input.iter().map(|&line| Ranked { rank: 0, key: line, line }).collect();
                    order.sort(&mut got, threads, &Here::now());
                    assert!(got.iter().map(|line| line.line).eq(want.iter().copied()), "{keys:?} {threads} {form}");
                }
                input = want;
                if form == "in order" {
                    input.reverse();
                }
            }
        }
    }

    #[test]
    fn keys_find_their_fields() {
        let o = order(&["2,2"], None);
        assert_eq!(key_text(b"a  b c", &o.keys[0], None), b"  b");
        let o = order(&["2b,2"], None);
        assert_eq!(key_text(b"a  b c", &o.keys[0], None), b"b");
        let o = order(&["2"], Some(b':'));
        assert_eq!(key_text(b"x:y:z", &o.keys[0], Some(b':')), b"y:z");
        let o = order(&["1.2,1.3"], None);
        assert_eq!(key_text(b"abcd", &o.keys[0], None), b"bc");
    }

    #[test]
    fn versions_compare_as_gnulib() {
        let sorted = [".", "..", ".hidden", "~a", "a~", "a", "a1", "a1.5", "a2", "a10", "z"];
        for pair in sorted.windows(2) {
            assert!(filenvercmp(pair[0].as_bytes(), pair[1].as_bytes()) < 0, "{pair:?}");
        }
    }

    #[test]
    fn general_numbers_read_as_strtold() {
        assert_eq!(strtod_prefix(b" 1.5e3x"), Some((1500.0, 6)));
        assert_eq!(strtod_prefix(b"0x1p3"), Some((8.0, 5)));
        assert_eq!(strtod_prefix(b"0x"), Some((0.0, 1)));
        assert_eq!(strtod_prefix(b"1e+"), Some((1.0, 1)));
        assert_eq!(strtod_prefix(b"infx").map(|(v, n)| (v.is_infinite(), n)), Some((true, 3)));
        assert_eq!(strtod_prefix(b"-."), None);
        assert_eq!(general_numcompare(b"-nan", b"nan"), Ordering::Less);
    }
}
