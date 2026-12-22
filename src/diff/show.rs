//! What `diff` writes of the changes between two files, in each of its forms but the ones made of formats.

use std::io::{self, Write};

use super::formats::Formats;
use super::script::Change;
use super::text::{Text, Trifles, next_column};
use crate::posix_match::Regex;
use crate::utf8::step;

/// The form of the output.
pub(super) enum Style {
    Normal,
    Context,
    Unified,
    /// `-e`: a script for `ed`, last change first.
    Ed,
    /// `-f`: the same, first change first, which `ed` cannot read.
    Forward,
    /// `-n`: as RCS keeps changes.
    Rcs,
    /// `-y`.
    Columns(Columns),
    /// `-D` and the formats for groups and lines.
    Formats(Formats),
}

/// The two columns of `-y`.
pub(super) struct Columns {
    /// How wide each is.
    pub half: usize,
    /// Where the second starts.
    pub second: usize,
    /// Common lines on the left alone.
    pub left: bool,
    /// No common lines.
    pub changes_only: bool,
}

/// The colors of `--color`, each the numbers between `ESC [` and `m`.
pub(super) struct Palette {
    pub reset: Vec<u8>,
    pub header: Vec<u8>,
    pub added: Vec<u8>,
    pub deleted: Vec<u8>,
    pub place: Vec<u8>,
}

impl Palette {
    /// Reads `--palette`; a message for each fault where it cannot be read. @param value: its value, as `rs=0:ad=32`.
    pub fn read(value: &[u8]) -> Result<Self, Vec<String>> {
        let mut palette =
            Palette { reset: b"0".into(), header: b"1".into(), added: b"32".into(), deleted: b"31".into(), place: b"36".into() };
        let fault = || String::from("unparsable value for --palette");
        let mut rest = value;
        while let [first, after @ ..] = rest {
            if *first == b':' {
                rest = after;
                continue;
            }
            let [a, b, b'=', after @ ..] = rest else { return Err(vec![fault()]) };
            let slot = match &[*a, *b] {
                b"rs" => &mut palette.reset,
                b"hd" => &mut palette.header,
                b"ad" => &mut palette.added,
                b"de" => &mut palette.deleted,
                b"ln" => &mut palette.place,
                other => return Err(vec![format!("unrecognized prefix: {}", String::from_utf8_lossy(other)), fault()]),
            };
            (*slot, rest) = color(after).ok_or_else(|| vec![fault()])?;
        }
        Ok(palette)
    }
}

/// Reads one color of a palette, with its escapes; returns it and what follows, or none for an escape that is not finished. @param text: what follows the equals sign.
fn color(text: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut read = Vec::new();
    let mut rest = text;
    while let [c, after @ ..] = rest {
        rest = after;
        match c {
            b':' => return Some((read, rest)),
            b'^' => {
                let (&c, after) = rest.split_first()?;
                rest = after;
                read.push(match c {
                    b'?' => 0x7f,
                    b'@'..=b'~' => c & 0x1f,
                    _ => return None,
                });
            }
            b'\\' => {
                let (&c, after) = rest.split_first()?;
                rest = after;
                // @param base: of the digits. @param first: the value so far.
                let mut number = |base: u32, first: u32| {
                    let digits = rest.iter().map_while(|&b| char::from(b).to_digit(base));
                    let (count, value) = digits.fold((0, first), |(count, value), digit| (count + 1, value.wrapping_mul(base) + digit));
                    rest = &rest[count..];
                    value as u8
                };
                read.push(match c {
                    b'0'..=b'7' => number(8, u32::from(c - b'0')),
                    b'x' | b'X' => number(16, 0),
                    b'a' => 7,
                    b'b' => 8,
                    b'e' => 0x1b,
                    b'f' => 0xc,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 0xb,
                    b'?' => 0x7f,
                    b'_' => b' ',
                    _ => c,
                });
            }
            _ => read.push(*c),
        }
    }
    Some((read, rest))
}

/// How the output looks.
pub(super) struct Look {
    pub style: Style,
    /// Lines shown around a change.
    pub context: usize,
    /// `-F`: which lines name what follows them.
    pub function: Option<Regex>,
    /// `-t`: tabs as spaces.
    pub expand: bool,
    pub tab: usize,
    /// `-T`: a tab, not a space, after the mark of a line.
    pub lead: bool,
    /// `--suppress-blank-empty`: no space before an empty line.
    pub bare: bool,
    pub trifles: Option<Trifles>,
    pub palette: Option<Palette>,
}

/// What part of the output a color is for.
#[derive(Clone, Copy)]
pub(super) enum Part {
    Added,
    Deleted,
    Place,
}

/// The output for one pair of files.
pub(super) struct Page<'p, W: Write> {
    to: &'p mut W,
    pub look: &'p Look,
    /// What stands before the first change shown.
    head: Vec<u8>,
    pub a: &'p Text<'p>,
    pub b: &'p Text<'p>,
    /// Up to which line functions were looked for, and the last one found.
    looked: usize,
    function: Option<usize>,
}

/// One of the two files.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Side {
    Old,
    New,
}

/// A range of lines as most forms show it: the last line alone where there is one or none. @param separator: what stands between two. @param range: the lines, from 0.
fn span(separator: char, range: (usize, usize)) -> String {
    if range.1 > range.0 + 1 { format!("{}{separator}{}", range.0 + 1, range.1) } else { range.1.to_string() }
}

/// A range of lines as `-u` shows it. @param range: the lines, from 0.
fn unified_span(range: (usize, usize)) -> String {
    match range.1 - range.0 {
        0 => format!("{},0", range.1),
        1 => range.1.to_string(),
        count => format!("{},{count}", range.0 + 1),
    }
}

impl<'p, W: Write> Page<'p, W> {
    /// @param to: where to write. @param look: how. @param head: what stands before the first change. @param a: the first file. @param b: the second.
    pub fn new(to: &'p mut W, look: &'p Look, head: Vec<u8>, a: &'p Text<'p>, b: &'p Text<'p>) -> Self {
        Page { to, look, head, a, b, looked: 0, function: None }
    }

    /// Writes the changes in the form asked for. @param changes: the changes, in order.
    pub fn show(&mut self, changes: &[Change]) -> io::Result<()> {
        let look = self.look;
        match &look.style {
            Style::Normal => changes.iter().try_for_each(|change| self.normal(change)),
            Style::Ed => changes.iter().rev().try_for_each(|change| self.ed(change)),
            Style::Forward => changes.iter().try_for_each(|change| self.forward(change)),
            Style::Rcs => changes.iter().try_for_each(|change| self.rcs(change)),
            Style::Context | Style::Unified => {
                let mut rest = changes;
                while !rest.is_empty() {
                    let (hunk, after) = rest.split_at(self.hunk(rest));
                    rest = after;
                    let (old, new) = self.sides(hunk);
                    match look.style {
                        _ if !old && !new => {}
                        Style::Unified => self.unified(hunk)?,
                        _ => self.context(hunk, old, new)?,
                    }
                }
                Ok(())
            }
            Style::Columns(columns) => self.columns(columns, changes),
            Style::Formats(formats) => formats.show(self, changes),
        }
    }

    /// Writes what stands before the first change, once.
    pub fn begin(&mut self) -> io::Result<()> {
        self.to.write_all(&std::mem::take(&mut self.head))
    }

    /// @param bytes: what to write.
    pub fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.to.write_all(bytes)
    }

    /// Which sides have lines in some changes: neither where every one of their lines is a trifle. @param hunk: the changes.
    pub fn sides(&self, hunk: &[Change]) -> (bool, bool) {
        if let Some(trifles) = &self.look.trifles {
            let (a, b) = (self.a, self.b);
            // @param change: a change.
            let covered = |change: &Change| {
                (change.a.0..change.a.1).all(|at| trifles.cover(a.body(at))) && (change.b.0..change.b.1).all(|at| trifles.cover(b.body(at)))
            };
            if hunk.iter().all(covered) {
                return (false, false);
            }
        }
        (hunk.iter().any(|change| change.a.0 < change.a.1), hunk.iter().any(|change| change.b.0 < change.b.1))
    }

    /// How many of some changes one hunk takes in: as long as the lines between two are no more than twice the context, or less than the context before a trifle. @param changes: the changes left.
    fn hunk(&self, changes: &[Change]) -> usize {
        let context = self.look.context;
        for (at, pair) in changes.windows(2).enumerate() {
            let is_trifle = self.look.trifles.is_some() && self.sides(&pair[1..]) == (false, false);
            let near = if is_trifle { context } else { context.saturating_mul(2).saturating_add(1) };
            if pair[1].a.0 - pair[0].a.1 >= near {
                return at + 1;
            }
        }
        changes.len()
    }

    /// Starts a color. @param part: what for.
    fn paint(&mut self, part: Part) -> io::Result<()> {
        let Some(palette) = &self.look.palette else { return Ok(()) };
        let color = match part {
            Part::Added => &palette.added,
            Part::Deleted => &palette.deleted,
            Part::Place => &palette.place,
        };
        self.to.write_all(&[b"\x1b[", &color[..], b"m"].concat())
    }

    /// Ends the color.
    fn plain(&mut self) -> io::Result<()> {
        match &self.look.palette {
            Some(palette) => self.to.write_all(&[b"\x1b[", &palette.reset[..], b"m"].concat()),
            None => Ok(()),
        }
    }

    /// Writes a line that says where a change is. @param place: the line.
    fn place(&mut self, place: &str) -> io::Result<()> {
        self.paint(Part::Place)?;
        self.put(place.as_bytes())?;
        self.plain()
    }

    /// Whether lines are written as they stand in the file.
    pub fn is_raw(&self) -> bool {
        !self.look.expand
    }

    /// The file on a side. @param side: which.
    pub fn text(&self, side: Side) -> &'p Text<'p> {
        match side {
            Side::Old => self.a,
            Side::New => self.b,
        }
    }

    /// Writes a line after its mark, in the color of its side if one is given; then says so if it has no newline. @param mark: the mark. @param side: whose line. @param at: which. @param part: the color.
    fn marked(&mut self, mark: &str, side: Side, at: usize, part: Option<Part>) -> io::Result<()> {
        let text = self.text(side);
        let body = text.body(at);
        let mark = match (self.look.bare && body.is_empty(), self.look.lead) {
            (true, _) => mark.trim_end().to_owned(),
            (false, true) => format!("{mark}\t"),
            (false, false) => format!("{mark} "),
        };
        self.line(&mark, mark.as_bytes(), text, at, part)
    }

    /// @param mark: what stands before the line. @param again: what stands after a carriage return in it. @param text: whose line. @param at: which. @param part: the color, if any.
    fn line(&mut self, mark: &str, again: &[u8], text: &Text, at: usize, part: Option<Part>) -> io::Result<()> {
        if let Some(part) = part {
            self.paint(part)?;
        }
        self.put(mark.as_bytes())?;
        self.body(text.body(at), again)?;
        if part.is_some() {
            self.plain()?;
        }
        self.put(b"\n")?;
        if at + 1 == text.len() && text.is_cut() { self.put(b"\\ No newline at end of file\n") } else { Ok(()) }
    }

    /// Writes a line without its newline, its tabs as spaces under `-t`. @param body: the line. @param again: what stands after a carriage return in it.
    pub fn body(&mut self, body: &[u8], again: &[u8]) -> io::Result<()> {
        if !self.look.expand || memchr::memchr3(b'\t', b'\r', b'\x08', body).is_none() {
            return self.put(body);
        }
        let mut shown = Vec::with_capacity(body.len() * 2);
        let (mut at, mut column) = (0, 0);
        while at < body.len() {
            let (n, c) = step(&body[at..]);
            match c {
                Some('\t') => {
                    let reach = self.look.tab - column % self.look.tab;
                    shown.resize(shown.len() + reach, b' ');
                    column += reach;
                }
                Some('\u{8}') if column == 0 => {}
                _ => {
                    shown.extend_from_slice(&body[at..at + n]);
                    column = next_column(column, c);
                    if c == Some('\r') && at + n < body.len() {
                        shown.extend_from_slice(again);
                    }
                }
            }
            at += n;
        }
        self.put(&shown)
    }

    /// @param change: a change.
    fn normal(&mut self, change: &Change) -> io::Result<()> {
        let (old, new) = self.sides(&[*change]);
        let letter = match (old, new) {
            (false, false) => return Ok(()),
            (true, true) => 'c',
            (true, false) => 'd',
            (false, true) => 'a',
        };
        self.begin()?;
        self.place(&format!("{}{letter}{}", span(',', change.a), span(',', change.b)))?;
        self.put(b"\n")?;
        // @param part: what a color is for.
        let part = |part| self.look.palette.is_some().then_some(part);
        let (deleted, added) = (part(Part::Deleted), part(Part::Added));
        for at in change.a.0..change.a.1 {
            self.marked("<", Side::Old, at, deleted)?;
        }
        if old && new {
            self.put(b"---\n")?;
        }
        (change.b.0..change.b.1).try_for_each(|at| self.marked(">", Side::New, at, added))
    }

    /// The letter for a change in a script, unless it is a trifle. @param change: the change.
    fn letter(&mut self, change: &Change) -> io::Result<Option<char>> {
        let letter = match self.sides(&[*change]) {
            (false, false) => return Ok(None),
            (true, true) => 'c',
            (true, false) => 'd',
            (false, true) => 'a',
        };
        self.begin()?;
        Ok(Some(letter))
    }

    /// @param change: a change.
    fn ed(&mut self, change: &Change) -> io::Result<()> {
        let Some(letter) = self.letter(change)? else { return Ok(()) };
        self.put(format!("{}{letter}\n", span(',', change.a)).as_bytes())?;
        if letter == 'd' {
            return Ok(());
        }
        let mut inserting = true;
        for at in change.b.0..change.b.1 {
            if !std::mem::replace(&mut inserting, true) {
                self.put(b"a\n")?;
            }
            let body = self.b.body(at);
            if body == b"." {
                self.put(b"..\n.\ns/.//\n")?;
                inserting = false;
            } else {
                self.body(body, b"")?;
                self.put(b"\n")?;
            }
        }
        if inserting { self.put(b".\n") } else { Ok(()) }
    }

    /// @param change: a change.
    fn forward(&mut self, change: &Change) -> io::Result<()> {
        let Some(letter) = self.letter(change)? else { return Ok(()) };
        self.put(format!("{letter}{}\n", span(' ', change.a)).as_bytes())?;
        if letter == 'd' {
            return Ok(());
        }
        for at in change.b.0..change.b.1 {
            self.body(self.b.body(at), b"")?;
            self.put(b"\n")?;
        }
        self.put(b".\n")
    }

    /// @param change: a change.
    fn rcs(&mut self, change: &Change) -> io::Result<()> {
        if self.letter(change)?.is_none() {
            return Ok(());
        }
        let (gone, come) = (change.a.1 - change.a.0, change.b.1 - change.b.0);
        if gone > 0 {
            self.put(format!("d{} {gone}\n", change.a.0 + 1).as_bytes())?;
        }
        if come > 0 {
            self.put(format!("a{} {come}\n", change.a.1).as_bytes())?;
        }
        for at in change.b.0..change.b.1 {
            self.body(self.b.body(at), b"")?;
            if at + 1 < self.b.len() || !self.b.is_cut() {
                self.put(b"\n")?;
            }
        }
        Ok(())
    }

    /// The lines of a file a hunk shows. @param first: the first changed. @param last: the one after the last changed. @param text: the file.
    fn around(&self, first: usize, last: usize, text: &Text) -> (usize, usize) {
        (first.saturating_sub(self.look.context), last.saturating_add(self.look.context).min(text.len()))
    }

    /// Writes the line of `-F` before a hunk, after a space. @param before: the first line of the hunk.
    fn function(&mut self, before: usize) -> io::Result<()> {
        let Some(like) = &self.look.function else { return Ok(()) };
        let from = std::mem::replace(&mut self.looked, before);
        self.function = (from..before).rev().find(|&at| like.is_match(self.a.body(at))).or(self.function);
        let Some(at) = self.function else { return Ok(()) };
        let line = self.a.body(at).trim_ascii_start();
        let mut end = 0;
        while end < line.len().min(40) {
            end += step(&line[end..]).0;
        }
        let shown = &line[..end];
        self.put(b" ")?;
        self.put(shown.trim_ascii_end())
    }

    /// @param hunk: changes shown together.
    fn unified(&mut self, hunk: &[Change]) -> io::Result<()> {
        let (first, last) = (hunk[0], hunk[hunk.len() - 1]);
        let a = self.around(first.a.0, last.a.1, self.a);
        let b = self.around(first.b.0, last.b.1, self.b);
        self.begin()?;
        self.place(&format!("@@ -{} +{} @@", unified_span(a), unified_span(b)))?;
        self.function(a.0)?;
        self.put(b"\n")?;
        let tab = if self.look.lead { "\t" } else { "" };
        let common = if self.look.lead { "\t" } else { " " };
        let mut at = a.0;
        for (from, to, change) in hunk.iter().map(|change| (change.a.0, change.a.1, Some(change))).chain([(a.1, a.1, None)]) {
            for line in at..from {
                let mark = if self.look.bare && self.a.body(line).is_empty() { "" } else { common };
                self.line(mark, b"", self.a, line, None)?;
            }
            at = to;
            let Some(change) = change else { break };
            for (side, range, sign, part) in [(Side::Old, change.a, "-", Part::Deleted), (Side::New, change.b, "+", Part::Added)] {
                let text = self.text(side);
                for line in range.0..range.1 {
                    let tab = if self.look.bare && text.body(line).is_empty() { "" } else { tab };
                    self.line(&format!("{sign}{tab}"), b"", text, line, Some(part))?;
                }
            }
        }
        Ok(())
    }

    /// @param hunk: changes shown together. @param old: whether lines of the first file are among them. @param new: whether lines of the second are.
    fn context(&mut self, hunk: &[Change], old: bool, new: bool) -> io::Result<()> {
        let (first, last) = (hunk[0], hunk[hunk.len() - 1]);
        let a = self.around(first.a.0, last.a.1, self.a);
        let b = self.around(first.b.0, last.b.1, self.b);
        self.begin()?;
        self.put(b"***************")?;
        self.function(a.0)?;
        self.put(b"\n")?;
        self.place(&format!("*** {} ****", span(',', a)))?;
        self.put(b"\n")?;
        if old {
            self.half(hunk, Side::Old, a)?;
        }
        self.place(&format!("--- {} ----", span(',', b)))?;
        self.put(b"\n")?;
        if new { self.half(hunk, Side::New, b) } else { Ok(()) }
    }

    /// One file's half of a hunk with context. @param hunk: the changes. @param side: whose. @param range: its lines.
    fn half(&mut self, hunk: &[Change], side: Side, range: (usize, usize)) -> io::Result<()> {
        let (part, alone) = if side == Side::Old { (Part::Deleted, "-") } else { (Part::Added, "+") };
        let part = self.look.palette.is_some().then_some(part);
        let mut rest = hunk.iter().peekable();
        for at in range.0..range.1 {
            // @param change: a change.
            let own = |change: &Change| if side == Side::Old { change.a } else { change.b };
            while rest.next_if(|change| own(change).1 <= at).is_some() {}
            let mark = match rest.peek() {
                Some(change) if own(change).0 <= at => {
                    let both = change.a.0 < change.a.1 && change.b.0 < change.b.1;
                    if both { "!" } else { alone }
                }
                _ => " ",
            };
            self.marked(mark, side, at, part)?;
        }
        Ok(())
    }

    /// @param columns: how wide they are. @param changes: the changes.
    fn columns(&mut self, columns: &Columns, changes: &[Change]) -> io::Result<()> {
        self.begin()?;
        let (mut a, mut b) = (0, 0);
        for change in changes {
            let (old, new) = self.sides(&[*change]);
            if !old && !new {
                continue;
            }
            self.common(columns, (a, change.a.0), (b, change.b.0))?;
            let both = (change.a.1 - change.a.0).min(change.b.1 - change.b.0);
            for k in 0..both {
                self.pair(columns, Some(change.a.0 + k), '|', Some(change.b.0 + k))?;
            }
            for at in change.b.0 + both..change.b.1 {
                self.pair(columns, None, '>', Some(at))?;
            }
            for at in change.a.0 + both..change.a.1 {
                self.pair(columns, Some(at), '<', None)?;
            }
            (a, b) = (change.a.1, change.b.1);
        }
        self.common(columns, (a, self.a.len()), (b, self.b.len()))
    }

    /// Lines that are the same, or that do not matter. @param columns: how wide the columns are. @param a: the first file's. @param b: the second's.
    fn common(&mut self, columns: &Columns, a: (usize, usize), b: (usize, usize)) -> io::Result<()> {
        if columns.changes_only {
            return Ok(());
        }
        let both = if columns.left { 0 } else { (a.1 - a.0).min(b.1 - b.0) };
        for k in 0..both {
            self.pair(columns, Some(a.0 + k), ' ', Some(b.0 + k))?;
        }
        if !columns.left {
            for at in b.0 + both..b.1 {
                self.pair(columns, None, ')', Some(at))?;
            }
        }
        (a.0 + both..a.1).try_for_each(|at| self.pair(columns, Some(at), '(', None))
    }

    /// Writes two lines beside each other. @param columns: how wide they are. @param left: the first file's line, if any. @param mark: what stands between them. @param right: the second's.
    fn pair(&mut self, columns: &Columns, left: Option<usize>, mark: char, right: Option<usize>) -> io::Result<()> {
        let (a, b) = (self.a, self.b);
        let left = left.map(|at| a.lines(at, at + 1));
        let right = right.map(|at| b.lines(at, at + 1));
        // @param line: a line, if any.
        let ends = |line: Option<&[u8]>| line.is_some_and(|line| line.ends_with(b"\n"));
        let part = match mark {
            '<' => Some(Part::Deleted),
            '>' => Some(Part::Added),
            _ => None,
        };
        if let Some(part) = part {
            self.paint(part)?;
        }
        let mut column = match left {
            Some(line) => self.half_line(line, 0, columns.half)?,
            None => 0,
        };
        if mark != ' ' {
            column = self.reach(column, (columns.half + columns.second - 1) / 2)? + 1;
            let mark = match (mark, ends(left), ends(right)) {
                ('|', true, false) => '/',
                ('|', false, true) => '\\',
                _ => mark,
            };
            self.put(&[mark as u8])?;
        }
        if let Some(line) = right
            && line != b"\n"
        {
            let column = self.reach(column, columns.second)?;
            self.half_line(line, column, columns.half)?;
        }
        if ends(left) || ends(right) {
            self.put(b"\n")?;
        }
        if part.is_some() { self.plain() } else { Ok(()) }
    }

    /// Goes on to a column, by tabs as far as they reach; returns it. @param from: the column now. @param to: the column.
    fn reach(&mut self, mut from: usize, to: usize) -> io::Result<usize> {
        let tab = self.look.tab;
        if !self.look.expand {
            while (from / tab + 1) * tab <= to {
                self.put(b"\t")?;
                from = (from / tab + 1) * tab;
            }
        }
        while from < to {
            self.put(b" ")?;
            from += 1;
        }
        Ok(to)
    }

    /// Writes as much of a line as a column holds; returns where it ends. @param line: the line. @param indent: where the column starts. @param width: how wide it is.
    fn half_line(&mut self, line: &[u8], indent: usize, width: usize) -> io::Result<usize> {
        let tab = self.look.tab;
        let (mut at, mut read, mut shown) = (0, 0usize, 0usize);
        while at < line.len() {
            let (n, c) = step(&line[at..]);
            let bytes = &line[at..at + n];
            at += n;
            match c {
                Some('\n') => break,
                Some('\t') => {
                    let stop = read + tab - read % tab;
                    if read == shown {
                        if self.look.expand {
                            for _ in shown..stop.min(width) {
                                self.put(b" ")?;
                            }
                            shown = shown.max(stop.min(width));
                        } else if stop < width {
                            self.put(b"\t")?;
                            shown = stop;
                        }
                    }
                    read = stop;
                }
                Some('\r') => {
                    self.put(b"\r")?;
                    self.reach(0, indent)?;
                    (read, shown) = (0, 0);
                }
                Some('\u{8}') => {
                    if read == 0 {
                        continue;
                    }
                    read -= 1;
                    if read < width {
                        if shown <= read {
                            for _ in shown..read {
                                self.put(b" ")?;
                            }
                        } else {
                            self.put(b"\x08")?;
                        }
                        shown = read;
                    }
                }
                _ => {
                    read = next_column(read, c);
                    if read <= width {
                        shown = read;
                        self.put(bytes)?;
                    }
                }
            }
        }
        Ok(shown)
    }
}
