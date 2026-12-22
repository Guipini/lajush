//! What changed between two files, as GNU `diff` finds it: Myers' search from both ends (1986), after the lines that only slow it down are set aside, and then each change slid to where it reads best.
//! Its memory grows with the number of lines alone, and its time is bounded: a search that costs too much stops halfway at the best point it has.

use std::collections::HashMap;

use super::text::{Rule, Space, Text};

/// A change: lines `a.0..a.1` of the first file become `b.0..b.1` of the second (half-open, from 0).
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) struct Change {
    pub a: (usize, usize),
    pub b: (usize, usize),
}

/// How to search.
#[derive(Clone, Copy)]
pub(super) struct Search {
    pub rule: Rule,
    /// How many lines of the common start and end stay in the search, so that a change can slide over them.
    pub horizon: usize,
    /// `-d`: the smallest set of changes, whatever it costs.
    pub minimal: bool,
    /// `-H`: many small changes scattered over a large file.
    pub scattered: bool,
    /// Whether a last line without its newline differs from the same line with one.
    pub ends_count: bool,
}

/// The changes that turn one file into the other, in order. @param a: the first file. @param b: the second. @param how: how to search.
pub(super) fn changes(a: &Text, b: &Text, how: &Search) -> Vec<Change> {
    let (ra, rb) = differing(a, b, how);
    let (ca, cb, count) = classes(a, b, (ra, rb), how);
    let (oa, ob) = outcast(&ca, &cb, count, how.minimal);
    let mut path = Path::new(kept(&ca, &oa), kept(&cb, &ob), how);
    path.walk();
    let runs_a = runs(oa, &path.gone_x);
    let runs_b = runs(ob, &path.gone_y);
    let runs_a = slide(&ca, &runs_a, &runs_b);
    let runs_b = slide(&cb, &runs_b, &runs_a);
    joined(&runs_a, &runs_b, (ra.0, rb.0))
}

/// The lines of each file between the common start and end, with [`Search::horizon`] lines more at both. @param a: the first file. @param b: the second. @param how: how to search.
fn differing(a: &Text, b: &Text, how: &Search) -> ((usize, usize), (usize, usize)) {
    let (x, y) = (&a.bytes[..], &b.bytes[..]);
    let same = common_start(x, y);
    // @param text: a file. @param other: the other file's bytes.
    let whole_lines = |text: &Text, other: &[u8]| {
        let lines = text.starts.partition_point(|&start| start <= same) - 1;
        let cut_counts = how.ends_count || other.get(same).is_some_and(|&next| next != b'\n');
        if lines == text.len() && text.is_cut() && cut_counts { lines - 1 } else { lines }
    };
    let first = whole_lines(a, y).min(whole_lines(b, x)).saturating_sub(how.horizon);
    let everything = ((first, a.len()), (first, b.len()));
    if how.ends_count && a.is_cut() != b.is_cut() {
        return everything;
    }
    let (x, y) = (x.strip_suffix(b"\n").unwrap_or(x), y.strip_suffix(b"\n").unwrap_or(y));
    let rooms = x.len().checked_sub(a.starts[first]).zip(y.len().checked_sub(b.starts[first]));
    let Some((room_x, room_y)) = rooms.filter(|_| first < a.len() && first < b.len()) else { return everything };
    let same = common_end(&x[x.len() - room_x..], &y[y.len() - room_y..]);
    let (px, py) = (x.len() - same, y.len() - same);
    let at_line = a.starts.partition_point(|&start| start <= px) - 1;
    let both_start = a.starts[at_line] == px && (py == 0 || y[py - 1] == b'\n');
    let end = at_line.saturating_add(how.horizon).saturating_add(usize::from(!both_start)).min(a.len());
    ((first, end), (first, b.len() - (a.len() - end)))
}

/// How many bytes two texts start with alike. @param a: one text. @param b: the other.
fn common_start(a: &[u8], b: &[u8]) -> usize {
    const STEP: usize = 1024;
    let blocks = a.as_chunks::<STEP>().0.iter().zip(b.as_chunks::<STEP>().0).take_while(|(x, y)| x == y).count() * STEP;
    blocks + a[blocks..].iter().zip(&b[blocks..]).take_while(|(x, y)| x == y).count()
}

/// How many bytes two texts end with alike. @param a: one text. @param b: the other.
fn common_end(a: &[u8], b: &[u8]) -> usize {
    const STEP: usize = 1024;
    let blocks = a.rchunks_exact(STEP).zip(b.rchunks_exact(STEP)).take_while(|(x, y)| x == y).count() * STEP;
    let (a, b) = (&a[..a.len() - blocks], &b[..b.len() - blocks]);
    blocks + a.iter().rev().zip(b.iter().rev()).take_while(|(x, y)| x == y).count()
}

/// A number for each line: the same for lines that compare equal. Also how many there are.
type Classes = (Vec<u32>, Vec<u32>, usize);

/// Numbers the lines. @param a: the first file. @param b: the second. @param ranges: the lines of each that count. @param how: how to search.
fn classes(a: &Text, b: &Text, ranges: ((usize, usize), (usize, usize)), how: &Search) -> Classes {
    let sides = [(a, ranges.0), (b, ranges.1)];
    let mut keys = Vec::new();
    let mut ends = Vec::new();
    if !how.rule.is_plain() {
        ends.reserve_exact(sides.iter().map(|(_, (from, to))| to - from).sum());
        for (text, (from, to)) in sides {
            for at in from..to {
                how.rule.key(text.body(at), &mut keys);
                ends.push(keys.len());
            }
        }
    }
    let mut known: HashMap<&[u8], u32, foldhash::fast::FixedState> = HashMap::default();
    let mut cut: Option<(&[u8], u32)> = None;
    let mut count = 0;
    let mut start = 0;
    let mut ends = ends.into_iter();
    let [x, y] = sides.map(|(text, (from, to))| {
        let mut numbers = Vec::with_capacity(to - from);
        for at in from..to {
            let key = match ends.next() {
                Some(end) => &keys[std::mem::replace(&mut start, end)..end],
                None => text.body(at),
            };
            let is_cut = how.ends_count && how.rule.space < Space::Trailing && at + 1 == text.len() && text.is_cut();
            let number = match cut {
                Some((like, number)) if is_cut && like == key => number,
                _ if is_cut => count,
                _ => *known.entry(key).or_insert(count),
            };
            if is_cut {
                cut = Some((key, number));
            }
            count += u32::from(number == count);
            numbers.push(number);
        }
        numbers
    });
    (x, y, count as usize)
}

/// What the search does with a line.
#[derive(Clone, Copy, PartialEq)]
enum Mark {
    Kept,
    /// Set aside: no line of the other file is like it.
    Out,
    /// Set aside only among lines that are: too many of the other file's are like it.
    Common,
}

/// Which lines of each file the search leaves out, as changed. @param a: the classes of the first file's lines. @param b: the second's. @param count: how many classes there are. @param none: leave none out.
fn outcast(a: &[u32], b: &[u32], count: usize, none: bool) -> (Vec<bool>, Vec<bool>) {
    if none {
        return (vec![false; a.len()], vec![false; b.len()]);
    }
    // @param lines: the classes of a file's lines.
    let tally = |lines: &[u32]| {
        let mut tally = vec![0usize; count];
        lines.iter().for_each(|&class| tally[class as usize] += 1);
        tally
    };
    let (in_a, in_b) = (tally(a), tally(b));
    (marked(a, &in_b), marked(b, &in_a))
}

/// Which lines of a file are left out. @param lines: the classes of its lines. @param others: how many lines of the other file each class has.
fn marked(lines: &[u32], others: &[usize]) -> Vec<bool> {
    let many = 5 * root(lines.len() / 64);
    let mut marks: Vec<Mark> = lines
        .iter()
        .map(|&class| match others[class as usize] {
            0 => Mark::Out,
            n if n > many => Mark::Common,
            _ => Mark::Kept,
        })
        .collect();
    let mut rest = &mut marks[..];
    while !rest.is_empty() {
        let run = rest.iter().take_while(|&&mark| mark != Mark::Kept).count();
        let (run, after) = rest.split_at_mut(run);
        let first = run.iter().position(|&mark| mark == Mark::Out).unwrap_or(run.len());
        let last = run.iter().rposition(|&mark| mark == Mark::Out).map_or(first, |at| at + 1);
        run[..first].fill(Mark::Kept);
        run[last..].fill(Mark::Kept);
        thin(&mut run[first..last]);
        rest = after.split_first_mut().map_or(&mut [], |(_, rest)| rest);
    }
    marks.iter().map(|&mark| mark != Mark::Kept).collect()
}

/// The power of two at or below the square root of a number, and at least 1. @param n: the number.
fn root(n: usize) -> usize {
    1 << (n.max(1).ilog2() / 2)
}

/// Takes back the common lines of a run that starts and ends with lines like no other, where they are too many of it, too many together or too near its ends. @param run: the marks of the run.
fn thin(run: &mut [Mark]) {
    let common = run.iter().filter(|&&mark| mark == Mark::Common).count();
    if common == 0 {
        return;
    }
    let together = if common * 4 > run.len() { 1 } else { root(run.len() / 4) + 1 };
    for group in run.chunk_by_mut(|a, b| a == b) {
        if group[0] == Mark::Common && group.len() >= together {
            group.fill(Mark::Kept);
        }
    }
    clear_edge(run.iter_mut());
    clear_edge(run.iter_mut().rev());
}

/// Takes back the common lines at one end of a run: up to three lines in a row like no other, or the first such line after eight lines. @param run: the marks, from that end.
fn clear_edge<'m>(run: impl Iterator<Item = &'m mut Mark>) {
    let mut in_a_row = 0;
    for (at, mark) in run.enumerate() {
        match mark {
            Mark::Out if at >= 8 => return,
            Mark::Out => in_a_row += 1,
            Mark::Common | Mark::Kept => {
                *mark = Mark::Kept;
                in_a_row = 0;
            }
        }
        if in_a_row == 3 {
            return;
        }
    }
}

/// The lines the search goes through: their classes, and which lines of the file they are.
type Lines = (Vec<u32>, Vec<usize>);

/// @param lines: the classes of a file's lines. @param out: which are left out.
fn kept(lines: &[u32], out: &[bool]) -> Lines {
    lines.iter().zip(out).enumerate().filter(|(_, (_, out))| !**out).map(|(at, (&class, _))| (class, at)).unzip()
}

/// A point the search splits at, and whether the parts before and after it still have to be searched to the end.
struct Split {
    x: isize,
    y: isize,
    before: bool,
    after: bool,
}

/// Part of the search: the lines `x.0..x.1` against `y.0..y.1`.
type Part = ((isize, isize), (isize, isize), bool);

/// The search. The line `x` of one file against the line `y` of the other is a point; `x - y` is its diagonal.
struct Path {
    xs: Vec<u32>,
    ys: Vec<u32>,
    lines_x: Vec<usize>,
    lines_y: Vec<usize>,
    /// The furthest `x` on each diagonal from the start, and from the end.
    ahead: Vec<isize>,
    back: Vec<isize>,
    /// Where diagonal 0 is in both.
    zero: isize,
    /// After how many changes a search stops halfway.
    limit: isize,
    minimal: bool,
    scattered: bool,
    /// The lines found changed.
    gone_x: Vec<usize>,
    gone_y: Vec<usize>,
}

/// How far equal lines go on along a diagonal, up to where one of the files ends. @param xs: the first file's lines. @param ys: the second's. @param x: where from. @param diagonal: the diagonal.
fn along(xs: &[u32], ys: &[u32], mut x: isize, diagonal: isize) -> isize {
    while let (Some(a), Some(b)) = (xs.get(x as usize), ys.get((x - diagonal) as usize))
        && a == b
    {
        x += 1;
    }
    x
}

/// How far back equal lines go along a diagonal. @param lines: the lines of both files. @param x: where from. @param diagonal: the diagonal. @param start: how far at most.
fn against(lines: (&[u32], &[u32]), mut x: isize, diagonal: isize, start: isize) -> isize {
    while x > start && lines.0[(x - 1) as usize] == lines.1[(x - 1 - diagonal) as usize] {
        x -= 1;
    }
    x
}

/// How many equal lines in a row are no chance, for [`Search::scattered`].
const LONG: isize = 20;

impl Path {
    /// @param x: the first file's lines. @param y: the second's. @param how: how to search.
    fn new(x: Lines, y: Lines, how: &Search) -> Self {
        let ((xs, lines_x), (ys, lines_y)) = (x, y);
        let diagonals = xs.len() + ys.len() + 3;
        let zero = ys.len() as isize + 1;
        let limit = (2 * root(diagonals)).max(4096) as isize;
        let (minimal, scattered) = (how.minimal, how.scattered);
        let (ahead, back) = (vec![0; diagonals], vec![0; diagonals]);
        Path { xs, ys, lines_x, lines_y, ahead, back, zero, limit, minimal, scattered, gone_x: Vec::new(), gone_y: Vec::new() }
    }

    /// Whether two lines are the same. @param x: the first file's. @param y: the second's.
    fn same(&self, x: isize, y: isize) -> bool {
        self.xs[x as usize] == self.ys[y as usize]
    }

    /// Finds every changed line.
    fn walk(&mut self) {
        let mut parts: Vec<Part> = vec![((0, self.xs.len() as isize), (0, self.ys.len() as isize), self.minimal)];
        while let Some((mut x, mut y, minimal)) = parts.pop() {
            while x.0 < x.1 && y.0 < y.1 && self.same(x.0, y.0) {
                (x.0, y.0) = (x.0 + 1, y.0 + 1);
            }
            while x.0 < x.1 && y.0 < y.1 && self.same(x.1 - 1, y.1 - 1) {
                (x.1, y.1) = (x.1 - 1, y.1 - 1);
            }
            if x.0 == x.1 || y.0 == y.1 {
                self.gone_x.extend_from_slice(&self.lines_x[x.0 as usize..x.1 as usize]);
                self.gone_y.extend_from_slice(&self.lines_y[y.0 as usize..y.1 as usize]);
                continue;
            }
            let split = self.split(x, y, minimal);
            parts.push(((split.x, x.1), (split.y, y.1), split.after));
            parts.push(((x.0, split.x), (y.0, split.y), split.before));
        }
    }

    /// A point on a shortest way through a part, or on a good one where that costs too much. @param x: the lines of the first file, the first and last of them changed. @param y: the second's. @param minimal: never give up.
    fn split(&mut self, x: (isize, isize), y: (isize, isize), minimal: bool) -> Split {
        let zero = self.zero;
        let (lowest, highest) = (x.0 - y.1, x.1 - y.0);
        let (start, end) = (x.0 - y.0, x.1 - y.1);
        let odd = (start - end) % 2 != 0;
        let (mut low, mut high) = (start, start);
        let (mut back_low, mut back_high) = (end, end);
        self.ahead[(zero + start) as usize] = x.0;
        self.back[(zero + end) as usize] = x.1;
        let mut cost = 0;
        loop {
            cost += 1;
            crate::stop::check();
            let mut long = false;
            if low > lowest {
                low -= 1;
                self.ahead[(zero + low - 1) as usize] = -1;
            } else {
                low += 1;
            }
            if high < highest {
                high += 1;
                self.ahead[(zero + high + 1) as usize] = -1;
            } else {
                high -= 1;
            }
            let (xs, ys, ahead, back) = (&self.xs[..x.1 as usize], &self.ys[..y.1 as usize], &mut self.ahead[..], &self.back[..]);
            let mut at = (zero + high) as usize;
            let last = (zero + low) as usize;
            let mut above = ahead[at + 1];
            loop {
                let diagonal = at as isize - zero;
                let below = ahead[at - 1];
                let from = above.max(below + 1);
                above = below;
                let reach = along(xs, ys, from, diagonal);
                long |= reach - from > LONG;
                ahead[at] = reach;
                if odd && back[at] <= reach && (back_low..=back_high).contains(&diagonal) {
                    return Split { x: reach, y: reach - diagonal, before: true, after: true };
                }
                if at == last {
                    break;
                }
                at -= 2;
            }
            if back_low > lowest {
                back_low -= 1;
                self.back[(zero + back_low - 1) as usize] = isize::MAX;
            } else {
                back_low += 1;
            }
            if back_high < highest {
                back_high += 1;
                self.back[(zero + back_high + 1) as usize] = isize::MAX;
            } else {
                back_high -= 1;
            }
            let (xs, ys, ahead, back) = (&self.xs[..], &self.ys[..], &self.ahead[..], &mut self.back[..]);
            let mut at = (zero + back_high) as usize;
            let last = (zero + back_low) as usize;
            let mut above = back[at + 1];
            loop {
                let diagonal = at as isize - zero;
                let below = back[at - 1];
                let from = below.min(above - 1);
                above = below;
                let reach = against((xs, ys), from, diagonal, x.0.max(y.0 + diagonal));
                long |= from - reach > LONG;
                back[at] = reach;
                if !odd && reach <= ahead[at] && (low..=high).contains(&diagonal) {
                    return Split { x: reach, y: reach - diagonal, before: true, after: true };
                }
                if at == last {
                    break;
                }
                at -= 2;
            }
            if minimal {
                continue;
            }
            if self.scattered && cost > 200 && long {
                if let Some((x, y)) = self.far_ahead((low, high), start, x, y, cost) {
                    return Split { x, y, before: true, after: false };
                }
                if let Some((x, y)) = self.far_back((back_low, back_high), end, x, y, cost) {
                    return Split { x, y, before: false, after: true };
                }
            }
            if cost >= self.limit {
                return self.best((low, high), (back_low, back_high), x, y);
            }
        }
    }

    /// The point that came much further from the start than its changes cost, at the end of many equal lines. @param range: the lowest and highest diagonal reached. @param middle: the one the search started on. @param x: the lines of the first file. @param y: the second's. @param cost: the changes so far.
    fn far_ahead(&self, range: (isize, isize), middle: isize, x: (isize, isize), y: (isize, isize), cost: isize) -> Option<(isize, isize)> {
        let mut best = None;
        let mut most = 0;
        for diagonal in (range.0..=range.1).rev().step_by(2) {
            let aside = diagonal - middle;
            let at_x = self.ahead[(self.zero + diagonal) as usize];
            let at_y = at_x - diagonal;
            let gain = (at_x - x.0) * 2 - aside;
            let inside = x.0 + LONG <= at_x && at_x < x.1 && y.0 + LONG <= at_y && at_y < y.1;
            if gain > 12 * (cost + aside.abs()) && gain > most && inside && (1..=LONG).all(|k| self.same(at_x - k, at_y - k)) {
                (most, best) = (gain, Some((at_x, at_y)));
            }
        }
        best
    }

    /// The same from the end. @param range: the lowest and highest diagonal reached. @param middle: the one the search started on. @param x: the lines of the first file. @param y: the second's. @param cost: the changes so far.
    fn far_back(&self, range: (isize, isize), middle: isize, x: (isize, isize), y: (isize, isize), cost: isize) -> Option<(isize, isize)> {
        let mut best = None;
        let mut most = 0;
        for diagonal in (range.0..=range.1).rev().step_by(2) {
            let aside = diagonal - middle;
            let at_x = self.back[(self.zero + diagonal) as usize];
            let at_y = at_x - diagonal;
            let gain = (x.1 - at_x) * 2 + aside;
            let inside = x.0 < at_x && at_x <= x.1 - LONG && y.0 < at_y && at_y <= y.1 - LONG;
            if gain > 12 * (cost + aside.abs()) && gain > most && inside && (0..LONG).all(|k| self.same(at_x + k, at_y + k)) {
                (most, best) = (gain, Some((at_x, at_y)));
            }
        }
        best
    }

    /// The point that came furthest, from the start or from the end. @param ahead: the lowest and highest diagonal reached from the start. @param back: the same from the end. @param x: the lines of the first file. @param y: the second's.
    fn best(&self, ahead: (isize, isize), back: (isize, isize), x: (isize, isize), y: (isize, isize)) -> Split {
        let (mut most, mut from_start) = (-1, (x.0, y.0));
        for diagonal in (ahead.0..=ahead.1).rev().step_by(2) {
            let at_x = self.ahead[(self.zero + diagonal) as usize].min(x.1).min(y.1 + diagonal);
            let at_y = at_x - diagonal;
            if at_x + at_y > most {
                (most, from_start) = (at_x + at_y, (at_x, at_y));
            }
        }
        let (mut least, mut from_end) = (isize::MAX, (x.1, y.1));
        for diagonal in (back.0..=back.1).rev().step_by(2) {
            let at_x = self.back[(self.zero + diagonal) as usize].max(x.0).max(y.0 + diagonal);
            let at_y = at_x - diagonal;
            if at_x + at_y < least {
                (least, from_end) = (at_x + at_y, (at_x, at_y));
            }
        }
        if x.1 + y.1 - least < most - (x.0 + y.0) {
            Split { x: from_start.0, y: from_start.1, before: true, after: false }
        } else {
            Split { x: from_end.0, y: from_end.1, before: false, after: true }
        }
    }
}

/// Changed lines in a row of one file. Both files have the same lines that did not change, so the number of those before it says where in the other file it is.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Run {
    after: usize,
    len: usize,
}

/// The runs of changed lines of a file. @param changed: the lines set aside. @param found: the lines the search found.
fn runs(mut changed: Vec<bool>, found: &[usize]) -> Vec<Run> {
    found.iter().for_each(|&line| changed[line] = true);
    let mut runs = Vec::new();
    let mut after = 0;
    for group in changed.chunk_by(|a, b| a == b) {
        if group[0] {
            runs.push(Run { after, len: group.len() });
        } else {
            after += group.len();
        }
    }
    runs
}

/// Slides the runs of a file over equal lines: each joins the runs it meets, then goes down as far as it can, but back to the last place where the other file changed too. @param lines: the classes of the file's lines. @param from: its runs. @param other: the other file's.
fn slide(lines: &[u32], from: &[Run], other: &[Run]) -> Vec<Run> {
    // @param after: a place.
    let meets = |after: usize| other.binary_search_by_key(&after, |run| run.after).is_ok();
    let mut done: Vec<Run> = Vec::with_capacity(from.len());
    let mut before = 0;
    let mut rest = from.iter().copied().peekable();
    while let Some(mut run) = rest.next() {
        let met = loop {
            let len = run.len;
            while before + run.after > 0 && lines[before + run.after - 1] == lines[before + run.after + run.len - 1] {
                run.after -= 1;
                if let Some(joined) = done.pop_if(|last| last.after == run.after) {
                    run.len += joined.len;
                    before -= joined.len;
                }
            }
            let mut met = meets(run.after).then_some(run.after);
            while before + run.after + run.len < lines.len() && lines[before + run.after] == lines[before + run.after + run.len] {
                run.after += 1;
                if let Some(joined) = rest.next_if(|next| next.after == run.after) {
                    run.len += joined.len;
                }
                if meets(run.after) {
                    met = Some(run.after);
                }
            }
            if run.len == len {
                break met;
            }
        };
        run.after = met.unwrap_or(run.after);
        before += run.len;
        done.push(run);
    }
    done
}

/// The changes the runs of both files make up. @param a: the first file's. @param b: the second's. @param start: the lines before the first class of each.
fn joined(a: &[Run], b: &[Run], start: (usize, usize)) -> Vec<Change> {
    let mut changes = Vec::with_capacity(a.len().max(b.len()));
    let (mut at_a, mut at_b) = start;
    let (mut a, mut b) = (a.iter().peekable(), b.iter().peekable());
    while let Some(after) = [a.peek(), b.peek()].into_iter().flatten().map(|run| run.after).min() {
        let len_a = a.next_if(|run| run.after == after).map_or(0, |run| run.len);
        let len_b = b.next_if(|run| run.after == after).map_or(0, |run| run.len);
        changes.push(Change { a: (at_a + after, at_a + after + len_a), b: (at_b + after, at_b + after + len_b) });
        at_a += len_a;
        at_b += len_b;
    }
    changes
}
