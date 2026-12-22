//! jq's input: operands are opened and read only as the main loop, `input` or `inputs` ask for a value.
//! The place it reports follows jq's own reads, which take one line, or 4095 bytes of it, at a time.

use super::read::{Read, Reader};
use super::value::Val;
use super::window::Window;
use super::{Options, os_error_text, read, stream_parse, yaml};
use crate::tool::{Io, Opener};
use bytes::Bytes;
use std::cell::RefCell;
use std::io;
use std::rc::Rc;

/// jq calls `fgets` on a buffer of 4096 bytes, one of which ends the string.
const READ_LIMIT: usize = 4095;
const BLOCK: usize = 64 * 1024;

/// jq's words for a folder among the operands.
const FOLDER: &str = "Is a directory";

/// The operands, and how far jq has read them.
struct Files {
    names: Vec<String>,
    openers: std::vec::IntoIter<Opener>,
    /// Standard input is read because no operand was given.
    implied: bool,
    opened: usize,
    file: Option<Box<dyn io::Read>>,
    /// The operand jq names, which outlives a failure to open it.
    shown: Option<usize>,
    line: usize,
    block: Bytes,
    /// Where the next read starts in `block`.
    cursor: usize,
    /// How many bytes jq has read.
    supplied: usize,
    /// The file has ended.
    exhausted: bool,
    last: bool,
    /// A read of this call found the end.
    call_last: bool,
    failed: bool,
    messages: Vec<String>,
}

impl Files {
    /// @param why: the reason the operand at hand cannot be read. @param opening: whether it could not even be opened.
    fn fail(&mut self, why: &str, opening: bool) {
        self.failed = true;
        let name = self.shown.map_or("", |shown| self.names[shown].as_str());
        self.messages.push(match (self.implied, opening && why != FOLDER) {
            (true, _) => format!("<stdin>: {why}"),
            (_, true) => format!("error: Could not open file {name}: {why}"),
            _ => format!("error: {why}"),
        });
    }

    /// Goes on to the next operand. jq opens a folder and fails to read it, so that counts as an empty file.
    fn open_next(&mut self) {
        if self.file.take().is_some() {
            self.shown = None;
            self.line = 0;
        }
        let Some(open) = self.openers.next() else { return };
        self.shown = Some(self.opened);
        self.opened += 1;
        self.line = 0;
        match open() {
            Ok(file) => {
                self.file = Some(file);
                self.exhausted = false;
            }
            Err(error) => {
                let why = os_error_text(&error);
                self.fail(&why, true);
                self.exhausted = true;
                if why == FOLDER {
                    self.file = Some(Box::new(io::empty()));
                }
            }
        }
    }

    /// @returns the next bytes of the open file, or `None` at its end.
    fn read_block(&mut self) -> Option<Bytes> {
        let file = self.file.as_mut()?;
        let mut block = vec![0; BLOCK];
        loop {
            match file.read(&mut block) {
                Ok(0) => return None,
                Ok(count) => {
                    block.truncate(count);
                    return Some(block.into());
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    self.fail(&os_error_text(&error), false);
                    return None;
                }
            }
        }
    }

    /// One read as jq does it: a line, 4095 bytes of it, or the rest of the file.
    /// @param window: gets the bytes that were not read ahead before.
    fn refill(&mut self, window: &mut Window) {
        if self.file.is_none() || self.exhausted {
            self.open_next();
        }
        let mut count = 0;
        while self.file.is_some() && !self.exhausted && count < READ_LIMIT {
            let rest = &self.block[self.cursor..];
            let rest = &rest[..rest.len().min(READ_LIMIT - count)];
            let line = memchr::memchr(b'\n', rest);
            let taken = line.map_or(rest.len(), |end| end + 1);
            self.cursor += taken;
            count += taken;
            if line.is_some() {
                self.line += 1;
                break;
            }
            if count < READ_LIMIT {
                match self.read_block() {
                    Some(block) => {
                        window.feed(block.clone());
                        self.block = block;
                        self.cursor = 0;
                    }
                    None => self.exhausted = true,
                }
            }
        }
        self.supplied += count;
        self.last = self.opened == self.names.len() && (self.file.is_none() || self.exhausted);
        self.call_last = self.last;
        window.last = self.last;
    }

    /// Reads until the window holds more, or nothing follows.
    /// @param window: a reader's bytes.
    fn grow(&mut self, window: &mut Window) {
        let end = window.end();
        while window.end() == end && !window.last {
            self.refill(window);
        }
    }

    /// @returns the file and line jq has read up to.
    fn location(&self) -> (Option<&str>, usize) {
        let name = match self.shown {
            Some(shown) if self.names[shown] == "-" => Some("<stdin>"),
            Some(shown) => Some(self.names[shown].as_str()),
            None => None,
        };
        (name, self.line)
    }
}

/// jq's parser, of values or for `--stream` of paths and leaves.
enum Parser {
    Values(Reader),
    Events(stream_parse::Reader),
}

impl Parser {
    fn window(&mut self) -> &mut Window {
        match self {
            Parser::Values(reader) => &mut reader.window,
            Parser::Events(reader) => &mut reader.window,
        }
    }

    fn read(&mut self) -> Read {
        match self {
            Parser::Values(reader) => reader.read(),
            Parser::Events(reader) => reader.read(),
        }
    }
}

/// How the operands are read.
enum Form {
    /// The flag says whether they are JSON text sequences.
    Json(Box<Parser>, bool),
    /// `-R`: one string a line.
    Lines(Window),
    /// `yq`: the documents of one file at a time, or under `--stream` their paths and leaves, and the error that ends them.
    Yaml(Window, std::vec::IntoIter<Val>, Option<String>),
}

/// The value being collected under `-s`.
enum Slurp {
    Off,
    Text,
    Values(Vec<Val>),
}

pub(super) struct Input {
    form: Form,
    files: Files,
    /// How many bytes jq's parser has used up.
    consumed: usize,
    slurp: Slurp,
    /// `--stream`.
    stream: bool,
}

/// A value, or the message of a parse error.
type Next = Option<Result<Val, String>>;

impl Input {
    /// @param io: files and streams; standard input is taken from it. @param o: parsed options.
    pub(super) fn new(io: &mut Io, o: &Options) -> Self {
        let implied = o.files.is_empty();
        let names = if implied { vec!["-".to_owned()] } else { o.files.clone() };
        let mut openers: Vec<Opener> = Vec::new();
        let mut stdin = None;
        for name in &names {
            openers.push(if name == "-" {
                let shared = stdin.get_or_insert_with(|| Rc::new(RefCell::new(io.take_stdin()))).clone();
                Box::new(move || Ok(Box::new(Shared(shared))))
            } else {
                io.opener(name)
            });
        }
        Input {
            form: if o.yaml {
                Form::Yaml(Window::default(), Vec::new().into_iter(), None)
            } else if o.raw_input {
                Form::Lines(Window::default())
            } else if o.stream {
                Form::Json(Box::new(Parser::Events(stream_parse::Reader::new(o.seq, o.stream_errors))), o.seq)
            } else {
                Form::Json(Box::new(Parser::Values(Reader::new(o.seq))), o.seq)
            },
            files: Files {
                names,
                openers: openers.into_iter(),
                implied,
                opened: 0,
                file: None,
                shown: None,
                line: 0,
                block: Bytes::new(),
                cursor: 0,
                supplied: 0,
                exhausted: false,
                last: false,
                call_last: false,
                failed: false,
                messages: Vec::new(),
            },
            consumed: 0,
            stream: o.stream,
            slurp: match (o.slurp, o.raw_input && !o.yaml) {
                (false, _) => Slurp::Off,
                (true, true) => Slurp::Text,
                (true, false) => Slurp::Values(Vec::new()),
            },
        }
    }

    /// @returns the messages of the files that could not be read since the last call.
    pub(super) fn messages(&mut self) -> Vec<String> {
        std::mem::take(&mut self.files.messages)
    }

    /// @returns whether an operand could not be read so far.
    pub(super) fn failed(&self) -> bool {
        self.files.failed
    }

    /// @returns the file jq reads, if it reads one, and the line it is at.
    pub(super) fn location(&self) -> (Option<&str>, usize) {
        self.files.location()
    }

    /// @returns the next value or parse error, or `None` at the end.
    pub(super) fn next(&mut self) -> Next {
        self.files.call_last = false;
        match &mut self.form {
            Form::Lines(window) => next_line(window, &mut self.files, &mut self.slurp).map(Ok),
            Form::Yaml(..) => self.next_document(),
            Form::Json(..) => self.next_value(),
        }
    }

    fn next_value(&mut self) -> Next {
        let Form::Json(parser, seq) = &mut self.form else { return None };
        loop {
            if self.consumed == self.files.supplied {
                self.files.refill(parser.window());
            }
            let mut read = parser.read();
            while matches!(read, Read::More) {
                self.files.grow(parser.window());
                read = parser.read();
            }
            let window = parser.window();
            while self.files.supplied < window.reached() {
                self.files.refill(window);
            }
            self.consumed = self.consumed.max(window.reached());
            if matches!(read, Read::Error(_) | Read::Fault(_)) && !*seq {
                self.consumed = self.files.supplied;
                window.skip_to(self.consumed);
            }
            match (read, &mut self.slurp) {
                (Read::Error(error), _) => return Some(Err(error)),
                (Read::Value(value) | Read::Fault(value), Slurp::Values(values)) => values.push(value),
                (Read::Value(value) | Read::Fault(value), _) => return Some(Ok(value)),
                (Read::More | Read::End, _) => {
                    while !self.files.call_last {
                        self.files.refill(window);
                    }
                    self.consumed = self.files.supplied;
                    return self.slurped();
                }
            }
            if self.files.call_last && self.consumed == self.files.supplied {
                return self.slurped();
            }
        }
    }

    /// @returns the array that `-s` collected, once.
    fn slurped(&mut self) -> Next {
        match std::mem::replace(&mut self.slurp, Slurp::Off) {
            Slurp::Values(values) => Some(Ok(Val::from(values))),
            _ => None,
        }
    }

    fn next_document(&mut self) -> Next {
        let Form::Yaml(window, documents, failure) = &mut self.form else { return None };
        loop {
            if let Some(document) = documents.next() {
                match &mut self.slurp {
                    Slurp::Values(values) => values.push(document),
                    _ => return Some(Ok(document)),
                }
                continue;
            }
            if let Some(error) = failure.take() {
                let name = self.files.shown.map_or("-", |shown| self.files.names[shown].as_str());
                return Some(Err(format!("{error} (while parsing {name})")));
            }
            if self.files.last {
                return self.slurped();
            }
            let failures = self.files.messages.len();
            self.files.refill(window);
            while !self.files.exhausted {
                self.files.refill(window);
            }
            if self.files.messages.len() > failures {
                continue;
            }
            let bytes = window.data.slice(window.at..);
            window.at = window.data.len();
            window.seen = window.at;
            let mut read = yaml::read(&String::from_utf8_lossy(&bytes));
            if self.stream {
                read.0 = read.0.iter().flat_map(stream_parse::events).collect();
            }
            (*documents, *failure) = (read.0.into_iter(), read.1);
        }
    }
}

/// Standard input, which more than one operand may name.
struct Shared(Rc<RefCell<Box<dyn io::Read>>>);

impl io::Read for Shared {
    /// @param buffer: where to put what is read.
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.borrow_mut().read(buffer)
    }
}

/// @param window: bytes read. @param files: where they come from. @param slurp: `-s`.
/// @returns the next line without its end, or under `-s` the whole text. jq for Windows reads in text mode, which drops the return.
fn next_line(window: &mut Window, files: &mut Files, slurp: &mut Slurp) -> Option<Val> {
    let from = window.reached();
    let mut supplied = files.supplied;
    let mut line = false;
    while !line && !files.call_last {
        files.refill(window);
        let grown = files.supplied > supplied;
        supplied = files.supplied;
        line = grown && matches!(slurp, Slurp::Off) && window.data[window.at + supplied - from - 1] == b'\n';
    }
    let mut read = window.data.slice(window.at..window.at + supplied - from);
    window.at += read.len();
    window.seen = window.at;
    if line {
        read.truncate(read.len() - 1);
        if cfg!(windows) && read.ends_with(b"\r") {
            read.truncate(read.len() - 1);
        }
    }
    let slurped = !matches!(std::mem::replace(slurp, Slurp::Off), Slurp::Off);
    (line || slurped || !read.is_empty()).then(|| std::str::from_utf8(&read).map_or_else(|_| Val::from(read::lossy(&read)), Val::from))
}
