//! File, parser-buffer, and EOF positions for jq 1.7 sequence stream reads with file errors.

use super::{Failures, InputEnd, LocatedInputs, SeqValues};
use jaq_json::Val;
use std::collections::VecDeque;

/// jq 1.7 calls fgets into a 4096-byte buffer including its trailing NUL.
const READ_LIMIT: usize = 4095;

pub(super) struct Tail {
    pub(super) repeat: InputEnd,
    pub(super) pauses: VecDeque<usize>,
}

pub(super) struct FileRead {
    pub(super) end: usize,
    pub(super) error: Option<(usize, bool)>,
}

pub(super) struct Parsed {
    pub(super) values: SeqValues,
    pub(super) eof_error: bool,
    pub(super) before_eof: usize,
    pub(super) lookahead: Vec<usize>,
    pub(super) pauses: Vec<(usize, usize)>,
}

struct Reads<'a> {
    data: &'a [u8],
    names: &'a [String],
    files: &'a [FileRead],
    errors: &'a [(usize, String, u8)],
    opened: usize,
    open: Option<usize>,
    shown: Option<usize>,
    line: usize,
    supplied: usize,
    exhausted: bool,
    dir: bool,
    last: bool,
    call_last: bool,
}

impl Reads<'_> {
    /// @param at: logical input index. @param failures: ordered status and stderr actions for an observed read.
    fn refill(&mut self, at: usize, failures: &mut Failures) {
        if self.open.is_none() || self.exhausted {
            if self.open.take().is_some() {
                if self.dir {
                    failures.push((at, "error: Is a directory".to_owned(), 0));
                }
                self.shown = None;
                self.line = 0;
            }
            self.dir = false;
            if self.opened < self.files.len() {
                let file = self.opened;
                self.opened += 1;
                self.shown = Some(file);
                self.line = 0;
                if let Some((mark, dir)) = self.files[file].error {
                    self.open = dir.then_some(file);
                    self.exhausted = true;
                    self.dir = dir;
                    failures.push((at, if dir { String::new() } else { self.errors[mark].1.clone() }, 2));
                } else {
                    self.open = Some(file);
                    self.exhausted = false;
                }
            }
        }
        if let Some(file) = self.open
            && !self.dir
        {
            let count = (self.files[file].end - self.supplied).min(READ_LIMIT);
            let mut n = 0;
            while n < count && self.data[self.supplied + n] != b'\n' {
                n += 1;
            }
            if n < count {
                self.line += 1;
                self.supplied += n + 1;
                self.exhausted = false;
            } else {
                self.supplied += count;
                self.exhausted = count < READ_LIMIT;
            }
        }
        self.last = self.opened == self.files.len() && (self.open.is_none() || self.exhausted);
        self.call_last = self.last;
    }

    /// @param consumed: bytes already scanned by the parser. @param at: logical input index. @param failures: read actions.
    fn finish(&mut self, consumed: usize, at: usize, failures: &mut Failures) {
        if consumed == self.supplied {
            self.refill(at, failures);
        }
        while !self.call_last {
            self.refill(at, failures);
        }
    }

    /// @returns filename and line of the last refill, including failed opens.
    fn location(&self) -> InputEnd {
        let name = match self.shown {
            Some(i) if self.names[i] == "-" => Some("<stdin>".to_owned()),
            Some(i) => Some(self.names[i].clone()),
            None => None,
        };
        (name, self.line)
    }

    /// @returns file:line after the last physical-buffer acquisition, or an unknown location.
    fn display(&self) -> String {
        match self.location() {
            (Some(name), line) => format!("{name}:{line}"),
            _ => "<unknown>".to_owned(),
        }
    }
}

/// @param data: concatenated readable bytes. @param names: file arguments. @param files: source ends and failed reads.
/// @param marks: file errors. @param parsed: parser results and lookahead boundaries. @param slurp: collect the first input array.
pub(super) fn locate(
    data: &[u8],
    names: &[String],
    files: &[FileRead],
    marks: &[(usize, String, u8)],
    parsed: Parsed,
    slurp: bool,
) -> LocatedInputs {
    let mut reads = Reads {
        data,
        names,
        files,
        errors: marks,
        opened: 0,
        open: None,
        shown: None,
        line: 0,
        supplied: 0,
        exhausted: false,
        dir: false,
        last: false,
        call_last: false,
    };
    let mut values = Vec::new();
    let mut failures = Vec::new();
    let mut consumed = 0;
    let mut slurped = slurp.then(Vec::<Val>::new);
    let mut ahead = parsed.lookahead.into_iter().peekable();
    let mut events = parsed.values.into_iter().enumerate().peekable();
    let mut gaps = parsed.pauses.into_iter().peekable();
    let mut pauses = VecDeque::new();
    loop {
        let gap_first = match (gaps.peek(), events.peek()) {
            (Some((gap, _)), Some((event, _))) => gap <= event,
            (Some(_), None) => true,
            _ => false,
        };
        let (value, need, eof) = if gap_first {
            let Some((_, pos)) = gaps.next() else { break };
            (None, pos, false)
        } else if let Some((number, (end, value))) = events.next() {
            let lookahead = ahead.peek() == Some(&number);
            if lookahead {
                ahead.next();
            }
            (Some(value), end.saturating_add(usize::from(lookahead)).min(data.len()), number >= parsed.before_eof)
        } else {
            break;
        };
        let at = values.len();
        if consumed == reads.supplied {
            reads.refill(at, &mut failures);
        }
        while reads.supplied < need || (eof && !reads.last) {
            reads.refill(at, &mut failures);
        }
        consumed = consumed.max(need);
        if let Some(array) = slurped.as_mut() {
            if let Some(value) = value {
                array.push(value);
            }
            if reads.call_last && consumed == reads.supplied {
                values.push((std::mem::take(array).into_iter().collect(), reads.display()));
                slurped = None;
                reads.call_last = false;
            }
        } else if let Some(value) = value {
            values.push((value, reads.display()));
            reads.call_last = false;
        } else if reads.call_last {
            pauses.push_back(values.len());
            values.push((Val::Null, reads.display()));
            reads.call_last = false;
        }
    }
    if let Some(array) = slurped {
        reads.finish(consumed, values.len(), &mut failures);
        consumed = reads.supplied;
        values.push((array.into_iter().collect(), reads.display()));
        reads.call_last = false;
    }
    reads.finish(consumed, values.len(), &mut failures);
    let end = reads.location();
    reads.call_last = false;
    reads.finish(reads.supplied, values.len().saturating_add(1), &mut failures);
    (values, failures, end, Some(Tail { repeat: reads.location(), pauses }))
}
