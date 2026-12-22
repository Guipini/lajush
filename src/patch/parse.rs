//! Reads the text of a patch: what it says about each file, and its hunks.

/// The two sides of a change, as an index.
pub(super) const OLD: usize = 0;
pub(super) const NEW: usize = 1;

/// The name git gives to an empty file.
const EMPTY: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

/// How a git diff moves a file.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Move {
    #[default]
    None,
    Rename,
    Copy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Format {
    #[default]
    Unified,
    Context,
    Normal,
}

/// A line of a hunk: `' '`, `'-'` or `'+'`, and the text with its line end.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Line {
    pub tag: u8,
    pub text: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Hunk {
    /// The line it starts at on each side, as the patch says it.
    starts: [usize; 2],
    pub lines: Vec<Line>,
    /// What follows the second `@@`.
    note: Vec<u8>,
}

/// The changes to one file.
#[derive(Debug, Default)]
pub(super) struct FilePatch {
    /// The input line its hunks begin at, and the text before them.
    pub line: usize,
    pub lead: Vec<u8>,
    /// The names of the old and the new file and of an `Index:` line.
    names: [Option<String>; 3],
    /// What follows the names, usually a time.
    pub stamps: [String; 2],
    /// For each side: 1 when the file is empty or missing there, 2 when it is missing.
    pub missing: [u8; 2],
    pub git: bool,
    pub modes: [Option<u32>; 2],
    pub moves: Move,
    pub binary: bool,
    /// Whether its lines end in CR LF.
    pub crs: bool,
    pub format: Format,
    pub hunks: Vec<Hunk>,
    /// Whether it is turned around.
    pub turned: bool,
    /// What is wrong with the hunk after the last one.
    pub fault: Option<String>,
}

/// The patch text, read one file at a time.
pub(super) struct Input<'a> {
    lines: Vec<&'a [u8]>,
    at: usize,
}

/// A line without its end, for messages and names.
/// @param raw: the line.
fn plain(raw: &[u8]) -> String {
    let line = raw.strip_suffix(b"\n").unwrap_or(raw);
    brush_core::rawbytes::decode(line.strip_suffix(b"\r").unwrap_or(line))
}

/// `N` or `N,M` at the start of `text` as (start, count), and the rest.
/// @param text: a hunk's header line.
fn range(text: &str) -> Option<((usize, usize), &str)> {
    // @param s: text. @returns how many digits it begins with
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (start, rest) = text.split_at(digits(text));
    let start = start.parse().ok()?;
    match rest.strip_prefix(',') {
        Some(rest) => {
            let (count, rest) = rest.split_at(digits(rest));
            Some(((start, count.parse().ok()?), rest))
        }
        None => Some(((start, 1), rest)),
    }
}

/// The two ranges of `@@ -1,3 +1,4 @@ note`, and the note.
/// @param line: a line of the patch.
fn unified_header(line: &str) -> Option<[(usize, usize); 2]> {
    let (old, rest) = range(line.strip_prefix("@@ -")?)?;
    let (new, rest) = range(rest.trim_start().strip_prefix('+')?)?;
    rest.trim_start().starts_with("@@").then_some([old, new])
}

/// A normal-format command (`2c2`, `3a4,5`, `1,3d0`) as its letter and the two ranges with their counts.
/// @param line: a line of the patch.
fn normal_header(line: &str) -> Option<(char, [(usize, usize); 2])> {
    let at = line.find(['a', 'c', 'd'])?;
    let (old, rest) = line.split_at(at);
    let kind = rest.chars().next()?;
    // @param text: `N` or `N,M`. @returns the first and last line
    let ends = |text: &str| -> Option<(usize, usize)> {
        let ((first, last), rest) = range(text)?;
        let last = if text.contains(',') { last } else { first };
        rest.is_empty().then_some((first, (last + 1).checked_sub(first)?))
    };
    let (mut old, mut new) = (ends(old)?, ends(&rest[1..])?);
    match kind {
        'a' => old.1 = 0,
        'd' => new.1 = 0,
        _ => {}
    }
    Some((kind, [old, new]))
}

/// The first line of `*** 1,3 ****` or `--- 1,3 ----` and how many there are.
/// @param line: a line of the patch. @param mark: `*** ` or `--- `.
fn context_header(line: &str, mark: &str) -> Option<(usize, usize)> {
    let text = line.strip_prefix(mark)?;
    let ((first, last), rest) = range(text)?;
    let last = if text.split(' ').next()?.contains(',') { last } else { first };
    let end = if mark.starts_with('*') { " ***" } else { " ---" };
    rest.starts_with(end).then_some((first, if first == 0 { 0 } else { (last + 1).checked_sub(first)? }))
}

/// Text in C's quotes, as git writes names with unusual characters.
/// @param text: what follows the opening quote; returns the name and what follows it.
fn unquoted(text: &str) -> Option<(String, &str)> {
    let mut out = Vec::new();
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return Some((brush_core::rawbytes::decode(&out), &text[at + 1..])),
            '\\' => {
                let (at, c) = chars.next()?;
                match c {
                    '0'..='3' => {
                        out.push(u8::from_str_radix(text.get(at..at + 3)?, 8).ok()?);
                        chars.nth(1);
                    }
                    'a' => out.push(7),
                    'b' => out.push(8),
                    't' => out.push(b'\t'),
                    'n' => out.push(b'\n'),
                    'v' => out.push(11),
                    'f' => out.push(12),
                    'r' => out.push(b'\r'),
                    _ => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
                }
            }
            _ => out.extend_from_slice(&brush_core::rawbytes::encode(&text[at..at + c.len_utf8()])),
        }
    }
    None
}

/// A header's name (`None` for `/dev/null`) and what follows it.
/// @param text: what follows `--- ` or the like.
fn name_and_stamp(text: &str) -> (Option<String>, String) {
    let text = text.trim_start();
    let quoted = text.strip_prefix('"').and_then(unquoted);
    let (name, stamp) = quoted.unwrap_or_else(|| {
        let (name, stamp) = text.split_once('\t').or_else(|| text.split_once(' ')).unwrap_or((text, ""));
        (name.trim_end().to_owned(), stamp)
    });
    ((name != "/dev/null" && !name.is_empty()).then_some(name), stamp.trim().to_owned())
}

/// Whether a header's time is the start of 1970, which stands for a missing file.
/// @param stamp: the time.
fn is_epoch(stamp: &str) -> bool {
    let time = jiff::fmt::strtime::parse("%Y-%m-%d %H:%M:%S%.f %z", stamp).ok().and_then(|t| t.to_timestamp().ok());
    time == Some(jiff::Timestamp::UNIX_EPOCH)
}

/// The two names of a `diff --git` line; names with spaces are told apart by being the same but for `a/` and `b/`.
/// @param text: what follows `diff --git `.
fn git_names(text: &str) -> [Option<String>; 2] {
    if let Some((old, rest)) = text.strip_prefix('"').and_then(unquoted) {
        return [Some(old), name_and_stamp(rest).0];
    }
    // @param name: a name. @returns it without its first folder
    let below = |name: &str| name.split_once('/').map(|(_, below)| below.to_owned());
    let middle = text.len() / 2;
    if text.as_bytes().get(middle) == Some(&b' ')
        && below(&text[..middle]).is_some()
        && below(&text[..middle]) == below(&text[middle + 1..])
    {
        return [Some(text[..middle].to_owned()), Some(text[middle + 1..].to_owned())];
    }
    match text.split_once(' ') {
        Some((old, new)) if new.starts_with('"') || !new.contains(' ') => [Some(old.to_owned()), name_and_stamp(new).0],
        _ => [None, None],
    }
}

/// Whether a name stays below the folder it is used in.
/// @param name: a file name.
pub(super) fn is_safe(name: &str) -> bool {
    let drive = cfg!(windows) && name.as_bytes().get(1) == Some(&b':');
    !drive && !name.starts_with(['/', '\\']) && !name.split(['/', '\\']).any(|part| part == "..")
}

/// The best of the names that are `ok`: fewest folders, then shortest last part, then shortest, then first in the patch.
/// @param names: the names. @param turned: whether the patch is turned around. @param ok: whether the one at an index may be taken.
pub(super) fn best(names: &[Option<String>; 3], turned: bool, ok: impl Fn(usize) -> bool) -> Option<usize> {
    // @param name: a name. @returns what it is judged by
    let parts = |name: &str| (name.split('/').filter(|p| !p.is_empty()).count(), name.rsplit('/').next().map_or(0, str::len), name.len());
    let named = names.iter().enumerate().filter(|(i, _)| ok(*i)).filter_map(|(i, n)| n.as_ref().map(|n| (i, n)));
    named.min_by_key(|(i, n)| (parts(n), if turned { i ^ 1 } else { *i })).map(|(i, _)| i)
}

impl FilePatch {
    /// A file's name with the folders `-p` takes off; without `-p`, its last part.
    /// @param side: which name. @param strip: how many slashes to take off.
    pub fn name(&self, side: usize, strip: Option<usize>) -> Option<String> {
        let name = self.names[side].as_deref()?;
        let strip = if self.moves != Move::None && side != 2 { strip.map(|n| n.saturating_sub(1)) } else { strip };
        let Some(strip) = strip else {
            return name.rsplit('/').next().filter(|n| !n.is_empty()).map(str::to_owned);
        };
        let mut rest = name;
        for _ in 0..strip {
            rest = rest.split_once('/')?.1.trim_start_matches('/');
        }
        (!rest.is_empty()).then(|| rest.to_owned())
    }

    /// The text before its hunks, as GNU shows it.
    pub fn lead_text(&self) -> Vec<u8> {
        let rule = "--------------------------\n";
        let mut text = format!("The text leading up to this was:\n{rule}").into_bytes();
        for line in self.lead.split_inclusive(|&b| b == b'\n') {
            text.push(b'|');
            text.extend_from_slice(line);
        }
        text.extend_from_slice(rule.as_bytes());
        text
    }

    /// Whether it changes a symbolic link.
    pub fn is_link(&self) -> bool {
        self.modes[NEW].or(self.modes[OLD]).is_some_and(|m| m & super::TYPE == super::LINK)
    }

    /// Turns the patch around, so that it undoes what it did.
    pub fn swap(&mut self) {
        self.turned = !self.turned;
        self.names.swap(OLD, NEW);
        self.stamps.swap(OLD, NEW);
        self.missing.swap(OLD, NEW);
        self.modes.swap(OLD, NEW);
        self.hunks.iter_mut().for_each(Hunk::swap);
    }

    /// Makes lines that end in CR LF end in LF.
    pub fn strip_crs(&mut self) {
        for line in self.hunks.iter_mut().flat_map(|h| &mut h.lines) {
            if line.text.ends_with(b"\r\n") {
                line.text.truncate(line.text.len() - 2);
                line.text.push(b'\n');
            }
        }
    }

    /// Reads a line of a git diff's header; `false` when it is none.
    /// @param line: the line.
    fn git_header(&mut self, line: &str) -> bool {
        // @param text: octal digits.
        let mode = |text: &str| u32::from_str_radix(text.trim(), 8).ok();
        // @param text: a name, maybe quoted.
        let name = |text: &str| text.strip_prefix('"').and_then(unquoted).map_or_else(|| Some(text.to_owned()), |(name, _)| Some(name));
        if let Some(rest) = line.strip_prefix("index ") {
            let (hashes, m) = rest.split_once(' ').unwrap_or((rest, ""));
            if !m.is_empty() {
                self.modes = [mode(m), mode(m)];
            }
            for (side, hash) in [OLD, NEW].into_iter().zip(hashes.split("..")) {
                if !hash.is_empty() && EMPTY.starts_with(hash) {
                    self.missing[side] = self.missing[side].max(1);
                }
            }
        } else if let Some(m) = line.strip_prefix("old mode ") {
            self.modes[OLD] = mode(m);
        } else if let Some(m) = line.strip_prefix("new mode ") {
            self.modes[NEW] = mode(m);
        } else if let Some(m) = line.strip_prefix("deleted file mode ") {
            self.modes[OLD] = mode(m);
            self.missing[NEW] = 2;
        } else if let Some(m) = line.strip_prefix("new file mode ") {
            self.modes[NEW] = mode(m);
            self.missing[OLD] = 2;
        } else if let Some((moves, rest)) =
            line.strip_prefix("rename ").map(|r| (Move::Rename, r)).or_else(|| Some((Move::Copy, line.strip_prefix("copy ")?)))
        {
            let (side, text) = if let Some(text) = rest.strip_prefix("from ") {
                (OLD, text)
            } else if let Some(text) = rest.strip_prefix("to ") {
                (NEW, text)
            } else {
                return false;
            };
            self.moves = moves;
            self.names[side] = name(text);
        } else if line == "GIT binary patch" {
            self.binary = true;
        } else {
            return false;
        }
        true
    }
}

impl Hunk {
    /// The line it starts at; for lines put between others, the one after them.
    /// @param side: old or new.
    pub fn first(&self, side: usize) -> isize {
        let after = usize::from(self.side(side).next().is_none());
        isize::try_from(self.starts[side] + after).unwrap_or(isize::MAX / 4)
    }

    /// The lines of one side.
    /// @param side: old or new.
    pub fn side(&self, side: usize) -> impl Iterator<Item = &[u8]> {
        let other = if side == OLD { b'+' } else { b'-' };
        self.lines.iter().filter(move |l| l.tag != other).map(|l| l.text.as_slice())
    }

    /// How many lines of context it begins and ends with.
    pub fn context(&self) -> (usize, usize) {
        let before = self.lines.iter().take_while(|l| l.tag == b' ').count();
        (before, self.lines.iter().rev().take_while(|l| l.tag == b' ').count())
    }

    /// Turns the hunk around.
    pub fn swap(&mut self) {
        self.starts.swap(OLD, NEW);
        for line in &mut self.lines {
            line.tag = match line.tag {
                b'-' => b'+',
                b'+' => b'-',
                tag => tag,
            };
        }
    }

    /// Adds a line to both sides, or to one.
    /// @param tag: which. @param text: the line.
    fn push(&mut self, tag: u8, text: &[u8]) {
        self.lines.push(Line { tag, text: text.to_vec() });
    }

    /// Takes the end off the last line: the file does not end in a newline.
    fn unend(&mut self) {
        if let Some(line) = self.lines.last_mut()
            && line.text.last() == Some(&b'\n')
        {
            line.text.pop();
            if line.text.last() == Some(&b'\r') {
                line.text.pop();
            }
        }
    }

    /// Writes the hunk for a `.rej` file.
    /// @param format: the patch's format. @param moved: how far lines had moved. @param out: where to.
    pub fn write(&self, format: Format, moved: isize, out: &mut Vec<u8>) {
        // @param side: which side. @returns how many lines it has
        let count = |side: usize| isize::try_from(self.side(side).count()).unwrap_or(0);
        // @param side: which side. @returns the number of its first line
        let start = |side: usize| self.first(side) + moved - isize::from(count(side) == 0);
        // @param out: where to. @param mark: what begins the line. @param text: the line.
        let put = |out: &mut Vec<u8>, mark: &str, text: &[u8]| {
            out.extend_from_slice(mark.as_bytes());
            out.extend_from_slice(text);
            if text.last() != Some(&b'\n') {
                out.extend_from_slice(b"\n\\ No newline at end of file\n");
            }
        };
        let runs = || self.lines.chunk_by(|a, b| (a.tag == b' ') == (b.tag == b' '));
        if format == Format::Unified {
            // @param side: which side.
            let range = |side| if count(side) == 1 { start(side).to_string() } else { format!("{},{}", start(side), count(side)) };
            out.extend_from_slice(format!("@@ -{} +{} @@", range(OLD), range(NEW)).as_bytes());
            out.extend_from_slice(&self.note);
            out.push(b'\n');
            for run in runs() {
                for tag in *b" -+" {
                    run.iter().filter(|l| l.tag == tag).for_each(|l| {
                        put(
                            out,
                            if tag == b' ' {
                                " "
                            } else if tag == b'-' {
                                "-"
                            } else {
                                "+"
                            },
                            &l.text,
                        )
                    });
                }
            }
            return;
        }
        out.extend_from_slice(b"***************\n");
        for (side, tag, mark, end) in [(OLD, b'-', "***", "****"), (NEW, b'+', "---", "----")] {
            let last = start(side) + count(side) - 1;
            let range = if count(side) > 1 { format!("{},{last}", start(side)) } else { start(side).to_string() };
            out.extend_from_slice(format!("{mark} {range} {end}\n").as_bytes());
            if !self.lines.iter().any(|l| l.tag == tag) {
                continue;
            }
            for run in runs() {
                let both = run.iter().any(|l| l.tag == b'-') && run.iter().any(|l| l.tag == b'+');
                let changed = if both {
                    "! "
                } else if tag == b'-' {
                    "- "
                } else {
                    "+ "
                };
                run.iter()
                    .filter(|l| l.tag == b' ' || l.tag == tag)
                    .for_each(|l| put(out, if l.tag == b' ' { "  " } else { changed }, &l.text));
            }
        }
    }
}

impl<'a> Input<'a> {
    /// @param data: the whole patch.
    pub fn new(data: &'a [u8]) -> Self {
        Self { lines: data.split_inclusive(|&b| b == b'\n').collect(), at: 0 }
    }

    /// A line without its end; empty past the last one.
    /// @param ahead: how many lines after the next one.
    fn peek(&self, ahead: usize) -> String {
        self.lines.get(self.at + ahead).map_or_else(String::new, |l| plain(l))
    }

    /// Whether everything was read.
    pub fn ended(&self) -> bool {
        self.at >= self.lines.len()
    }

    /// The patch of the next file, or `None` when no more follows.
    pub fn next_patch(&mut self) -> Option<FilePatch> {
        let from = self.at;
        let mut p = FilePatch::default();
        let mut extended = false;
        let mut found = false;
        while self.at < self.lines.len() {
            let line = self.peek(0);
            let next = self.peek(1);
            if let Some(names) = line.strip_prefix("diff --git ") {
                if extended {
                    break;
                }
                let [old, new] = git_names(names);
                p = FilePatch { names: [old, new, None], git: true, ..FilePatch::default() };
            } else if p.git && p.git_header(&line) {
                extended = true;
            } else if let Some((old, new)) = line
                .strip_prefix("--- ")
                .zip(next.strip_prefix("+++ "))
                .or_else(|| line.strip_prefix("*** ").zip(next.strip_prefix("--- ")).filter(|_| self.peek(2).starts_with("********")))
            {
                for (side, text) in [(OLD, old), (NEW, new)] {
                    let (name, stamp) = name_and_stamp(text);
                    if p.moves == Move::None && name.is_some() {
                        p.names[side].clone_from(&name);
                    }
                    p.missing[side] = p.missing[side].max(if name.is_none() || is_epoch(&stamp) { 2 } else { 1 });
                    p.stamps[side] = if name.is_none() { String::new() } else { stamp };
                }
                self.at += 1;
            } else if let Some(name) = line.strip_prefix("Index:") {
                p.names[2] = name_and_stamp(name).0;
            } else if unified_header(&line).is_some() {
                p.format = Format::Unified;
                found = true;
            } else if line.starts_with("***************") && context_header(&next, "*** ").is_some() {
                p.format = Format::Context;
                found = true;
            } else if normal_header(&line).is_some() && (next.starts_with("< ") || next.starts_with("> ")) {
                p.format = Format::Normal;
                found = true;
            }
            if found || p.binary {
                break;
            }
            self.at += 1;
        }
        if !found && !extended {
            return None;
        }
        p.line = if self.at < self.lines.len() { self.at + 1 } else { self.at };
        p.lead = self.lines[from..self.at].concat();
        let known = p.missing;
        if found {
            p.crs = self.lines[self.at].ends_with(b"\r\n");
            p.missing = [0; 2];
            self.hunks(&mut p);
            for side in [OLD, NEW] {
                let none = p.hunks.first().is_some_and(|h| h.starts[side] == 0 && h.side(side).next().is_none());
                p.missing[side] = if none && p.format != Format::Normal { known[side].max(1) } else { 0 };
            }
        }
        Some(p)
    }

    /// Reads the hunks that follow each other from here.
    /// @param p: the patch they belong to.
    fn hunks(&mut self, p: &mut FilePatch) {
        while self.at < self.lines.len() {
            let read = match p.format {
                Format::Unified => unified_header(&self.peek(0)).map(|ranges| self.unified(ranges)),
                Format::Normal => normal_header(&self.peek(0)).map(|(_, ranges)| self.normal(ranges)),
                Format::Context => self.peek(0).starts_with("***************").then(|| self.context()),
            };
            match read {
                Some(Ok(hunk)) => p.hunks.push(hunk),
                Some(Err(fault)) => {
                    p.fault = Some(fault);
                    return;
                }
                None => return,
            }
        }
    }

    /// What is wrong at this line.
    fn malformed(&self) -> String {
        let text = self.lines.get(self.at).map_or_else(String::new, |l| String::from_utf8_lossy(l).into_owned());
        if text.is_empty() {
            "unexpected end of file in patch".into()
        } else {
            format!("malformed patch at line {}: {}", self.at + 1, text)
        }
    }

    /// Reads the note that the last line has no newline, if it is next.
    /// @param hunk: the hunk.
    fn no_newline(&mut self, hunk: &mut Hunk) {
        if self.lines.get(self.at).is_some_and(|l| l.starts_with(b"\\")) {
            hunk.unend();
            self.at += 1;
        }
    }

    /// Reads a hunk of the unified format.
    /// @param ranges: its header's.
    fn unified(&mut self, ranges: [(usize, usize); 2]) -> Result<Hunk, String> {
        let header = self.lines[self.at];
        let end = header.windows(3).position(|w| w == b" @@").map_or(header.len(), |at| at + 3);
        let note = header[end..].strip_suffix(b"\n").unwrap_or(&header[end..]);
        let note = note.strip_suffix(b"\r").unwrap_or(note).to_vec();
        let mut hunk = Hunk { starts: [ranges[OLD].0, ranges[NEW].0], lines: Vec::new(), note };
        let (mut old, mut new) = (ranges[OLD].1, ranges[NEW].1);
        self.at += 1;
        while old > 0 || new > 0 {
            let line = match self.lines.get(self.at) {
                Some(line) => *line,
                None if old == new && new < 3 => {
                    hunk.push(b' ', b"\n");
                    (old, new) = (old - 1, new - 1);
                    continue;
                }
                None => return Err(self.malformed()),
            };
            let (tag, text) = match line.first() {
                Some(tag @ (b' ' | b'-' | b'+')) => (*tag, &line[1..]),
                Some(b'\n' | b'\r' | b'\t') => (b' ', line),
                _ => return Err(self.malformed()),
            };
            if (tag != b'+' && old == 0) || (tag != b'-' && new == 0) {
                return Err(self.malformed());
            }
            old -= usize::from(tag != b'+');
            new -= usize::from(tag != b'-');
            hunk.push(tag, text);
            self.at += 1;
            self.no_newline(&mut hunk);
        }
        Ok(hunk)
    }

    /// Reads a hunk of the normal format.
    /// @param ranges: its command's.
    fn normal(&mut self, ranges: [(usize, usize); 2]) -> Result<Hunk, String> {
        let mut hunk = Hunk { starts: [ranges[OLD].0, ranges[NEW].0], ..Hunk::default() };
        self.at += 1;
        for (tag, mark, count) in [(b'-', b"< ", ranges[OLD].1), (b'+', b"> ", ranges[NEW].1)] {
            if tag == b'+' && ranges[OLD].1 > 0 && count > 0 {
                if self.peek(0) != "---" {
                    return Err(self.malformed());
                }
                self.at += 1;
            }
            for _ in 0..count {
                let text = self.lines.get(self.at).and_then(|l| l.strip_prefix(mark)).ok_or_else(|| self.malformed())?;
                hunk.push(tag, text);
                self.at += 1;
                self.no_newline(&mut hunk);
            }
        }
        Ok(hunk)
    }

    /// Reads one side of a context hunk: its first line and its lines, none when it only says that nothing changed.
    /// @param mark: how its header begins.
    fn block(&mut self, mark: &str) -> Result<(usize, Vec<Line>), String> {
        let (first, count) = context_header(&self.peek(0), mark).ok_or_else(|| self.malformed())?;
        self.at += 1;
        let mut hunk = Hunk::default();
        while hunk.lines.len() < count {
            let Some(line) = self.lines.get(self.at) else { break };
            if (line.starts_with(b"--- ") && context_header(&self.peek(0), "--- ").is_some()) || line.starts_with(b"***************") {
                break;
            }
            match (line.first(), line.get(1)) {
                (Some(tag @ (b' ' | b'-' | b'+' | b'!')), Some(b' ' | b'\t')) => hunk.push(*tag, &line[2..]),
                (Some(b'\n' | b'\r'), _) => hunk.push(b' ', line),
                _ => break,
            }
            self.at += 1;
            self.no_newline(&mut hunk);
        }
        if !hunk.lines.is_empty() && hunk.lines.len() < count {
            return Err(self.malformed());
        }
        Ok((first, hunk.lines))
    }

    /// Reads a hunk of the context format.
    fn context(&mut self) -> Result<Hunk, String> {
        self.at += 1;
        let (old_first, mut old) = self.block("*** ")?;
        let (new_first, mut new) = self.block("--- ")?;
        // @param lines: one side's lines. @returns those of the context
        let same = |lines: &[Line]| lines.iter().filter(|l| l.tag == b' ').cloned().collect::<Vec<_>>();
        if old.is_empty() {
            old = same(&new);
        } else if new.is_empty() {
            new = same(&old);
        }
        let mut hunk = Hunk { starts: [old_first, new_first], ..Hunk::default() };
        let (mut old, mut new) = (old.into_iter().peekable(), new.into_iter().peekable());
        loop {
            while let Some(line) = old.next_if(|l| l.tag != b' ') {
                hunk.push(b'-', &line.text);
            }
            while let Some(line) = new.next_if(|l| l.tag != b' ') {
                hunk.push(b'+', &line.text);
            }
            match (old.next(), new.next()) {
                (Some(a), Some(b)) if a.text == b.text => hunk.push(b' ', &a.text),
                (None, None) => return Ok(hunk),
                _ => return Err(self.malformed()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Input, Move, NEW, OLD, best, git_names, is_safe, name_and_stamp, normal_header, unified_header};

    #[test]
    fn names_that_leave_the_folder_are_not_safe() {
        for name in ["a", "a/b", "a..b/..c", "...", "a b/c"] {
            assert!(is_safe(name), "{name}");
        }
        for name in ["/a", "../a", "a/../b", "a/..", "..", "\\a", "a\\..\\b"] {
            assert!(!is_safe(name), "{name}");
        }
        assert_eq!(is_safe("C:/a"), !cfg!(windows));
        assert_eq!(is_safe("C:a"), !cfg!(windows));
    }

    #[test]
    fn names_are_read_with_their_quotes_spaces_and_times() {
        assert_eq!(name_and_stamp("a/x y\t2026-01-01"), (Some("a/x y".into()), "2026-01-01".into()));
        assert_eq!(name_and_stamp("\"a/\\303\\251\\t\""), (Some("a/é\t".into()), String::new()));
        assert_eq!(name_and_stamp("/dev/null").0, None);
        assert_eq!(git_names("a/x y b/x y"), [Some("a/x y".into()), Some("b/x y".into())]);
        assert_eq!(git_names("a/x b/y"), [Some("a/x".into()), Some("b/y".into())]);
        assert_eq!(git_names("a/x y b/z w"), [None, None]);
        // @param all: the three names.
        let names = |all: [&str; 3]| all.map(|n| Some(n.to_owned()));
        assert_eq!(best(&names(["a/b/c", "b/c", "c"]), false, |_| true), Some(2));
        assert_eq!(best(&names(["b/c", "b/c", "c"]), false, |i| i < 2), Some(OLD));
        assert_eq!(best(&names(["b/c", "b/c", "c"]), true, |i| i < 2), Some(NEW));
    }

    #[test]
    fn headers_of_hunks_are_told_from_text() {
        assert_eq!(unified_header("@@ -1,3 +4 @@ fn a()"), Some([(1, 3), (4, 1)]));
        assert_eq!(unified_header("@@ 1,3 +4 @@"), None);
        assert!(normal_header("5,6c7").is_some() && normal_header("0a1,2").is_some());
        assert!(normal_header("added").is_none() && normal_header("5x6").is_none());
    }

    #[test]
    fn each_file_of_a_git_diff_is_read_apart() {
        let text = b"From x\ndiff --git a/a b/b\nsimilarity index 100%\nrename from a\nrename to b\ndiff --git a/c b/c\nold mode 100644\nnew mode 100755\n--- a/c\n+++ b/c\n@@ -1 +1,2 @@\n x\n+y\ntrailer\n";
        let mut input = Input::new(text);
        let first = input.next_patch().unwrap();
        assert_eq!((first.moves, first.name(NEW, Some(1)), first.hunks.len()), (Move::Rename, Some("b".into()), 0));
        let mut second = input.next_patch().unwrap();
        assert_eq!((second.modes, second.hunks[0].first(NEW), second.hunks[0].lines.len()), ([Some(0o100_644), Some(0o100_755)], 1, 2));
        second.swap();
        assert_eq!((second.modes[NEW], second.hunks[0].side(NEW).count()), (Some(0o100_644), 1));
        assert!(!input.ended() && input.next_patch().is_none());
    }
}
