//! What `fd` looks at to choose an entry: its name, kind, size, times and owner.

use std::ffi::OsStr;
use std::fs::{FileType, Metadata};
use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use memchr::memmem::Finder;
use regex_automata::meta::Regex;
use regex_automata::util::syntax;
use regex_syntax::ast::{Ast, ClassSetItem, Visitor};
use regex_syntax::hir::{Hir, HirKind, Look};

use super::flags::{Kind, Options};

/// What a name must match: every one of the patterns.
pub(super) enum Names {
    Any,
    Regex(Vec<Regex>),
    Fixed(Vec<Finder<'static>>),
    Exact(Vec<String>),
    Glob(GlobSet),
}

impl Names {
    /// @param o: what is asked for. @returns what the patterns say, or what is wrong with one.
    pub(super) fn new(o: &Options) -> Result<Self, String> {
        let patterns = &o.patterns;
        if patterns.is_empty() || (o.kind != Kind::Exact && patterns.len() == 1 && patterns[0].is_empty()) {
            return Ok(Self::Any);
        }
        let ignore_case = o.ignore_case || !(o.case_sensitive || patterns.iter().any(|pattern| has_capital(o.kind, pattern)));
        // @param text: a pattern.
        let regex = |text: &str| {
            let how = syntax::Config::new().case_insensitive(ignore_case).dot_matches_new_line(true).utf8(false);
            let regex = Regex::builder().configure(Regex::config().utf8_empty(false)).syntax(how).build(text);
            regex.map_err(|e| {
                let why = e.syntax_error().map_or_else(|| e.to_string(), ToString::to_string);
                format!(
                    "{why}\n\nNote: You can search for literal substrings with '--fixed-strings' or literal strings with '--exact' options \
                     (instead of a regular expression). Alternatively, you can also use the '--glob' option to match on a glob pattern."
                )
            })
        };
        // @param text: makes a regular expression of a pattern.
        let all = |text: &dyn Fn(&str) -> String| patterns.iter().map(|p| regex(&text(p))).collect::<Result<_, _>>().map(Self::Regex);
        match o.kind {
            Kind::Regex => all(&str::to_owned),
            Kind::Fixed if ignore_case => all(&regex_syntax::escape),
            Kind::Exact if ignore_case => all(&|text| format!("^{}$", regex_syntax::escape(text))),
            Kind::Fixed => Ok(Self::Fixed(patterns.iter().map(|text| Finder::new(text).into_owned()).collect())),
            Kind::Exact => Ok(Self::Exact(patterns.clone())),
            Kind::Glob => {
                let mut globs = GlobSetBuilder::new();
                for pattern in patterns {
                    let glob = GlobBuilder::new(pattern).literal_separator(true).case_insensitive(ignore_case).build();
                    globs.add(glob.map_err(|e| e.to_string())?);
                }
                globs.build().map(Self::Glob).map_err(|e| e.to_string())
            }
        }
    }

    /// @param name: a name, or a whole path.
    fn matches(&self, name: &OsStr) -> bool {
        let bytes = name.as_encoded_bytes();
        match self {
            Self::Any => true,
            Self::Regex(all) => all.iter().all(|regex| regex.is_match(bytes)),
            Self::Fixed(all) => all.iter().all(|finder| finder.find(bytes).is_some()),
            Self::Exact(all) => all.iter().all(|text| text.as_bytes() == bytes),
            Self::Glob(globs) => globs.matches_all(name),
        }
    }
}

/// Whether a pattern has a capital letter of its own, not only one an escape such as `\W` has. @param kind: what it is. @param pattern: the pattern.
fn has_capital(kind: Kind, pattern: &str) -> bool {
    if kind != Kind::Regex {
        return pattern.chars().any(char::is_uppercase);
    }
    let ast = regex_syntax::ast::parse::Parser::new().parse(pattern);
    ast.is_ok_and(|ast| regex_syntax::ast::visit(&ast, Capitals(false)).unwrap_or(false))
}

/// Looks for capital letters in a regex.
struct Capitals(bool);

impl Visitor for Capitals {
    type Output = bool;
    type Err = std::convert::Infallible;

    fn finish(self) -> Result<bool, Self::Err> {
        Ok(self.0)
    }

    /// @param ast: a part of the regex.
    fn visit_pre(&mut self, ast: &Ast) -> Result<(), Self::Err> {
        self.0 |= matches!(ast, Ast::Literal(literal) if literal.c.is_uppercase());
        Ok(())
    }

    /// @param item: a part of a class.
    fn visit_class_set_item_pre(&mut self, item: &ClassSetItem) -> Result<(), Self::Err> {
        self.0 |= match item {
            ClassSetItem::Literal(literal) => literal.c.is_uppercase(),
            ClassSetItem::Range(range) => range.start.c.is_uppercase() || range.end.c.is_uppercase(),
            _ => false,
        };
        Ok(())
    }
}

/// Whether a pattern can only match hidden names, for it begins with a dot. @param kind: what it is. @param pattern: the pattern.
pub(super) fn wants_dot(kind: Kind, pattern: &str) -> bool {
    match kind {
        Kind::Fixed => false,
        Kind::Glob | Kind::Exact => pattern.starts_with('.'),
        Kind::Regex => {
            let hir = regex_syntax::ParserBuilder::new().utf8(false).build().parse(pattern);
            let Ok(HirKind::Concat(parts)) = hir.map(Hir::into_kind) else { return false };
            // @param part: a part of a pattern.
            let dot = |part: &Hir| matches!(part.kind(), HirKind::Literal(text) if text.0.starts_with(b"."));
            parts.first().is_some_and(|part| *part.kind() == HirKind::Look(Look::Start)) && parts.get(1).is_some_and(dot)
        }
    }
}

/// The kinds of entries that `-t` names.
#[derive(Default, Debug)]
pub(super) struct Types {
    file: bool,
    folder: bool,
    link: bool,
    block: bool,
    char: bool,
    socket: bool,
    pipe: bool,
    executable: bool,
    empty: bool,
}

impl Types {
    /// @param name: what `-t` has.
    pub(super) fn add(&mut self, name: &str) -> Result<(), String> {
        match name {
            "f" | "file" => self.file = true,
            "d" | "dir" | "directory" => self.folder = true,
            "l" | "symlink" => self.link = true,
            "b" | "block-device" => self.block = true,
            "c" | "char-device" => self.char = true,
            "x" | "executable" => (self.executable, self.file) = (true, true),
            "e" | "empty" => self.empty = true,
            "s" | "socket" => self.socket = true,
            "p" | "pipe" => self.pipe = true,
            _ => {
                let all = "file, directory, symlink, block-device, char-device, executable, empty, socket, pipe";
                return Err(format!("invalid value '{name}' for '--type <filetype>'\n  [possible values: {all}]"));
            }
        }
        Ok(())
    }

    /// @param path: an entry. @param kind: its kind.
    fn has(&self, path: &Path, kind: FileType) -> bool {
        let either = self.empty && !self.file && !self.folder;
        let named = (kind.is_file() && (self.file || either))
            || (kind.is_dir() && (self.folder || either))
            || (kind.is_symlink() && self.link)
            || self.is_special(kind);
        named && (!self.executable || is_executable(path)) && (!self.empty || is_empty(path, kind))
    }

    /// Whether an entry is a device, socket or pipe that is asked for. @param kind: its kind.
    #[cfg(unix)]
    fn is_special(&self, kind: FileType) -> bool {
        use std::os::unix::fs::FileTypeExt;
        (kind.is_block_device() && self.block)
            || (kind.is_char_device() && self.char)
            || (kind.is_socket() && self.socket)
            || (kind.is_fifo() && self.pipe)
    }

    /// Windows has none of these in its folders. @param _kind: an entry's kind.
    #[cfg(windows)]
    fn is_special(&self, _kind: FileType) -> bool {
        false
    }
}

/// Whether this user may run a file. @param path: the file.
#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: `path` ends in a NUL and lives through the call.
    unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}

/// Whether a file is a program by its name. @param path: the file.
#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    path.file_name().is_some_and(|name| crate::ls::exec_extension(name.as_encoded_bytes()))
}

/// @param path: a file or folder. @param kind: which it is.
fn is_empty(path: &Path, kind: FileType) -> bool {
    if kind.is_dir() {
        return std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none());
    }
    kind.is_file() && std::fs::metadata(path).is_ok_and(|data| data.len() == 0)
}

/// A size that `-S` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Size {
    AtMost(u64),
    AtLeast(u64),
    Exactly(u64),
}

impl FromStr for Size {
    type Err = String;

    /// @param text: a sign or none, a number and a unit.
    fn from_str(text: &str) -> Result<Self, String> {
        let wrong = || format!("invalid value '{text}' for '--size <size>': '{text}' is not a valid size constraint. See 'fd --help'.");
        let (make, rest): (fn(u64) -> Self, _) = match text.split_at_checked(1) {
            Some(("+", rest)) => (Self::AtLeast, rest),
            Some(("-", rest)) => (Self::AtMost, rest),
            _ => (Self::Exactly, text),
        };
        let digits = rest.find(|c: char| !c.is_ascii_digit()).ok_or_else(wrong)?;
        let unit = rest[digits..].to_ascii_lowercase();
        let power = match unit.as_bytes()[0] {
            b'b' if unit.len() == 1 => 0,
            b'k' => 1,
            b'm' => 2,
            b'g' => 3,
            b't' => 4,
            _ => return Err(wrong()),
        };
        let base: u64 = match &unit[1..] {
            "" | "b" => 1000,
            "i" | "ib" => 1024,
            _ => return Err(wrong()),
        };
        let number: u64 = rest[..digits].parse().map_err(|_| wrong())?;
        number.checked_mul(base.pow(power)).map(make).ok_or_else(wrong)
    }
}

impl Size {
    /// @param size: a file's.
    fn has(self, size: u64) -> bool {
        match self {
            Self::AtMost(limit) => size <= limit,
            Self::AtLeast(limit) => size >= limit,
            Self::Exactly(limit) => size == limit,
        }
    }
}

/// The moment a duration before now or a date names. @param text: either. @param tz: the shell's `TZ`.
fn moment(text: &str, tz: Option<&str>) -> Result<SystemTime, String> {
    let zone = || crate::ls::time_zone(tz);
    let found = if let Ok(span) = text.parse::<jiff::Span>() {
        jiff::Timestamp::now().to_zoned(zone()).checked_sub(span).ok().map(SystemTime::from)
    } else if let Ok(moment) = text.parse::<jiff::Timestamp>() {
        Some(moment.into())
    } else if let Ok(date) = text.parse::<jiff::civil::DateTime>() {
        zone().to_ambiguous_zoned(date).later().ok().map(SystemTime::from)
    } else {
        let seconds = text.strip_prefix('@').and_then(|seconds| seconds.parse().ok());
        seconds.and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
    };
    found.ok_or_else(|| format!("'{text}' is not a valid date or duration. See 'fd --help'."))
}

/// Who `-o` asks for: a user and a group, each with whether it must be that one or must not.
#[cfg(unix)]
#[derive(Debug)]
pub(super) struct Owner {
    user: Option<(u32, bool)>,
    group: Option<(u32, bool)>,
}

#[cfg(unix)]
impl FromStr for Owner {
    type Err = String;

    /// @param text: what `-o` has.
    fn from_str(text: &str) -> Result<Self, String> {
        // @param why: what is wrong.
        let wrong = |why: String| format!("invalid value '{text}' for '--owner <user:group>': {why}");
        let (user, group) = text.split_once(':').unwrap_or((text, ""));
        if group.contains(':') {
            return Err(wrong(format!("more than one ':' present in owner string '{text}'. See 'fd --help'.")));
        }
        // @param name: a user or a group. @param what: which of the two it is. @param find: looks up its number.
        let one = |name: &str, what: &str, find: fn(&str) -> Option<u32>| {
            let (name, equal) = name.strip_prefix('!').map_or((name, true), |name| (name, false));
            if name.is_empty() && equal {
                return Ok(None);
            }
            let id = name.parse().ok().or_else(|| find(name));
            id.map(|id| Some((id, equal))).ok_or_else(|| wrong(format!("'{name}' is not a recognized {what} name")))
        };
        Ok(Self { user: one(user, "user", crate::ls::win::user_id)?, group: one(group, "group", crate::ls::win::group_id)? })
    }
}

#[cfg(unix)]
impl Owner {
    /// @param data: a file's.
    fn has(&self, data: &Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        // @param wanted: a number, and whether it must be that one. @param id: a file's.
        let is = |wanted: Option<(u32, bool)>, id| wanted.is_none_or(|(wanted, equal)| (wanted == id) == equal);
        is(self.user, data.uid()) && is(self.group, data.gid())
    }
}

/// An entry as the filters see it.
pub(super) struct Seen<'a> {
    pub(super) path: &'a Path,
    pub(super) depth: usize,
    pub(super) kind: Option<FileType>,
}

/// Everything that an entry must be.
pub(super) struct Filter<'a> {
    o: &'a Options,
    names: Names,
    extensions: Vec<Vec<u8>>,
    after: Option<SystemTime>,
    before: Option<SystemTime>,
}

impl<'a> Filter<'a> {
    /// @param o: what is asked for. @param tz: the shell's `TZ`.
    pub(super) fn new(o: &'a Options, tz: Option<&str>) -> Result<Self, String> {
        Ok(Self {
            o,
            after: o.changed_within.as_deref().map(|text| moment(text, tz)).transpose()?,
            before: o.changed_before.as_deref().map(|text| moment(text, tz)).transpose()?,
            extensions: o.extensions.iter().map(|e| format!(".{}", e.trim_start_matches('.')).to_lowercase().into_bytes()).collect(),
            names: Names::new(o)?,
        })
    }

    /// Whether an entry is one to show. @param entry: the entry. @param whole: its whole path, where `-p` looks at that. @param data: reads what the system has on it.
    pub(super) fn has(&self, entry: &Seen, whole: impl FnOnce() -> std::ffi::OsString, data: impl Fn() -> Option<Metadata>) -> bool {
        if entry.depth < self.o.min_depth.unwrap_or(1).max(1) {
            return false;
        }
        let Some(name) = entry.path.file_name() else { return false };
        let named = if self.o.full_path { self.names.matches(&whole()) } else { self.names.matches(name) };
        named
            && self.has_extension(name)
            && self.o.types.as_ref().is_none_or(|types| entry.kind.is_some_and(|kind| types.has(entry.path, kind)))
            && self.has_owner(&data)
            && (self.o.sizes.is_empty() || self.has_size(entry.path, &data))
            && self.has_time(&data)
    }

    /// @param name: a file's.
    fn has_extension(&self, name: &OsStr) -> bool {
        if self.extensions.is_empty() {
            return true;
        }
        let name = name.to_string_lossy().to_lowercase();
        self.extensions.iter().any(|end| name.len() > end.len() && name.as_bytes().ends_with(end))
    }

    /// @param path: a file. @param data: reads what the system has on it.
    fn has_size(&self, path: &Path, data: &impl Fn() -> Option<Metadata>) -> bool {
        path.is_file() && data().is_some_and(|data| self.o.sizes.iter().all(|size| size.has(data.len())))
    }

    /// @param data: reads what the system has on a file.
    fn has_time(&self, data: &impl Fn() -> Option<Metadata>) -> bool {
        if self.after.is_none() && self.before.is_none() {
            return true;
        }
        let changed = data().and_then(|data| data.modified().ok());
        changed.is_some_and(|at| self.after.is_none_or(|after| at > after) && self.before.is_none_or(|before| at < before))
    }

    /// @param data: reads what the system has on a file.
    #[cfg(unix)]
    fn has_owner(&self, data: &impl Fn() -> Option<Metadata>) -> bool {
        self.o.owner.as_ref().is_none_or(|owner| data().is_some_and(|data| owner.has(&data)))
    }

    /// Nothing asks for an owner on Windows, where fd has no option for it. @param _data: reads what the system has on a file.
    #[cfg(windows)]
    fn has_owner(&self, _data: &impl Fn() -> Option<Metadata>) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, Size, has_capital, moment, wants_dot};

    #[test]
    fn sizes_have_a_sign_and_a_unit() {
        // @param text: a size.
        let size = |text: &str| text.parse::<Size>().ok();
        assert_eq!(size("+1k"), Some(Size::AtLeast(1000)));
        assert_eq!(size("-2MiB"), Some(Size::AtMost(2 << 20)));
        assert_eq!(size("10B"), Some(Size::Exactly(10)));
        assert_eq!(size("1tb"), Some(Size::Exactly(1_000_000_000_000)));
        assert_eq!(["", "+", "1", "k", "1bb", "1x", "1kx", "+-1k", "99999999999t"].map(size), [None; 9]);
    }

    #[test]
    fn a_capital_counts_only_where_it_is_a_letter_to_find() {
        // @param pattern: a pattern.
        let has = |pattern| has_capital(Kind::Regex, pattern);
        assert!(["A", "foo.[a-zA-Z]", r"(?i)\x46oo"].into_iter().all(has));
        assert!(![r"\Acargo", r"\W\D", r"carg\x6F", "(?i)foo", "("].into_iter().any(has));
        assert!(has_capital(Kind::Glob, "*.MD"));
    }

    #[test]
    fn a_pattern_for_hidden_names_is_known() {
        assert!(wants_dot(Kind::Regex, r"^\.git") && wants_dot(Kind::Glob, ".git*"));
        assert!(!wants_dot(Kind::Regex, r"\.git") && !wants_dot(Kind::Regex, "^.git") && !wants_dot(Kind::Fixed, ".git"));
    }

    #[test]
    fn moments_are_durations_or_dates() {
        // @param text: a moment.
        let at =
            |text: &str| moment(text, Some("UTC")).ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map(|at| at.as_secs());
        assert_eq!(
            ["@60", "1970-01-02", "1970-01-01 00:01:00", "1970-01-01T01:00:00+01:00", "soon"].map(at),
            [Some(60), Some(86_400), Some(60), Some(0), None]
        );
        assert!(at("2h") < at("1h") && at("1 week") < at("1d"));
    }
}
