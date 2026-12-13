//! Runs a parsed awk program as gawk does.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::SystemTime;

use brush_core::openfiles::OpenFile;
use brush_core::rawbytes;

use super::Builtin;
use super::parse::{BinOp, CmpOp, Expr, Label, Pattern, Program, Redirect, Source, Stmt, StmtKind, Var};
use super::value::{self, Value, compare, num_to_str};
use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::gnu_regex::{self, Syntax};
use crate::posix_match::Regex;

// Slots of the special variables (see `parse::SPECIALS`).
const NF: usize = 0;
const NR: usize = 1;
const FNR: usize = 2;
const FS: usize = 3;
const OFS: usize = 4;
const ORS: usize = 5;
const RS: usize = 6;
const FILENAME: usize = 7;
const SUBSEP: usize = 8;
const RSTART: usize = 9;
const RLENGTH: usize = 10;
const CONVFMT: usize = 11;
const OFMT: usize = 12;
const ENVIRON: usize = 13;
const ARGC: usize = 14;
const ARGV: usize = 15;
const RT: usize = 16;
const IGNORECASE: usize = 17;
const FIELDWIDTHS: usize = 18;
const FPAT: usize = 19;
const PROCINFO: usize = 20;

/// How a command runs: its text, what it reads, and whether its output
/// comes back; gives its status and that output.
pub(super) type Exec<'h> = dyn Fn(&str, Option<Vec<u8>>, bool) -> Result<(u8, Vec<u8>), String> + 'h;

/// Pieces of a split text and the separators between them.
type Pieces = (Vec<Rc<str>>, Vec<Rc<str>>);

/// A match's groups: where each matched, if it did.
type Groups = Vec<Option<(usize, usize)>>;

/// What the program needs from the shell.
pub(super) struct Host<'h> {
    pub(super) stdin: &'h dyn Fn() -> Box<dyn Read>,
    /// A file name as the shell resolves it.
    pub(super) path: &'h dyn Fn(&str) -> PathBuf,
    /// The open file a device name such as `/dev/null` stands for: see
    /// [`crate::builtin_io::device`].
    pub(super) device: &'h dyn Fn(&str) -> Option<OpenFile>,
    /// The exported variables, for `ENVIRON`.
    pub(super) env: Vec<(String, String)>,
    /// Runs a command in a new shell: what it reads (nothing when `None`),
    /// and whether its output comes back (else it goes to standard output).
    /// Returns its status and output.
    pub(super) exec: &'h Exec<'h>,
    /// `cmd. line:1` or `prog.awk:3` for a place in the program text.
    pub(super) place: &'h dyn Fn(usize) -> String,
    /// The `TZ` the shell has, for `strftime` and `mktime`.
    pub(super) tz: Option<String>,
}

/// What stops the normal flow.
#[derive(Debug)]
pub(super) enum Jump {
    Next,
    NextFile,
    Exit,
    Return(Value),
    Break,
    Continue,
    Fatal(String),
}

type R<T> = Result<T, Jump>;

fn fatal<T>(message: impl Into<String>) -> R<T> {
    Err(Jump::Fatal(message.into()))
}

/// An array: keys in the order they were added.
#[derive(Default, Debug)]
pub(super) struct Array {
    index: HashMap<Rc<str>, usize>,
    slots: Vec<Option<(Rc<str>, Value)>>,
}

impl Array {
    fn len(&self) -> usize {
        self.index.len()
    }

    fn get(&self, key: &str) -> Option<&Value> {
        self.index.get(key).and_then(|&i| self.slots[i].as_ref().map(|(_, v)| v))
    }

    fn contains(&self, key: &str) -> bool {
        self.index.contains_key(key)
    }

    /// The element, made (untyped) if it is not there: a reference makes it.
    fn get_or_insert(&mut self, key: &Rc<str>) -> Value {
        if let Some(v) = self.get(key) {
            return v.clone();
        }
        self.set(key.clone(), Value::Uninit);
        Value::Uninit
    }

    fn set(&mut self, key: Rc<str>, value: Value) {
        match self.index.get(&key) {
            Some(&i) => self.slots[i] = Some((key, value)),
            None => {
                self.index.insert(key.clone(), self.slots.len());
                self.slots.push(Some((key, value)));
            }
        }
    }

    fn remove(&mut self, key: &str) {
        if let Some(i) = self.index.remove(key) {
            self.slots[i] = None;
            if self.slots.len() > 32 && self.slots.len() > 2 * self.index.len() {
                let live: Vec<(Rc<str>, Value)> = self.slots.drain(..).flatten().collect();
                self.index.clear();
                for (k, v) in live {
                    self.set(k, v);
                }
            }
        }
    }

    fn clear(&mut self) {
        self.index.clear();
        self.slots.clear();
    }

    fn keys(&self) -> Vec<Rc<str>> {
        self.slots.iter().flatten().map(|(k, _)| k.clone()).collect()
    }

    fn values(&self) -> Vec<Value> {
        self.slots.iter().flatten().map(|(_, v)| v.clone()).collect()
    }
}

type ArrayRef = Rc<RefCell<Array>>;

/// A variable's contents.
#[derive(Clone, Debug)]
enum Cell {
    Uninit,
    Val(Value),
    Arr(ArrayRef),
}

/// Something that can be assigned.
enum Place {
    Var(Var),
    Field(usize),
    Elem(ArrayRef, Rc<str>),
}

/// How records split into fields.
#[derive(Clone, Debug)]
enum Split {
    /// `FS = " "`: runs of blanks and newlines, trimmed.
    Default,
    Char(char),
    /// `FS = ""`: each character.
    Each,
    Regex(Rc<str>),
    Widths(Vec<usize>),
    Fpat(Rc<str>),
    Csv,
}

/// Which variable last said how to split.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldMode {
    Fs,
    Widths,
    Fpat,
}

/// How records end.
enum Rs {
    Text(Vec<u8>),
    Paragraph,
    Regex(Rc<RefCell<Regex>>),
}

/// `RS` and `IGNORECASE` as last read, and how they end records.
type RsCache = ((Rc<str>, bool), Rc<Rs>);

/// Buffered input, read record by record.
struct Reader {
    src: Box<dyn Read>,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
    /// The last record terminator's bytes and its text, kept so the usual
    /// unchanging terminator is not decoded again for every record.
    last_rt: (Vec<u8>, Rc<str>),
}

/// Text from input bytes, as [`rawbytes::decode`] gives it, with no
/// intermediate copy for ASCII.
fn decode_rc(bytes: &[u8]) -> Rc<str> {
    if bytes.is_ascii() {
        // SAFETY: ASCII is valid UTF-8; checking it again cost 8% of a
        // record's time.
        return Rc::from(unsafe { std::str::from_utf8_unchecked(bytes) });
    }
    Rc::from(rawbytes::decode(bytes).as_str())
}

impl Reader {
    fn new(src: Box<dyn Read>) -> Reader {
        Reader { src, buf: Vec::new(), pos: 0, eof: false, last_rt: (Vec::new(), Rc::from("")) }
    }

    /// The next record and what ended it (`RT`), as text.
    fn record(&mut self, rs: &Rs) -> io::Result<Option<(Rc<str>, Rc<str>)>> {
        let Some((rec, rt)) = self.next_ranges(rs)? else {
            return Ok(None);
        };
        let text = decode_rc(&self.buf[rec]);
        let rt = &self.buf[rt];
        if rt != self.last_rt.0.as_slice() {
            self.last_rt = (rt.to_vec(), decode_rc(rt));
        }
        Ok(Some((text, self.last_rt.1.clone())))
    }

    /// Reads more; false at the end.
    fn fill(&mut self) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        if self.pos > 0 && self.pos * 2 >= self.buf.len() {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let old = self.buf.len();
        self.buf.resize(old + 65536, 0);
        let n = loop {
            match self.src.read(&mut self.buf[old..]) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.buf.truncate(old);
                    return Err(e);
                }
            }
        };
        self.buf.truncate(old + n);
        if n == 0 {
            self.eof = true;
        }
        Ok(n > 0)
    }

    /// Where the next record and what ended it are in `buf`, valid until
    /// the next read.
    fn next_ranges(&mut self, rs: &Rs) -> io::Result<Option<(Range<usize>, Range<usize>)>> {
        match rs {
            Rs::Text(sep) => loop {
                let rest = &self.buf[self.pos..];
                // One byte, as RS usually is: memchr, with no searcher built per record.
                let found = if let [byte] = sep.as_slice() { memchr::memchr(*byte, rest) } else { memchr::memmem::find(rest, sep) };
                if let Some(i) = found {
                    let start = self.pos;
                    self.pos += i + sep.len();
                    return Ok(Some((start..start + i, start + i..self.pos)));
                }
                if !self.fill()? {
                    return Ok(self.rest());
                }
            },
            Rs::Paragraph => {
                loop {
                    while self.pos < self.buf.len() && self.buf[self.pos] == b'\n' {
                        self.pos += 1;
                    }
                    if self.pos < self.buf.len() || !self.fill()? {
                        break;
                    }
                }
                loop {
                    let rest = &self.buf[self.pos..];
                    if let Some(i) = memchr::memmem::find(rest, b"\n\n") {
                        let mut end = i;
                        while end < rest.len() && rest[end] == b'\n' {
                            end += 1;
                        }
                        if end == rest.len() && !self.eof {
                            self.fill()?;
                            continue;
                        }
                        let start = self.pos;
                        self.pos += end;
                        return Ok(Some((start..start + i, start + i..self.pos)));
                    }
                    if !self.fill()? {
                        let rest = &self.buf[self.pos..];
                        if rest.is_empty() {
                            return Ok(None);
                        }
                        let mut end = rest.len();
                        while end > 0 && rest[end - 1] == b'\n' {
                            end -= 1;
                        }
                        let start = self.pos;
                        self.pos = self.buf.len();
                        return Ok(Some((start..start + end, start + end..self.pos)));
                    }
                }
            }
            Rs::Regex(re) => loop {
                let mut regs = Vec::new();
                let found = {
                    let hay = &self.buf[self.pos..];
                    let mut re = re.borrow_mut();
                    let mut from = 0;
                    loop {
                        if from > hay.len() || !re.search(hay, from, false, &mut regs).unwrap_or(false) {
                            break None;
                        }
                        let (s, e) = regs[0].unwrap_or((0, 0));
                        if s == e {
                            from = s + 1;
                            continue;
                        }
                        break Some((s, e));
                    }
                };
                let len = self.buf.len() - self.pos;
                match found {
                    Some((s, e)) if e < len || self.eof => {
                        let start = self.pos;
                        self.pos += e;
                        return Ok(Some((start..start + s, start + s..self.pos)));
                    }
                    _ => {
                        if !self.fill()? && found.is_none() {
                            return Ok(self.rest());
                        }
                    }
                }
            },
        }
    }

    /// The text after the last separator, at the end.
    fn rest(&mut self) -> Option<(Range<usize>, Range<usize>)> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let start = self.pos;
        self.pos = self.buf.len();
        Some((start..self.pos, self.pos..self.pos))
    }
}

/// An output stream other than standard output and error.
enum Output {
    File(BufWriter<Box<dyn Write>>),
    /// A command's input, gathered until it is closed.
    Pipe(Vec<u8>),
}

/// A `getline` source other than the main input.
struct Input {
    reader: Reader,
    /// A command's status.
    status: u8,
}

/// Where the main input is.
enum Main {
    Stdin,
    File(Reader),
}

/// gawk's `random()` (its `support/random.c`): the BSD generator with 63
/// words of state, behind a 512-entry shuffle buffer (Bays and Durham).
struct Random {
    state: [u32; 63],
    f: usize,
    r: usize,
    /// The shuffle buffer, filled again on the first draw after a seed.
    shuffle: [u32; SHUFFLE_MAX],
    /// The last value drawn, which picks the next buffer slot.
    s: u32,
    shuffle_init: bool,
}

/// Entries in gawk's shuffle buffer.
const SHUFFLE_MAX: usize = 512;

/// `(7^5 * x) mod (2^31 - 1)` as gawk's `good_rand` computes it, in 32 bits.
fn good_rand(x: i32) -> u32 {
    let x = if x == 0 { 123_459_876 } else { x };
    let hi = x / 127_773;
    let lo = x % 127_773;
    let x = 16807 * lo - 2836 * hi;
    (if x < 0 { x + 0x7fff_ffff } else { x }) as u32
}

impl Random {
    fn new(seed: u32) -> Random {
        let mut r = Random { state: [0; 63], f: 1, r: 0, shuffle: [0; SHUFFLE_MAX], s: 0xcafe_feed, shuffle_init: true };
        r.seed(seed);
        r
    }

    /// gawk's `srandom`: the state from `seed`, then 630 draws.
    fn seed(&mut self, seed: u32) {
        self.shuffle_init = true;
        self.state[0] = seed;
        for i in 1..63 {
            self.state[i] = good_rand(self.state[i - 1] as i32);
        }
        self.f = 1;
        self.r = 0;
        for _ in 0..630 {
            self.next();
        }
    }

    /// gawk's `random_old`: the generator itself, 31 bits.
    fn next_old(&mut self) -> u32 {
        self.state[self.f] = self.state[self.f].wrapping_add(self.state[self.r]);
        let i = (self.state[self.f] >> 1) & 0x7fff_ffff;
        self.f += 1;
        if self.f >= 63 {
            self.f = 0;
            self.r += 1;
        } else {
            self.r += 1;
            if self.r >= 63 {
                self.r = 0;
            }
        }
        i
    }

    /// gawk's `random`: a draw through the shuffle buffer.
    fn next(&mut self) -> u32 {
        if self.shuffle_init {
            let mut shuffle = [0; SHUFFLE_MAX];
            for slot in &mut shuffle {
                *slot = self.next_old();
            }
            self.shuffle = shuffle;
            self.s = self.next_old();
            self.shuffle_init = false;
        }
        let r = self.next_old();
        let k = self.s as usize & (SHUFFLE_MAX - 1);
        self.s = self.shuffle[k];
        self.shuffle[k] = r;
        self.s
    }

    /// gawk's `rand()`.
    fn rand(&mut self) -> f64 {
        let divisor = f64::from(0x7fff_ffffu32) + 1.0;
        loop {
            let d1 = f64::from(self.next());
            let d2 = f64::from(self.next());
            let v = 0.5 + ((d1 / divisor + d2) / divisor) - 0.5;
            if v != 1.0 {
                return v;
            }
        }
    }
}

/// The running program.
pub(super) struct Interp<'p> {
    prog: &'p Program,
    host: &'p Host<'p>,
    globals: Vec<Cell>,
    frames: Vec<Vec<Cell>>,
    /// The function each frame belongs to.
    calls: Vec<usize>,
    /// Which parameters of each function are arrays.
    array_params: Vec<Vec<bool>>,
    record: Rc<str>,
    fields: Vec<Field>,
    split_done: bool,
    /// Where a stopped split resumes: the byte after the last field it
    /// found, so `ensure_split_upto` only scans the record as far as the
    /// field asked for (F23). Only a span split stops part-way, and only
    /// `ensure_split` or a further `ensure_split_upto` reads it.
    split_pos: usize,
    /// Fields changed: `$0` must be rebuilt.
    dirty: bool,
    nf: usize,
    record_split: Split,
    field_mode: FieldMode,
    csv: bool,
    paragraph: bool,
    nr: f64,
    fnr: f64,
    regexes: HashMap<(Rc<str>, bool), Rc<RefCell<Regex>>>,
    rs_cache: Option<RsCache>,
    /// The split last made from `FS`, and the `FS` it was made from.
    fs_cache: Option<(Rc<str>, Split)>,
    outputs: Vec<(String, Output)>,
    inputs: HashMap<String, Input>,
    stdin: Option<Reader>,
    main: Option<Main>,
    argi: usize,
    any_file: bool,
    ranges: Vec<bool>,
    seed: f64,
    random: Random,
    out: BufWriter<Box<dyn Write>>,
    err: Box<dyn Write>,
    pub(super) exit_code: i32,
    /// The statement running, for messages.
    at: Option<usize>,
    /// Output failed for good: stop without more output.
    broken: bool,
    /// One scratch line for `print`, kept between prints instead of a
    /// fresh `String` per record (F23: the allocation was most of the
    /// print workload's time).
    print_buf: String,
}

impl<'p> Interp<'p> {
    pub(super) fn new(prog: &'p Program, host: &'p Host<'p>, out: Box<dyn Write>, err: Box<dyn Write>, csv: bool) -> Interp<'p> {
        let mut globals = vec![Cell::Uninit; prog.globals.len()];
        let s = |t: &str| Cell::Val(Value::str(t));
        globals[FS] = s(" ");
        globals[OFS] = s(" ");
        globals[ORS] = s("\n");
        globals[RS] = s("\n");
        globals[FILENAME] = s("");
        globals[SUBSEP] = s("\x1c");
        globals[RSTART] = Cell::Val(Value::Num(0.0));
        globals[RLENGTH] = Cell::Val(Value::Num(-1.0));
        globals[CONVFMT] = s("%.6g");
        globals[OFMT] = s("%.6g");
        globals[RT] = s("");
        globals[IGNORECASE] = Cell::Val(Value::Num(0.0));
        globals[FIELDWIDTHS] = s("");
        globals[FPAT] = s("[^[:space:]]+");
        globals[super::parse::SPECIALS.iter().position(|n| *n == "ERRNO").unwrap_or(21)] = s("");
        let mut env = Array::default();
        for (k, v) in &host.env {
            env.set(Rc::from(k.as_str()), Value::input(Rc::from(v.as_str())));
        }
        globals[ENVIRON] = Cell::Arr(Rc::new(RefCell::new(env)));
        let mut info = Array::default();
        info.set(Rc::from("version"), Value::str("5.4.2"));
        info.set(Rc::from("FS"), Value::str("FS"));
        globals[PROCINFO] = Cell::Arr(Rc::new(RefCell::new(info)));
        globals[ARGV] = Cell::Arr(Rc::new(RefCell::new(Array::default())));
        globals[ARGC] = Cell::Val(Value::Num(0.0));
        Interp {
            prog,
            host,
            globals,
            frames: Vec::new(),
            calls: Vec::new(),
            array_params: array_params(prog),
            record: Rc::from(""),
            fields: Vec::new(),
            split_done: true,
            split_pos: 0,
            dirty: false,
            nf: 0,
            record_split: Split::Default,
            field_mode: FieldMode::Fs,
            csv,
            paragraph: false,
            nr: 0.0,
            fnr: 0.0,
            regexes: HashMap::new(),
            rs_cache: None,
            fs_cache: None,
            outputs: Vec::new(),
            inputs: HashMap::new(),
            stdin: None,
            main: None,
            argi: 1,
            any_file: false,
            ranges: vec![false; prog.rules.len()],
            // gawk's seed before any `srand`.
            seed: 1.0,
            random: Random::new(1),
            out: BufWriter::with_capacity(64 * 1024, out),
            err,
            exit_code: 0,
            at: None,
            broken: false,
            print_buf: String::new(),
        }
    }

    /// Sets `ARGV` and `ARGC`.
    pub(super) fn set_args(&mut self, args: &[String]) {
        let argv = self.array_of(ARGV);
        let mut argv = argv.borrow_mut();
        for (i, a) in args.iter().enumerate() {
            argv.set(Rc::from(i.to_string()), Value::input(Rc::from(a.as_str())));
        }
        self.globals[ARGC] = Cell::Val(Value::Num(args.len() as f64));
    }

    fn array_of(&self, slot: usize) -> ArrayRef {
        match &self.globals[slot] {
            Cell::Arr(a) => a.clone(),
            _ => Rc::new(RefCell::new(Array::default())),
        }
    }

    /// A `-v` or command-line assignment.
    pub(super) fn assign_text(&mut self, name: &str, value: &str) -> R<()> {
        let Some(slot) = self.prog.globals.iter().position(|g| g == name) else {
            return Ok(());
        };
        let text = super::lex::Lexer::unescape(value);
        self.set_var(Var::Global(slot), Value::input(Rc::from(text.as_str())))
    }

    fn gstr(&self, slot: usize) -> Rc<str> {
        match &self.globals[slot] {
            Cell::Val(v) => v.text("%.6g"),
            _ => Rc::from(""),
        }
    }

    fn convfmt(&self) -> Rc<str> {
        self.gstr(CONVFMT)
    }

    /// Whether the variable `slot` still holds the very string `text` (the
    /// same allocation): a check per record that copies nothing, for the
    /// caches of what `RS` and `FS` were last made from. Sound because the
    /// cache keeps its `Rc` alive, so no other string can take its address;
    /// a false answer only means the slower comparison by value.
    fn holds(&self, slot: usize, text: &Rc<str>) -> bool {
        matches!(&self.globals[slot], Cell::Val(Value::Str(s) | Value::Input(s)) if Rc::ptr_eq(s, text))
    }

    /// Whether the variable `slot` is the empty string, as [`Self::gstr`]
    /// would give it (a number never converts to ""), without copying it.
    fn is_empty_text(&self, slot: usize) -> bool {
        match &self.globals[slot] {
            Cell::Val(Value::Str(s) | Value::Input(s)) => s.is_empty(),
            Cell::Val(Value::Num(_)) => false,
            _ => true,
        }
    }

    fn icase(&self) -> bool {
        matches!(&self.globals[IGNORECASE], Cell::Val(v) if v.truthy())
    }

    fn text(&self, v: &Value) -> Rc<str> {
        match v {
            Value::Num(_) => v.text(&self.convfmt()),
            _ => v.text(""),
        }
    }

    /// A value as `print` writes it: numbers through `OFMT`.
    fn out_text(&self, v: &Value) -> Rc<str> {
        match v {
            Value::Num(n) => Rc::from(num_to_str(*n, &self.gstr(OFMT))),
            _ => v.text(""),
        }
    }

    fn var_name(&self, v: Var) -> String {
        match v {
            Var::Global(i) => self.prog.globals[i].clone(),
            Var::Local(i) => {
                let f = self.calls.last().copied().unwrap_or(0);
                self.prog.funcs.get(f).and_then(|f| f.params.get(i).cloned()).unwrap_or_default()
            }
        }
    }

    fn cell(&mut self, v: Var) -> &mut Cell {
        match v {
            Var::Global(i) => &mut self.globals[i],
            Var::Local(i) => {
                let frame = self.frames.last_mut().expect("a local runs in a function");
                &mut frame[i]
            }
        }
    }

    fn get_var(&mut self, v: Var) -> R<Value> {
        match v {
            Var::Global(NF) => {
                self.ensure_split()?;
                return Ok(Value::Num(self.nf as f64));
            }
            Var::Global(NR) => return Ok(Value::Num(self.nr)),
            Var::Global(FNR) => return Ok(Value::Num(self.fnr)),
            _ => {}
        }
        match self.cell(v).clone() {
            Cell::Uninit => Ok(Value::Uninit),
            Cell::Val(x) => Ok(x),
            Cell::Arr(_) => fatal(format!("attempt to use array `{}' in a scalar context", self.var_name(v))),
        }
    }

    fn set_var(&mut self, v: Var, value: Value) -> R<()> {
        match v {
            Var::Global(NF) => return self.set_nf(value.num()),
            Var::Global(NR) => {
                self.nr = value.num().trunc();
                return Ok(());
            }
            Var::Global(FNR) => {
                self.fnr = value.num().trunc();
                return Ok(());
            }
            Var::Global(FS) => self.field_mode = FieldMode::Fs,
            Var::Global(FIELDWIDTHS) => self.field_mode = FieldMode::Widths,
            Var::Global(FPAT) => self.field_mode = FieldMode::Fpat,
            _ => {}
        }
        if matches!(self.cell(v), Cell::Arr(_)) {
            return fatal(format!("attempt to use array `{}' in a scalar context", self.var_name(v)));
        }
        *self.cell(v) = Cell::Val(value);
        Ok(())
    }

    fn array(&mut self, v: Var) -> R<ArrayRef> {
        match self.cell(v) {
            Cell::Arr(a) => Ok(a.clone()),
            Cell::Uninit => {
                let a: ArrayRef = Rc::default();
                *self.cell(v) = Cell::Arr(a.clone());
                Ok(a)
            }
            Cell::Val(_) => fatal(format!("attempt to use scalar `{}' as an array", self.var_name(v))),
        }
    }

    /// An array argument of a built-in function.
    fn array_arg(&mut self, e: &Expr, func: &str, nth: &str) -> R<ArrayRef> {
        match e {
            Expr::Var(v) => self.array(*v),
            _ => fatal(format!("{func}: {nth} argument is not an array")),
        }
    }

    // Records and fields.

    fn split_mode(&mut self) -> R<Split> {
        if self.csv && self.field_mode == FieldMode::Fs {
            return Ok(Split::Csv);
        }
        Ok(match self.field_mode {
            FieldMode::Widths => {
                let text = self.gstr(FIELDWIDTHS);
                let mut widths = Vec::new();
                for w in text.split_whitespace() {
                    let w = w.rsplit(':').next().unwrap_or(w);
                    match w.parse::<usize>() {
                        Ok(n) => widths.push(n),
                        Err(_) if w == "*" => widths.push(usize::MAX),
                        Err(_) => return fatal(format!("invalid FIELDWIDTHS value, for field {}, near `{w}'", widths.len() + 1)),
                    }
                }
                Split::Widths(widths)
            }
            FieldMode::Fpat => Split::Fpat(self.gstr(FPAT)),
            FieldMode::Fs => {
                // Asked for every record: made again only when FS changes.
                if let Some((made_from, split)) = &self.fs_cache
                    && self.holds(FS, made_from)
                {
                    return Ok(split.clone());
                }
                let fs = self.gstr(FS);
                match &self.fs_cache {
                    Some((made_from, split)) if *made_from == fs => split.clone(),
                    _ => {
                        let split = fs_split(&fs);
                        self.fs_cache = Some((fs, split.clone()));
                        split
                    }
                }
            }
        })
    }

    fn set_record(&mut self, text: Rc<str>) -> R<()> {
        self.record = text;
        self.split_done = false;
        self.split_pos = 0;
        self.dirty = false;
        // A new record: the old fields name places in the old text, so
        // they go now, not when the split runs — a stopped split resumes
        // into this same vector, and must not find the old fields in it.
        self.fields.clear();
        self.record_split = self.split_mode()?;
        self.paragraph = self.is_empty_text(RS);
        Ok(())
    }

    fn ensure_split(&mut self) -> R<()> {
        if self.split_done {
            return Ok(());
        }
        // The span split borrows the record, its split and the fields
        // where they live: cloning the record and the split and taking
        // the fields out and putting them back was paid on every field
        // read that resumed a split (F23).
        let (handled, _, _) = split_spans(&mut self.fields, &self.record, self.split_pos, usize::MAX, &self.record_split, self.paragraph);
        if handled {
            self.nf = self.fields.len();
            self.split_done = true;
            self.split_pos = 0;
            return Ok(());
        }
        // Not a span split: `split_text` makes all the fields at
        // once. A stopped split never reaches here — only a span split
        // stops — so `fields` is empty, as before.
        let record = self.record.clone();
        let mode = self.record_split.clone();
        let (texts, _) = self.split_text(&record, &mode, self.paragraph, false)?;
        self.fields.extend(texts.into_iter().map(|t| Field::Val(Value::input(t))));
        self.nf = self.fields.len();
        self.split_done = true;
        self.split_pos = 0;
        Ok(())
    }

    /// Fields up to `n` (from 1), split only that far: a sum over `$11`
    /// does not pay for scanning fields 12 and 13, and a `$1` does not pay
    /// for the rest of the record. `NF` stays unknown until a full split
    /// (see [`Self::ensure_split`]), so nothing here reads `self.nf`: a
    /// field past the end is 0 only once the split is complete, which
    /// `fields.len()` shows — `ensure_split_upto(n)` either finds `n`
    /// fields or reaches the end of the record.
    fn ensure_split_upto(&mut self, n: usize) -> R<()> {
        if self.split_done || self.fields.len() >= n {
            return Ok(());
        }
        let (handled, complete, next) = split_spans(&mut self.fields, &self.record, self.split_pos, n, &self.record_split, self.paragraph);
        if handled {
            self.split_pos = next;
            if complete {
                self.nf = self.fields.len();
                self.split_done = true;
                self.split_pos = 0;
            }
            Ok(())
        } else {
            // Not a span split: make all the fields at once, as
            // `ensure_split` does.
            let record = self.record.clone();
            let mode = self.record_split.clone();
            let (texts, _) = self.split_text(&record, &mode, self.paragraph, false)?;
            self.fields.extend(texts.into_iter().map(|t| Field::Val(Value::input(t))));
            self.nf = self.fields.len();
            self.split_done = true;
            self.split_pos = 0;
            Ok(())
        }
    }

    /// Field `i` (from 0) as a value, made from its place in the record the
    /// first time it is asked for.
    fn field(&mut self, i: usize) -> Value {
        let value = match &self.fields[i] {
            Field::At(start, end) => Value::input(Rc::from(&self.record[*start..*end])),
            Field::Val(v) => return v.clone(),
        };
        self.fields[i] = Field::Val(value.clone());
        value
    }

    /// Field `n` (from 1; 0 is the record) as a number, read straight from
    /// the record's text: a sum over a field parses without making a value
    /// for it (F23: the value's allocation was ~10 ms of the sum workload
    /// on the 0.0.8 release build). It is the same number `get_field`
    /// would give: a place in the record is parsed as input, a set field
    /// is its value's number, and a field past `NF` is 0.
    fn field_num(&mut self, n: usize) -> R<f64> {
        if n == 0 {
            self.rebuild();
            let record = &self.record;
            return Ok(value::looks_numeric(record).unwrap_or_else(|| value::str_to_num(record)));
        }
        self.ensure_split_upto(n)?;
        if n > self.fields.len() {
            return Ok(0.0);
        }
        Ok(match &self.fields[n - 1] {
            Field::At(start, end) => {
                let (start, end) = (*start, *end);
                let text = &self.record[start..end];
                value::looks_numeric(text).unwrap_or_else(|| value::str_to_num(text))
            }
            Field::Val(v) => v.num(),
        })
    }

    /// An expression as a number, reading a field straight from the record
    /// instead of making a value for it first (see [`Self::field_num`]).
    fn num(&mut self, e: &Expr) -> R<f64> {
        match e {
            Expr::Field(i) => {
                let n = self.field_index(i)?;
                self.field_num(n)
            }
            _ => Ok(self.eval(e)?.num()),
        }
    }

    fn rebuild(&mut self) {
        if !self.dirty {
            return;
        }
        // A dirty record was fully split: only `set_field` and `set_nf`
        // set `dirty`, and both split the whole record first, so `nf`
        // is exact here even though a read may have split only part-way.
        let ofs = self.gstr(OFS);
        // Every field becomes a value first: a place would name the old record.
        let mut parts: Vec<Rc<str>> = Vec::with_capacity(self.nf);
        for i in 0..self.nf {
            let value = self.field(i);
            parts.push(self.text(&value));
        }
        self.record = Rc::from(parts.join(&*ofs));
        self.dirty = false;
    }

    fn get_field(&mut self, n: usize) -> R<Value> {
        if n == 0 {
            self.rebuild();
            return Ok(Value::input(self.record.clone()));
        }
        self.ensure_split_upto(n)?;
        Ok(if n <= self.fields.len() { self.field(n - 1) } else { Value::Uninit })
    }

    fn set_field(&mut self, n: usize, value: Value) -> R<()> {
        if n == 0 {
            let text = self.text(&value);
            return self.set_record(text);
        }
        self.ensure_split()?;
        if n > self.nf {
            self.fields.resize(n, Field::Val(Value::str("")));
            self.nf = n;
        }
        self.fields[n - 1] = Field::Val(value);
        self.dirty = true;
        Ok(())
    }

    fn set_nf(&mut self, n: f64) -> R<()> {
        self.ensure_split()?;
        if n < 0.0 {
            return fatal("NF set to negative value");
        }
        let n = n as usize;
        self.fields.resize(n, Field::Val(Value::str("")));
        self.nf = n;
        self.dirty = true;
        Ok(())
    }

    /// `text` split as `mode` says; with `seps`, the separators too.
    fn split_text(&mut self, text: &str, mode: &Split, paragraph: bool, seps: bool) -> R<Pieces> {
        let mut fields: Vec<Rc<str>> = Vec::new();
        let mut separators: Vec<Rc<str>> = Vec::new();
        if text.is_empty() {
            return Ok((fields, separators));
        }
        match mode {
            Split::Default => {
                let blank = |c: char| c == ' ' || c == '\t' || c == '\n';
                let mut start = None;
                let mut sep_start = 0;
                for (i, c) in text.char_indices() {
                    match (blank(c), start) {
                        (false, None) => {
                            if seps {
                                separators.push(Rc::from(&text[sep_start..i]));
                            }
                            start = Some(i);
                        }
                        (true, Some(s)) => {
                            fields.push(Rc::from(&text[s..i]));
                            start = None;
                            sep_start = i;
                        }
                        _ => {}
                    }
                }
                match start {
                    Some(s) => {
                        fields.push(Rc::from(&text[s..]));
                        if seps {
                            separators.push(Rc::from(""));
                        }
                    }
                    None if seps => separators.push(Rc::from(&text[sep_start..])),
                    None => {}
                }
            }
            Split::Char(c) => {
                // A one-ASCII-character separator is literal: `IGNORECASE`
                // governs a regular-expression separator, not this one, so
                // toggling it can never change (or redo) this split. A
                // separator gawk reaches through its regex path -- a
                // multibyte character, or any character in paragraph mode,
                // where the separator is `(c)|\n` -- obeys `IGNORECASE` as a
                // regex separator does; those splits are made whole at the
                // first field access and never resumed, so a later toggle
                // cannot redo or duplicate them. Paragraph mode still splits
                // at newlines too.
                let icase = self.icase() && c.is_alphabetic() && (!c.is_ascii() || paragraph);
                let mut start = 0;
                for (i, ch) in text.char_indices() {
                    let hit = ch == *c || (icase && ch.to_lowercase().eq(c.to_lowercase())) || (paragraph && ch == '\n');
                    if hit {
                        fields.push(Rc::from(&text[start..i]));
                        separators.push(Rc::from(&text[i..i + ch.len_utf8()]));
                        start = i + ch.len_utf8();
                    }
                }
                fields.push(Rc::from(&text[start..]));
            }
            Split::Each => {
                for (i, c) in text.char_indices() {
                    fields.push(Rc::from(&text[i..i + c.len_utf8()]));
                    separators.push(Rc::from(""));
                }
            }
            Split::Regex(fs) => {
                let pattern: Rc<str> = if paragraph { Rc::from(format!("({fs})|\n")) } else { fs.clone() };
                let re = self.regex(&pattern)?;
                let mut start = 0;
                let mut from = 0;
                while from <= text.len() {
                    let Some((s, e)) = self.find(&re, text, from)? else { break };
                    if s == e {
                        if s >= text.len() {
                            break;
                        }
                        from = s + char_len(text, s);
                        continue;
                    }
                    fields.push(Rc::from(&text[start..s]));
                    separators.push(Rc::from(&text[s..e]));
                    start = e;
                    from = e;
                }
                fields.push(Rc::from(&text[start..]));
            }
            Split::Widths(widths) => {
                let chars: Vec<(usize, char)> = text.char_indices().collect();
                let mut at = 0;
                for &w in widths {
                    if at >= chars.len() {
                        break;
                    }
                    let end = at.saturating_add(w).min(chars.len());
                    let s = chars[at].0;
                    let e = if end == chars.len() { text.len() } else { chars[end].0 };
                    fields.push(Rc::from(&text[s..e]));
                    at = end;
                }
            }
            Split::Fpat(pattern) => {
                let re = self.regex(pattern)?;
                let (f, s) = self.pattern_split(&re, text)?;
                fields = f;
                separators = s;
            }
            Split::Csv => {
                let chars: Vec<char> = text.chars().collect();
                let mut i = 0;
                loop {
                    let mut field = String::new();
                    if chars.get(i) == Some(&'"') {
                        i += 1;
                        while i < chars.len() {
                            if chars[i] == '"' {
                                if chars.get(i + 1) == Some(&'"') {
                                    field.push('"');
                                    i += 2;
                                    continue;
                                }
                                i += 1;
                                break;
                            }
                            field.push(chars[i]);
                            i += 1;
                        }
                    }
                    while i < chars.len() && chars[i] != ',' {
                        field.push(chars[i]);
                        i += 1;
                    }
                    fields.push(Rc::from(field.as_str()));
                    if i >= chars.len() {
                        break;
                    }
                    separators.push(Rc::from(","));
                    i += 1;
                }
            }
        }
        Ok((fields, separators))
    }

    /// `patsplit` and `FPAT`: the matches, and the text around them.
    fn pattern_split(&mut self, re: &Rc<RefCell<Regex>>, text: &str) -> R<Pieces> {
        let mut fields = Vec::new();
        let mut seps = Vec::new();
        let mut pos = 0;
        let mut last = 0;
        let mut after_nonempty: Option<usize> = None;
        while pos <= text.len() {
            let Some((s, e)) = self.find(re, text, pos)? else { break };
            if s == e && after_nonempty == Some(s) {
                if s >= text.len() {
                    break;
                }
                pos = s + char_len(text, s);
                continue;
            }
            seps.push(Rc::from(&text[last..s]));
            fields.push(Rc::from(&text[s..e]));
            last = e;
            if s == e {
                if s >= text.len() {
                    break;
                }
                pos = s + char_len(text, s);
            } else {
                pos = e;
                after_nonempty = Some(e);
            }
        }
        seps.push(Rc::from(&text[last..]));
        Ok((fields, seps))
    }

    // Regular expressions.

    fn regex(&mut self, text: &str) -> R<Rc<RefCell<Regex>>> {
        let icase = self.icase();
        let key = (Rc::from(text), icase);
        if let Some(re) = self.regexes.get(&key) {
            return Ok(re.clone());
        }
        let gnu = gnu_text(text);
        let parsed = match gnu_regex::parse_sed(&gnu, Syntax::Extended, icase, false) {
            Ok(p) => p,
            Err(e) => return fatal(format!("{e}: /{text}/")),
        };
        let re = match Regex::new(parsed, gnu.into_bytes(), icase, false) {
            Ok(r) => Rc::new(RefCell::new(r)),
            Err(e) => return fatal(format!("{e}: /{text}/")),
        };
        if self.regexes.len() > 1000 {
            self.regexes.clear();
        }
        self.regexes.insert(key, re.clone());
        Ok(re)
    }

    /// The regular expression an argument stands for: a constant, or a
    /// value's text.
    fn regex_arg(&mut self, e: &Expr) -> R<Rc<RefCell<Regex>>> {
        let prog = self.prog;
        match e {
            Expr::Regex(id) => self.regex(&prog.regexes[*id]),
            Expr::Group(inner) => self.regex_arg(inner),
            _ => {
                let v = self.eval(e)?;
                let t = self.text(&v);
                self.regex(&t)
            }
        }
    }

    /// The first match at or after byte `from`.
    fn find(&mut self, re: &Rc<RefCell<Regex>>, text: &str, from: usize) -> R<Option<(usize, usize)>> {
        let mut regs = Vec::new();
        match re.borrow_mut().search(text.as_bytes(), from, false, &mut regs) {
            Ok(true) => Ok(regs.first().copied().flatten()),
            Ok(false) => Ok(None),
            Err(e) => fatal(e),
        }
    }

    /// The first match with its groups.
    fn find_groups(&mut self, re: &Rc<RefCell<Regex>>, text: &str, from: usize) -> R<Option<Groups>> {
        let mut regs = Vec::new();
        match re.borrow_mut().search(text.as_bytes(), from, true, &mut regs) {
            Ok(true) => Ok(Some(regs)),
            Ok(false) => Ok(None),
            Err(e) => fatal(e),
        }
    }

    fn matches(&mut self, re: &Rc<RefCell<Regex>>, text: &str) -> R<bool> {
        Ok(self.find(re, text, 0)?.is_some())
    }

    // Evaluation.

    fn key(&mut self, keys: &[Expr]) -> R<Rc<str>> {
        if keys.len() == 1 {
            let v = self.eval(&keys[0])?;
            return Ok(self.text(&v));
        }
        let subsep = self.gstr(SUBSEP);
        let mut parts = Vec::with_capacity(keys.len());
        for k in keys {
            let v = self.eval(k)?;
            parts.push(self.text(&v));
        }
        Ok(Rc::from(parts.join(&*subsep)))
    }

    fn field_index(&mut self, e: &Expr) -> R<usize> {
        // A constant index, as most are, needs no evaluation: the general
        // `eval` costs more than the field (GoAWK compiles it to FieldInt).
        let n = match e {
            Expr::Num(n) => n.trunc(),
            _ => self.eval(e)?.num().trunc(),
        };
        if n < 0.0 {
            return fatal(format!("attempt to access field {n}"));
        }
        Ok(n as usize)
    }

    fn place(&mut self, e: &Expr) -> R<Place> {
        match e {
            Expr::Var(v) => Ok(Place::Var(*v)),
            Expr::Field(i) => Ok(Place::Field(self.field_index(i)?)),
            Expr::Index(v, keys) => {
                let key = self.key(keys)?;
                let a = self.array(*v)?;
                Ok(Place::Elem(a, key))
            }
            Expr::Group(inner) => self.place(inner),
            _ => fatal("attempt to assign to a value that is not a variable"),
        }
    }

    fn get_place(&mut self, p: &Place) -> R<Value> {
        match p {
            Place::Var(v) => self.get_var(*v),
            Place::Field(n) => self.get_field(*n),
            Place::Elem(a, k) => Ok(a.borrow_mut().get_or_insert(k)),
        }
    }

    fn set_place(&mut self, p: &Place, v: Value) -> R<()> {
        match p {
            Place::Var(var) => self.set_var(*var, v),
            Place::Field(n) => self.set_field(*n, v),
            Place::Elem(a, k) => {
                a.borrow_mut().set(k.clone(), v);
                Ok(())
            }
        }
    }

    fn arith(&self, op: BinOp, a: f64, b: f64, assign: bool) -> R<f64> {
        Ok(match op {
            BinOp::Add => a + b,
            BinOp::Sub => a - b,
            BinOp::Mul => a * b,
            BinOp::Div => {
                if b == 0.0 {
                    return fatal(if assign { "division by zero attempted in `/='" } else { "division by zero attempted" });
                }
                a / b
            }
            BinOp::Mod => {
                if b == 0.0 {
                    return fatal(if assign { "division by zero attempted in `%='" } else { "division by zero attempted in `%'" });
                }
                a % b
            }
            BinOp::Pow => {
                if b == b.trunc() && b.abs() < 1e9 {
                    a.powi(b as i32)
                } else {
                    a.powf(b)
                }
            }
        })
    }

    fn compare_values(&self, op: CmpOp, a: &Value, b: &Value) -> bool {
        let convfmt = self.convfmt();
        let numeric = a.number().is_some() && b.number().is_some();
        let ord = if !numeric && self.icase() {
            let x = a.text(&convfmt).to_lowercase();
            let y = b.text(&convfmt).to_lowercase();
            Some(x.as_bytes().cmp(y.as_bytes()))
        } else {
            compare(a, b, &convfmt)
        };
        let Some(ord) = ord else { return op == CmpOp::Ne };
        match op {
            CmpOp::Lt => ord.is_lt(),
            CmpOp::Le => ord.is_le(),
            CmpOp::Gt => ord.is_gt(),
            CmpOp::Ge => ord.is_ge(),
            CmpOp::Eq => ord.is_eq(),
            CmpOp::Ne => ord.is_ne(),
        }
    }

    pub(super) fn eval(&mut self, e: &Expr) -> R<Value> {
        let b = |x: bool| Value::Num(if x { 1.0 } else { 0.0 });
        Ok(match e {
            Expr::Num(n) => Value::Num(*n),
            Expr::Str(s) => Value::Str(s.clone()),
            Expr::Regex(_) => {
                let re = self.regex_arg(e)?;
                self.rebuild();
                let record = self.record.clone();
                b(self.matches(&re, &record)?)
            }
            Expr::Var(v) => self.get_var(*v)?,
            Expr::Field(i) => {
                let n = self.field_index(i)?;
                self.get_field(n)?
            }
            Expr::Index(v, keys) => {
                let key = self.key(keys)?;
                let a = self.array(*v)?;
                a.borrow_mut().get_or_insert(&key)
            }
            Expr::Group(inner) => self.eval(inner)?,
            Expr::List(_) => return fatal("syntax error: a list is only allowed before `in'"),
            Expr::Assign(op, target, value) => {
                let place = self.place(target)?;
                let v = match op {
                    None => self.eval(value)?,
                    Some(op) => {
                        let old = match &place {
                            Place::Field(n) => self.field_num(*n)?,
                            _ => self.get_place(&place)?.num(),
                        };
                        let rhs = self.num(value)?;
                        Value::Num(self.arith(*op, old, rhs, true)?)
                    }
                };
                self.set_place(&place, v.clone())?;
                v
            }
            Expr::Cond(c, yes, no) => {
                if self.eval(c)?.truthy() {
                    self.eval(yes)?
                } else {
                    self.eval(no)?
                }
            }
            Expr::And(x, y) => b(self.eval(x)?.truthy() && self.eval(y)?.truthy()),
            Expr::Or(x, y) => b(self.eval(x)?.truthy() || self.eval(y)?.truthy()),
            Expr::Not(x) => b(!self.eval(x)?.truthy()),
            Expr::Neg(x) => Value::Num(-self.eval(x)?.num()),
            Expr::Plus(x) => Value::Num(self.eval(x)?.num()),
            Expr::Bin(op, x, y) => {
                let a = self.num(x)?;
                let c = self.num(y)?;
                Value::Num(self.arith(*op, a, c, false)?)
            }
            Expr::Cmp(op, x, y) => {
                let a = self.eval(x)?;
                let c = self.eval(y)?;
                b(self.compare_values(*op, &a, &c))
            }
            Expr::Match(negated, x, y) => {
                let v = self.eval(x)?;
                let t = self.text(&v);
                let re = self.regex_arg(y)?;
                b(self.matches(&re, &t)? != *negated)
            }
            Expr::In(keys, v) => {
                let key = self.key(keys)?;
                let a = self.array(*v)?;
                b(a.borrow().contains(&key))
            }
            Expr::Concat(x, y) => {
                let a = self.eval(x)?;
                let a = self.text(&a);
                let c = self.eval(y)?;
                let c = self.text(&c);
                let mut s = String::with_capacity(a.len() + c.len());
                s.push_str(&a);
                s.push_str(&c);
                Value::Str(Rc::from(s))
            }
            Expr::Incr { pre, delta, target } => {
                let place = self.place(target)?;
                let old = match &place {
                    Place::Field(n) => self.field_num(*n)?,
                    _ => self.get_place(&place)?.num(),
                };
                let new = old + delta;
                self.set_place(&place, Value::Num(new))?;
                Value::Num(if *pre { new } else { old })
            }
            Expr::Call(f, args) => self.call(*f, args)?,
            Expr::Indirect(v, args) => {
                let name = self.get_var(*v)?;
                let name = self.text(&name);
                if let Some(f) = self.prog.funcs.iter().position(|f| *f.name == *name) {
                    self.call(f, args)?
                } else if let Some(builtin) = Builtin::named(&name) {
                    self.builtin(builtin, args)?
                } else {
                    return fatal(format!("function `{name}' not defined"));
                }
            }
            Expr::Builtin(builtin, args) => self.builtin(*builtin, args)?,
            Expr::Getline { source, target } => self.getline(source, target.as_deref())?,
        })
    }

    fn call(&mut self, f: usize, args: &[Expr]) -> R<Value> {
        let prog = self.prog;
        let func = &prog.funcs[f];
        if args.len() > func.params.len() {
            return fatal(format!("function `{}' called with more arguments than declared", func.name));
        }
        let mut frame = Vec::with_capacity(func.params.len());
        for (j, a) in args.iter().enumerate() {
            let cell = match a {
                Expr::Var(v) => match self.cell(*v).clone() {
                    Cell::Arr(rc) => Cell::Arr(rc),
                    Cell::Uninit if self.array_params[f][j] => Cell::Arr(self.array(*v)?),
                    Cell::Uninit => Cell::Uninit,
                    Cell::Val(_) => Cell::Val(self.get_var(*v)?),
                },
                _ => match self.eval(a)? {
                    Value::Uninit => Cell::Uninit,
                    v => Cell::Val(v),
                },
            };
            frame.push(cell);
        }
        frame.resize(func.params.len(), Cell::Uninit);
        if self.frames.len() > 20_000 {
            return fatal("function call nesting too deep");
        }
        self.frames.push(frame);
        self.calls.push(f);
        let result = self.block(&func.body);
        self.frames.pop();
        self.calls.pop();
        match result {
            Ok(()) => Ok(Value::Uninit),
            Err(Jump::Return(v)) => Ok(v),
            Err(other) => Err(other),
        }
    }

    // Statements.

    fn block(&mut self, stmts: &[Stmt]) -> R<()> {
        for s in stmts {
            self.exec(s)?;
        }
        Ok(())
    }

    fn exec(&mut self, s: &Stmt) -> R<()> {
        self.at = Some(s.at);
        match &s.kind {
            StmtKind::Expr(e) => {
                self.eval(e)?;
            }
            StmtKind::Print { args, printf, redirect } => self.print(args, *printf, redirect.as_ref())?,
            StmtKind::If(c, yes, no) => {
                if self.eval(c)?.truthy() {
                    self.exec(yes)?;
                } else if let Some(no) = no {
                    self.exec(no)?;
                }
            }
            StmtKind::While(c, body) => {
                while self.eval(c)?.truthy() {
                    match self.exec(body) {
                        Err(Jump::Break) => break,
                        Err(Jump::Continue) | Ok(()) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            StmtKind::Do(body, c) => loop {
                match self.exec(body) {
                    Err(Jump::Break) => break,
                    Err(Jump::Continue) | Ok(()) => {}
                    Err(e) => return Err(e),
                }
                if !self.eval(c)?.truthy() {
                    break;
                }
            },
            StmtKind::For(init, cond, step, body) => {
                if let Some(init) = init {
                    self.exec(init)?;
                }
                loop {
                    if let Some(c) = cond
                        && !self.eval(c)?.truthy()
                    {
                        break;
                    }
                    match self.exec(body) {
                        Err(Jump::Break) => break,
                        Err(Jump::Continue) | Ok(()) => {}
                        Err(e) => return Err(e),
                    }
                    if let Some(step) = step {
                        self.exec(step)?;
                    }
                }
            }
            StmtKind::ForIn(var, array, body) => {
                let a = self.array(*array)?;
                let keys = self.ordered_keys(&a);
                for k in keys {
                    if !a.borrow().contains(&k) {
                        continue;
                    }
                    self.set_var(*var, Value::input(k))?;
                    match self.exec(body) {
                        Err(Jump::Break) => break,
                        Err(Jump::Continue) | Ok(()) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            StmtKind::Block(stmts) => self.block(stmts)?,
            StmtKind::Next => return Err(Jump::Next),
            StmtKind::NextFile => return Err(Jump::NextFile),
            StmtKind::Exit(code) => {
                if let Some(code) = code {
                    self.exit_code = self.eval(code)?.num() as i32;
                }
                return Err(Jump::Exit);
            }
            StmtKind::Return(v) => {
                let v = match v {
                    Some(e) => self.eval(e)?,
                    None => Value::Uninit,
                };
                return Err(Jump::Return(v));
            }
            StmtKind::Break => return Err(Jump::Break),
            StmtKind::Continue => return Err(Jump::Continue),
            StmtKind::Delete(v, keys) => {
                let a = self.array(*v)?;
                match keys {
                    None => a.borrow_mut().clear(),
                    Some(keys) => {
                        let k = self.key(keys)?;
                        a.borrow_mut().remove(&k);
                    }
                }
            }
            StmtKind::Switch(subject, cases) => {
                let v = self.eval(subject)?;
                let text = self.text(&v);
                let mut start = None;
                for (i, (label, _)) in cases.iter().enumerate() {
                    let hit = match label {
                        None => false,
                        Some(Label::Num(n)) => match v.number() {
                            Some(x) if !matches!(v, Value::Uninit) => x == *n,
                            _ => *text == *num_to_str(*n, "%.6g"),
                        },
                        Some(Label::Str(s)) => *text == **s,
                        Some(Label::Regex(id)) => {
                            let prog = self.prog;
                            let re = self.regex(&prog.regexes[*id])?;
                            self.matches(&re, &text)?
                        }
                    };
                    if hit {
                        start = Some(i);
                        break;
                    }
                }
                let start = start.or_else(|| cases.iter().position(|(l, _)| l.is_none()));
                if let Some(start) = start {
                    for (_, body) in &cases[start..] {
                        match self.block(body) {
                            Err(Jump::Break) => return Ok(()),
                            Ok(()) => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
            StmtKind::Nop => {}
        }
        Ok(())
    }

    /// An array's keys in `PROCINFO["sorted_in"]` order.
    fn ordered_keys(&self, a: &ArrayRef) -> Vec<Rc<str>> {
        let how = match &self.globals[PROCINFO] {
            Cell::Arr(info) => info.borrow().get("sorted_in").map(|v| v.text("%.6g")),
            _ => None,
        };
        let a = a.borrow();
        let mut keys = a.keys();
        let Some(how) = how else { return keys };
        let num = |k: &str| value::str_to_num(k);
        let val = |k: &str| a.get(k).cloned().unwrap_or(Value::Uninit);
        let by_value = |x: &Value, y: &Value| sort_order(x, y);
        match &*how {
            "@ind_str_asc" => keys.sort_by(|x, y| x.as_bytes().cmp(y.as_bytes())),
            "@ind_str_desc" => keys.sort_by(|x, y| y.as_bytes().cmp(x.as_bytes())),
            "@ind_num_asc" => keys.sort_by(|x, y| num(x).total_cmp(&num(y)).then_with(|| x.cmp(y))),
            "@ind_num_desc" => keys.sort_by(|x, y| num(y).total_cmp(&num(x)).then_with(|| y.cmp(x))),
            "@val_type_asc" | "@val_str_asc" | "@val_num_asc" => {
                keys.sort_by(|x, y| by_value(&val(x), &val(y)).then_with(|| x.cmp(y)));
            }
            "@val_type_desc" | "@val_str_desc" | "@val_num_desc" => {
                keys.sort_by(|x, y| by_value(&val(y), &val(x)).then_with(|| y.cmp(x)));
            }
            _ => {}
        }
        keys
    }

    // Output.

    fn print(&mut self, args: &[Expr], printf: bool, redirect: Option<&Redirect>) -> R<()> {
        // One scratch line, kept between prints: a print a record builds
        // a fresh `String` per record otherwise, and the allocation was
        // most of the print workload's time (F23: standalone micro-bench,
        // 200k records: a fresh `String` per line 27.4 ms, a reused one
        // 2.8 ms). Taken out here so `print_field` can still borrow it
        // while `self` is borrowed; put back on every exit, so a print
        // inside an argument's function call takes the empty buffer, not
        // this line.
        let mut text = std::mem::take(&mut self.print_buf);
        text.clear();
        let result = self.print_into(&mut text, args, printf, redirect);
        self.print_buf = text;
        result
    }

    fn print_into(&mut self, text: &mut String, args: &[Expr], printf: bool, redirect: Option<&Redirect>) -> R<()> {
        if printf {
            let mut values = Vec::with_capacity(args.len());
            for a in args {
                values.push(self.eval(a)?);
            }
            let fmt = self.text(&values[0]);
            match value::format(&fmt, &values[1..], &self.convfmt()) {
                Ok(s) => *text = s,
                Err(e) => return fatal(e.0),
            }
        } else {
            if args.is_empty() {
                self.rebuild();
                text.push_str(&self.record);
            } else {
                let ofs = self.gstr(OFS);
                // Fields of fixed index only: split once, up to the
                // largest of them, instead of resuming the split at
                // every argument (F23). No argument can then change
                // the record, `OFS` or anything else between fields,
                // so the output order and the `ORS` and redirect
                // evaluation after the arguments are as they were;
                // anything else keeps the argument-by-argument path.
                if let Some(max) = Self::fixed_field_max(args)
                    && max > 0
                {
                    self.ensure_split_upto(max)?;
                }
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        text.push_str(&ofs);
                    }
                    match a {
                        Expr::Field(fi) => self.print_field(&mut *text, fi)?,
                        _ => {
                            let v = self.eval(a)?;
                            text.push_str(&self.out_text(&v));
                        }
                    }
                }
            }
            text.push_str(&self.gstr(ORS));
        }
        if text.is_ascii() {
            // No stand-ins to restore: the line's bytes are its text.
            // Encode would return those same bytes borrowed anyway --
            // it allocates only when a lead stand-in pair is present,
            // which ASCII never has -- so this trades its pair scan
            // for the `is_ascii` scan, for redirected lines too (F23:
            // standard output already took this path).
            return self.write(redirect, text.as_bytes());
        }
        let bytes = rawbytes::encode(text);
        self.write(redirect, &bytes)
    }

    /// The largest field index a `print` asks for, when every argument
    /// is a field of fixed index (`$1`, `$5`, `$13`, `$0`): the one
    /// split such a print needs before its arguments are written.
    /// `None` for anything else — a dynamic index, `NF`, an assignment,
    /// a call, any other expression — whose evaluation must stay in
    /// argument order. A negative constant is `None` too, so its fatal
    /// still happens where the argument stands, after the fields
    /// before it; a fraction truncates and a huge index saturates,
    /// exactly as `field_index` reads them. No allocation: the
    /// arguments themselves are only inspected.
    fn fixed_field_max(args: &[Expr]) -> Option<usize> {
        let mut max = 0;
        for arg in args {
            let Expr::Field(index) = arg else { return None };
            let Expr::Num(n) = **index else { return None };
            let n = n.trunc();
            if n < 0.0 || n.is_nan() {
                return None;
            }
            max = max.max(n as usize);
        }
        Some(max)
    }

    /// A field as `print` writes it, straight from the record when it
    /// still lives there: no value is made for it (F23: the value's
    /// allocation was ~9 ms per printed field on the print workload).
    /// A set field is its value's text, and a field past `NF` is empty,
    /// as `get_field` gives them.
    fn print_field(&mut self, text: &mut String, fi: &Expr) -> R<()> {
        let n = self.field_index(fi)?;
        if n == 0 {
            self.rebuild();
            text.push_str(&self.record);
            return Ok(());
        }
        self.ensure_split_upto(n)?;
        if n > self.fields.len() {
            return Ok(());
        }
        match &self.fields[n - 1] {
            Field::At(start, end) => {
                let (start, end) = (*start, *end);
                text.push_str(&self.record[start..end]);
            }
            Field::Val(v) => {
                let t = self.out_text(v);
                text.push_str(&t);
            }
        }
        Ok(())
    }

    fn write(&mut self, redirect: Option<&Redirect>, bytes: &[u8]) -> R<()> {
        let (target, append, pipe) = match redirect {
            None => return self.write_stdout(bytes),
            Some(Redirect::File(e)) => (e, false, false),
            Some(Redirect::Append(e)) => (e, true, false),
            Some(Redirect::Pipe(e)) => (e, false, true),
        };
        // The target is evaluated after the printed arguments, once a
        // print, as before; a literal target, as most are, needs no
        // evaluation, and the name stays the shared string it already is
        // until a new output must own it (F23: a fresh `String` for the
        // name was an allocation per redirected record).
        let name = match target {
            Expr::Str(s) => s.clone(),
            _ => {
                let value = self.eval(target)?;
                self.text(&value)
            }
        };
        if !pipe {
            match &*name {
                "/dev/stdout" | "-" => return self.write_stdout(bytes),
                "/dev/stderr" => {
                    let _ = self.out.flush();
                    let _ = self.err.write_all(bytes);
                    let _ = self.err.flush();
                    return Ok(());
                }
                _ => {}
            }
        }
        let i = match self.outputs.iter().position(|(n, _)| n.as_str() == &*name) {
            Some(i) => i,
            None => {
                // Buffered as standard output is: the default 8 KiB
                // buffer turned a print a record into a write every few
                // hundred records (F23).
                let output = if pipe {
                    Output::Pipe(Vec::new())
                } else if let Some(file) = (self.host.device)(&name) {
                    Output::File(BufWriter::with_capacity(64 * 1024, Box::new(file)))
                } else {
                    let path = (self.host.path)(&name);
                    let file = if append { File::options().append(true).create(true).open(&path) } else { File::create(&path) };
                    match file {
                        Ok(f) => Output::File(BufWriter::with_capacity(64 * 1024, Box::new(f))),
                        Err(e) => return fatal(format!("cannot redirect to `{name}': {}", os_error_text(&e))),
                    }
                };
                self.outputs.push((name.to_string(), output));
                self.outputs.len() - 1
            }
        };
        match &mut self.outputs[i].1 {
            Output::Pipe(buf) => buf.extend_from_slice(bytes),
            Output::File(f) => {
                if let Err(e) = f.write_all(bytes) {
                    return fatal(format!("print to \"{name}\" failed ({})", os_error_text(&e)));
                }
            }
        }
        Ok(())
    }

    fn write_stdout(&mut self, bytes: &[u8]) -> R<()> {
        if let Err(e) = self.out.write_all(bytes) {
            return self.stdout_failed(&e);
        }
        Ok(())
    }

    fn stdout_failed<T>(&mut self, e: &io::Error) -> R<T> {
        if e.kind() == io::ErrorKind::BrokenPipe {
            self.broken = true;
            self.exit_code = i32::from(BROKEN_PIPE_STATUS);
            return Err(Jump::Exit);
        }
        fatal(format!("print to \"standard output\" failed ({})", os_error_text(e)))
    }

    fn flush_all(&mut self) -> R<()> {
        if let Err(e) = self.out.flush() {
            return self.stdout_failed(&e);
        }
        for (_, o) in &mut self.outputs {
            if let Output::File(f) = o {
                let _ = f.flush();
            }
        }
        Ok(())
    }

    /// `close(name)`: its status, or -1 if nothing has that name.
    fn close(&mut self, name: &str) -> R<f64> {
        if let Some(i) = self.outputs.iter().position(|(n, _)| n == name) {
            let (name, output) = self.outputs.remove(i);
            return match output {
                Output::File(mut f) => Ok(if f.flush().is_ok() { 0.0 } else { -1.0 }),
                Output::Pipe(buf) => {
                    self.flush_all()?;
                    match (self.host.exec)(&name, Some(buf), false) {
                        Ok((status, _)) => Ok(f64::from(status)),
                        Err(_) => Ok(-1.0),
                    }
                }
            };
        }
        if let Some(input) = self.inputs.remove(name) {
            return Ok(f64::from(input.status));
        }
        Ok(-1.0)
    }

    /// At the end: every stream closed, standard output flushed.
    pub(super) fn finish(&mut self) -> R<()> {
        let names: Vec<String> = self.outputs.iter().map(|(n, _)| n.clone()).collect();
        for name in names {
            self.close(&name)?;
        }
        self.flush_all()
    }

    // Input.

    /// How `RS` ends records, worked out again only when `RS` or
    /// `IGNORECASE` changed.
    fn rs(&mut self) -> R<Rc<Rs>> {
        if let Some(((made_from, icase), rs)) = &self.rs_cache
            && *icase == self.icase()
            && self.holds(RS, made_from)
        {
            return Ok(rs.clone());
        }
        let key = (self.gstr(RS), self.icase());
        if let Some((k, rs)) = &self.rs_cache
            && *k == key
        {
            return Ok(rs.clone());
        }
        let rs = &key.0;
        let made = Rc::new(if rs.is_empty() {
            Rs::Paragraph
        } else if rs.chars().count() == 1 {
            Rs::Text(rawbytes::encode(rs).into_owned())
        } else {
            Rs::Regex(self.regex(rs)?)
        });
        self.rs_cache = Some((key, made.clone()));
        Ok(made)
    }

    fn stdin_reader(&mut self) -> &mut Reader {
        let host = self.host;
        self.stdin.get_or_insert_with(|| Reader::new((host.stdin)()))
    }

    /// The next record of the main input, through the files `ARGV` names.
    fn next_main(&mut self) -> R<Option<Rc<str>>> {
        loop {
            if self.main.is_none() && !self.open_next()? {
                return Ok(None);
            }
            let rs = self.rs()?;
            let read = match self.main.as_mut() {
                Some(Main::File(r)) => r.record(&rs),
                _ => self.stdin_reader().record(&rs),
            };
            match read {
                Ok(Some((rec, rt))) => {
                    self.globals[RT] = Cell::Val(Value::Str(rt));
                    self.nr += 1.0;
                    self.fnr += 1.0;
                    return Ok(Some(rec));
                }
                Ok(None) => self.end_file()?,
                Err(e) => {
                    let name = self.gstr(FILENAME);
                    return fatal(format!("error reading input file `{name}': {}", os_error_text(&e)));
                }
            }
        }
    }

    /// Ends the current main input file: its `ENDFILE` rules run.
    fn end_file(&mut self) -> R<()> {
        if self.main.take().is_some() {
            let prog = self.prog;
            for s in &prog.end_file {
                self.exec(s)?;
            }
        }
        Ok(())
    }

    /// Opens the next main input file; false when there is none.
    fn open_next(&mut self) -> R<bool> {
        loop {
            let argc = match &self.globals[ARGC] {
                Cell::Val(v) => v.num() as usize,
                _ => 0,
            };
            if self.argi >= argc {
                if self.any_file {
                    return Ok(false);
                }
                self.any_file = true;
                // gawk names standard input `-` when no file was given.
                self.globals[FILENAME] = Cell::Val(Value::str("-"));
                self.main = Some(Main::Stdin);
                self.fnr = 0.0;
                self.begin_file()?;
                return Ok(true);
            }
            let argv = self.array_of(ARGV);
            let arg = argv.borrow().get(&self.argi.to_string()).map(|v| v.text("%.6g"));
            self.argi += 1;
            let Some(arg) = arg else { continue };
            if arg.is_empty() {
                continue;
            }
            if let Some((name, value)) = assignment(&arg) {
                self.assign_text(name, value)?;
                continue;
            }
            self.any_file = true;
            self.globals[FILENAME] = Cell::Val(Value::Str(arg.clone()));
            self.fnr = 0.0;
            if &*arg == "-" || &*arg == "/dev/stdin" {
                self.main = Some(Main::Stdin);
            } else if let Some(file) = (self.host.device)(&arg) {
                self.main = Some(Main::File(Reader::new(Box::new(file))));
            } else {
                let path = (self.host.path)(&arg);
                if path.is_dir() {
                    let _ = self.out.flush();
                    let _ = writeln!(self.err, "awk: warning: command line argument `{arg}' is a directory: skipped");
                    continue;
                }
                match File::open(&path) {
                    Ok(f) => self.main = Some(Main::File(Reader::new(Box::new(f)))),
                    Err(e) => return fatal(format!("cannot open file `{arg}' for reading: {}", os_error_text(&e))),
                }
            }
            self.begin_file()?;
            return Ok(true);
        }
    }

    fn begin_file(&mut self) -> R<()> {
        let prog = self.prog;
        for s in &prog.begin_file {
            self.exec(s)?;
        }
        Ok(())
    }

    fn getline(&mut self, source: &Source, target: Option<&Expr>) -> R<Value> {
        let place = match target {
            Some(t) => Some(self.place(t)?),
            None => None,
        };
        let record = match source {
            Source::Main => match self.next_main()? {
                Some(r) => r,
                None => return Ok(Value::Num(0.0)),
            },
            Source::File(e) | Source::Command(e) => {
                let command = matches!(source, Source::Command(_));
                let name = self.eval(e)?;
                let name = self.text(&name).to_string();
                let rs = self.rs()?;
                let read = if !command && (name == "-" || name == "/dev/stdin") {
                    self.stdin_reader().record(&rs)
                } else {
                    if !self.inputs.contains_key(&name) {
                        let input = if command {
                            self.flush_all()?;
                            match (self.host.exec)(&name, None, true) {
                                Ok((status, out)) => Input { reader: Reader::new(Box::new(io::Cursor::new(out))), status },
                                Err(_) => return Ok(Value::Num(-1.0)),
                            }
                        } else if let Some(file) = (self.host.device)(&name) {
                            Input { reader: Reader::new(Box::new(file)), status: 0 }
                        } else {
                            match File::open((self.host.path)(&name)) {
                                Ok(f) if !(self.host.path)(&name).is_dir() => Input { reader: Reader::new(Box::new(f)), status: 0 },
                                _ => return Ok(Value::Num(-1.0)),
                            }
                        };
                        self.inputs.insert(name.clone(), input);
                    }
                    let input = self.inputs.get_mut(&name).expect("opened above");
                    input.reader.record(&rs)
                };
                match read {
                    Ok(Some((rec, rt))) => {
                        self.globals[RT] = Cell::Val(Value::Str(rt));
                        if command {
                            self.nr += 1.0;
                        }
                        rec
                    }
                    Ok(None) => return Ok(Value::Num(0.0)),
                    Err(_) => return Ok(Value::Num(-1.0)),
                }
            }
        };
        match place {
            Some(p) => self.set_place(&p, Value::input(record))?,
            None => self.set_record(record)?,
        }
        Ok(Value::Num(1.0))
    }

    // The program.

    /// Runs the program; returns how it ended (a fatal message, if any).
    pub(super) fn run(&mut self) -> Result<(), String> {
        let prog = self.prog;
        let mut exited = false;
        for s in &prog.begin {
            match self.exec(s) {
                Ok(()) => {}
                Err(Jump::Exit) => {
                    exited = true;
                    break;
                }
                Err(Jump::Fatal(m)) => return Err(m),
                Err(_) => {}
            }
        }
        let reads = !prog.rules.is_empty() || !prog.end.is_empty() || !prog.begin_file.is_empty() || !prog.end_file.is_empty();
        if !exited && reads {
            match self.main_loop() {
                Ok(()) => {}
                Err(Jump::Fatal(m)) => return Err(m),
                Err(_) => {}
            }
        }
        if !self.broken {
            for s in &prog.end {
                match self.exec(s) {
                    Ok(()) => {}
                    Err(Jump::Exit) => break,
                    Err(Jump::Fatal(m)) => return Err(m),
                    Err(_) => {}
                }
            }
        }
        match self.finish() {
            Ok(()) | Err(Jump::Exit) => Ok(()),
            Err(Jump::Fatal(m)) => Err(m),
            Err(_) => Ok(()),
        }
    }

    fn main_loop(&mut self) -> R<()> {
        while let Some(record) = self.next_main()? {
            self.set_record(record)?;
            match self.rules() {
                Ok(()) | Err(Jump::Next) => {}
                Err(Jump::NextFile) => self.end_file()?,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn rules(&mut self) -> R<()> {
        let prog = self.prog;
        for (i, rule) in prog.rules.iter().enumerate() {
            self.at = Some(rule.at);
            let hit = match &rule.pattern {
                Pattern::All => true,
                Pattern::Expr(e) => self.eval(e)?.truthy(),
                Pattern::Range(from, to) => {
                    if self.ranges[i] {
                        if self.eval(to)?.truthy() {
                            self.ranges[i] = false;
                        }
                        true
                    } else if self.eval(from)?.truthy() {
                        if !self.eval(to)?.truthy() {
                            self.ranges[i] = true;
                        }
                        true
                    } else {
                        false
                    }
                }
            };
            if !hit {
                continue;
            }
            match &rule.action {
                Some(body) => self.block(body)?,
                None => self.print(&[], false, None)?,
            }
        }
        Ok(())
    }

    /// Where a fatal error happened, as gawk names it: the program line once
    /// something ran, and the input file once a record was read from it.
    pub(super) fn fatal_prefix(&self) -> String {
        let mut s = String::from("awk: ");
        if let Some(at) = self.at {
            s.push_str(&(self.host.place)(at));
            s.push_str(": ");
        }
        let file = self.gstr(FILENAME);
        if self.fnr > 0.0 && !file.is_empty() {
            s.push_str(&format!("(FILENAME={file} FNR={}) ", self.fnr));
        }
        s
    }

    pub(super) fn err(&mut self) -> &mut dyn Write {
        let _ = self.out.flush();
        &mut *self.err
    }

    // Built-in functions.

    fn arg(&mut self, args: &[Expr], i: usize) -> R<Value> {
        match args.get(i) {
            Some(e) => self.eval(e),
            None => Ok(Value::Uninit),
        }
    }

    fn arg_text(&mut self, args: &[Expr], i: usize) -> R<Rc<str>> {
        let v = self.arg(args, i)?;
        Ok(self.text(&v))
    }

    fn need(&self, args: &[Expr], n: usize, name: &str) -> R<()> {
        if args.len() < n {
            return fatal(format!("{name}: called with too few arguments"));
        }
        Ok(())
    }

    fn builtin(&mut self, b: Builtin, args: &[Expr]) -> R<Value> {
        let num = |x: f64| Ok(Value::Num(x));
        match b {
            Builtin::Length => {
                let Some(e) = args.first() else {
                    self.rebuild();
                    return num(self.record.chars().count() as f64);
                };
                if let Expr::Var(v) = e {
                    match self.cell(*v).clone() {
                        Cell::Arr(a) => return num(a.borrow().len() as f64),
                        Cell::Uninit => return num(0.0),
                        Cell::Val(_) => {}
                    }
                }
                let t = self.arg_text(args, 0)?;
                num(t.chars().count() as f64)
            }
            Builtin::Substr => {
                self.need(args, 2, "substr")?;
                let s = self.arg_text(args, 0)?;
                let start = self.arg(args, 1)?.num();
                let chars: Vec<char> = s.chars().collect();
                let mut length = match args.get(2) {
                    Some(_) => self.arg(args, 2)?.num(),
                    None => f64::INFINITY,
                };
                if length.is_nan() || length <= 0.0 {
                    return Ok(Value::str(""));
                }
                let start = if start.is_nan() || start < 1.0 { 1.0 } else { start.trunc() };
                if length.is_finite() {
                    length = length.trunc();
                }
                let from = (start as usize).saturating_sub(1).min(chars.len());
                let to = if length.is_finite() { from.saturating_add(length as usize).min(chars.len()) } else { chars.len() };
                Ok(Value::Str(Rc::from(chars[from..to].iter().collect::<String>())))
            }
            Builtin::Index => {
                self.need(args, 2, "index")?;
                let s = self.arg_text(args, 0)?;
                let t = self.arg_text(args, 1)?;
                let (s, t) = if self.icase() { (s.to_lowercase(), t.to_lowercase()) } else { (s.to_string(), t.to_string()) };
                num(s.find(&t).map_or(0.0, |i| (s[..i].chars().count() + 1) as f64))
            }
            Builtin::Split => {
                self.need(args, 2, "split")?;
                let s = self.arg_text(args, 0)?;
                let a = self.array_arg(&args[1], "split", "second")?;
                let mode = match args.get(2) {
                    None => fs_split(&self.gstr(FS)),
                    Some(Expr::Regex(id)) => Split::Regex(Rc::from(self.prog.regexes[*id].as_str())),
                    Some(e) => {
                        let v = self.eval(e)?;
                        fs_split(&self.text(&v))
                    }
                };
                let (fields, seps) = self.split_text(&s, &mode, false, args.len() > 3)?;
                let mut arr = a.borrow_mut();
                arr.clear();
                for (i, f) in fields.iter().enumerate() {
                    arr.set(Rc::from((i + 1).to_string()), Value::input(f.clone()));
                }
                drop(arr);
                if let Some(e) = args.get(3) {
                    let sa = self.array_arg(e, "split", "fourth")?;
                    let mut sa = sa.borrow_mut();
                    sa.clear();
                    let leading = matches!(mode, Split::Default);
                    for (i, sep) in seps.iter().enumerate() {
                        let index = if leading { i } else { i + 1 };
                        sa.set(Rc::from(index.to_string()), Value::str(sep));
                    }
                }
                num(fields.len() as f64)
            }
            Builtin::Patsplit => {
                self.need(args, 2, "patsplit")?;
                let s = self.arg_text(args, 0)?;
                let a = self.array_arg(&args[1], "patsplit", "second")?;
                let re = match args.get(2) {
                    Some(e) => self.regex_arg(e)?,
                    None => {
                        let fpat = self.gstr(FPAT);
                        self.regex(&fpat)?
                    }
                };
                let (fields, seps) = self.pattern_split(&re, &s)?;
                let mut arr = a.borrow_mut();
                arr.clear();
                for (i, f) in fields.iter().enumerate() {
                    arr.set(Rc::from((i + 1).to_string()), Value::input(f.clone()));
                }
                drop(arr);
                if let Some(e) = args.get(3) {
                    let sa = self.array_arg(e, "patsplit", "fourth")?;
                    let mut sa = sa.borrow_mut();
                    sa.clear();
                    for (i, sep) in seps.iter().enumerate() {
                        sa.set(Rc::from(i.to_string()), Value::str(sep));
                    }
                }
                num(fields.len() as f64)
            }
            Builtin::Sub | Builtin::Gsub => {
                self.need(args, 2, if b == Builtin::Sub { "sub" } else { "gsub" })?;
                let re = self.regex_arg(&args[0])?;
                let repl = self.arg_text(args, 1)?;
                let place = match args.get(2) {
                    Some(t) if matches!(t, Expr::Var(_) | Expr::Field(_) | Expr::Index(..)) => Some(self.place(t)?),
                    Some(_) => None,
                    None => Some(Place::Field(0)),
                };
                let target = match (&place, args.get(2)) {
                    (Some(p), _) => self.get_place(p)?,
                    (None, Some(e)) => self.eval(e)?,
                    (None, None) => Value::Uninit,
                };
                let target = self.text(&target);
                let (out, count) = self.substitute(&re, &target, &repl, if b == Builtin::Gsub { 0 } else { 1 }, false)?;
                if count > 0
                    && let Some(p) = place
                {
                    self.set_place(&p, Value::Str(Rc::from(out)))?;
                }
                num(count as f64)
            }
            Builtin::Gensub => {
                self.need(args, 3, "gensub")?;
                let re = self.regex_arg(&args[0])?;
                let repl = self.arg_text(args, 1)?;
                let how = self.arg(args, 2)?;
                let which = match &how {
                    Value::Str(s) | Value::Input(s) if s.starts_with(['g', 'G']) => 0,
                    v => {
                        let n = v.num();
                        if n >= 1.0 { n as usize } else { 1 }
                    }
                };
                let target = match args.get(3) {
                    Some(_) => self.arg_text(args, 3)?,
                    None => {
                        self.rebuild();
                        self.record.clone()
                    }
                };
                let (out, _) = self.substitute(&re, &target, &repl, which, true)?;
                Ok(Value::Str(Rc::from(out)))
            }
            Builtin::Match => {
                self.need(args, 2, "match")?;
                let s = self.arg_text(args, 0)?;
                let re = self.regex_arg(&args[1])?;
                let regs = self.find_groups(&re, &s, 0)?;
                let arr = match args.get(2) {
                    Some(e) => {
                        let a = self.array_arg(e, "match", "third")?;
                        a.borrow_mut().clear();
                        Some(a)
                    }
                    None => None,
                };
                let chars = |b: usize| s[..b].chars().count();
                let (start, len) = match &regs {
                    Some(regs) => {
                        let (ms, me) = regs[0].unwrap_or((0, 0));
                        if let Some(a) = &arr {
                            let mut a = a.borrow_mut();
                            let subsep = self.gstr(SUBSEP);
                            for (g, r) in regs.iter().enumerate() {
                                if let Some((gs, ge)) = r {
                                    a.set(Rc::from(g.to_string()), Value::input(Rc::from(&s[*gs..*ge])));
                                    a.set(Rc::from(format!("{g}{subsep}start")), Value::Num((chars(*gs) + 1) as f64));
                                    a.set(Rc::from(format!("{g}{subsep}length")), Value::Num(s[*gs..*ge].chars().count() as f64));
                                }
                            }
                        }
                        ((chars(ms) + 1) as f64, s[ms..me].chars().count() as f64)
                    }
                    None => (0.0, -1.0),
                };
                self.globals[RSTART] = Cell::Val(Value::Num(start));
                self.globals[RLENGTH] = Cell::Val(Value::Num(len));
                num(start)
            }
            Builtin::Sprintf => {
                self.need(args, 1, "sprintf")?;
                let mut values = Vec::with_capacity(args.len());
                for a in args {
                    values.push(self.eval(a)?);
                }
                let fmt = self.text(&values[0]);
                match value::format(&fmt, &values[1..], &self.convfmt()) {
                    Ok(s) => Ok(Value::Str(Rc::from(s))),
                    Err(e) => fatal(e.0),
                }
            }
            Builtin::Sin => num(self.arg(args, 0)?.num().sin()),
            Builtin::Cos => num(self.arg(args, 0)?.num().cos()),
            Builtin::Atan2 => {
                let y = self.arg(args, 0)?.num();
                let x = self.arg(args, 1)?.num();
                num(y.atan2(x))
            }
            Builtin::Exp => num(self.arg(args, 0)?.num().exp()),
            Builtin::Log => num(self.arg(args, 0)?.num().ln()),
            Builtin::Sqrt => num(self.arg(args, 0)?.num().sqrt()),
            Builtin::Int => num(self.arg(args, 0)?.num().trunc()),
            Builtin::Rand => num(self.random.rand()),
            Builtin::Srand => {
                let old = self.seed;
                let seed = match args.first() {
                    Some(_) => self.arg(args, 0)?.num().trunc(),
                    None => SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0.0, |d| d.as_secs() as f64),
                };
                self.seed = seed;
                self.random.seed(seed as i64 as u32);
                num(old)
            }
            Builtin::Tolower => Ok(Value::Str(Rc::from(self.arg_text(args, 0)?.to_lowercase()))),
            Builtin::Toupper => Ok(Value::Str(Rc::from(self.arg_text(args, 0)?.to_uppercase()))),
            Builtin::System => {
                let cmd = self.arg_text(args, 0)?;
                self.flush_all()?;
                match (self.host.exec)(&cmd, None, false) {
                    Ok((status, _)) => num(f64::from(status)),
                    Err(_) => num(-1.0),
                }
            }
            Builtin::Close => {
                let name = self.arg_text(args, 0)?;
                num(self.close(&name)?)
            }
            Builtin::Fflush => {
                if args.is_empty() {
                    self.flush_all()?;
                    return num(0.0);
                }
                let name = self.arg_text(args, 0)?;
                if &*name == "/dev/stdout" {
                    self.flush_all()?;
                    return num(0.0);
                }
                match self.outputs.iter_mut().find(|(n, _)| **n == *name) {
                    Some((_, Output::File(f))) => num(if f.flush().is_ok() { 0.0 } else { -1.0 }),
                    Some(_) => num(0.0),
                    None => num(-1.0),
                }
            }
            Builtin::Asort | Builtin::Asorti => {
                let name = if b == Builtin::Asort { "asort" } else { "asorti" };
                self.need(args, 1, name)?;
                let src = self.array_arg(&args[0], name, "first")?;
                let mut items: Vec<Value> =
                    if b == Builtin::Asort { src.borrow().values() } else { src.borrow().keys().into_iter().map(Value::Str).collect() };
                if b == Builtin::Asort {
                    items.sort_by(sort_order);
                } else {
                    items.sort_by(|x, y| x.text("").as_bytes().cmp(y.text("").as_bytes()));
                }
                let dest = match args.get(1) {
                    Some(e) => self.array_arg(e, name, "second")?,
                    None => src,
                };
                let mut d = dest.borrow_mut();
                d.clear();
                let n = items.len();
                for (i, v) in items.into_iter().enumerate() {
                    d.set(Rc::from((i + 1).to_string()), v);
                }
                num(n as f64)
            }
            Builtin::Strftime => {
                let fmt = match args.first() {
                    Some(_) => self.arg_text(args, 0)?.to_string(),
                    None => "%a %b %e %H:%M:%S %Z %Y".to_string(),
                };
                let when = match args.get(1) {
                    Some(_) => self.arg(args, 1)?.num().trunc() as i64,
                    None => now_secs(),
                };
                let utc = args.get(2).is_some() && self.arg(args, 2)?.truthy();
                let tz = if utc { jiff::tz::TimeZone::UTC } else { crate::ls::time_zone(self.host.tz.as_deref()) };
                let Ok(ts) = jiff::Timestamp::from_second(when) else { return Ok(Value::str("")) };
                let text = crate::ls::strftime(&ts.to_zoned(tz), &fmt).unwrap_or_default();
                Ok(Value::Str(Rc::from(text)))
            }
            Builtin::Systime => num(now_secs() as f64),
            Builtin::Mktime => {
                let spec = self.arg_text(args, 0)?;
                let utc = args.get(1).is_some() && self.arg(args, 1)?.truthy();
                let tz = if utc { jiff::tz::TimeZone::UTC } else { crate::ls::time_zone(self.host.tz.as_deref()) };
                num(mktime(&spec, tz).map_or(-1.0, |s| s as f64))
            }
            Builtin::Strtonum => {
                let v = self.arg(args, 0)?;
                if let Value::Num(n) = v {
                    return num(n);
                }
                num(strtonum(&self.text(&v)))
            }
            Builtin::And | Builtin::Or | Builtin::Xor => {
                let name = match b {
                    Builtin::And => "and",
                    Builtin::Or => "or",
                    _ => "xor",
                };
                if args.len() < 2 {
                    return fatal(format!("{name}: called with less than two arguments"));
                }
                let mut acc = self.bits(args, 0, name)?;
                for i in 1..args.len() {
                    let x = self.bits(args, i, name)?;
                    acc = match b {
                        Builtin::And => acc & x,
                        Builtin::Or => acc | x,
                        _ => acc ^ x,
                    };
                }
                num(acc as f64)
            }
            Builtin::Lshift => {
                let x = self.bits(args, 0, "lshift")?;
                let n = self.bits(args, 1, "lshift")?;
                num((x.checked_shl(n as u32).unwrap_or(0) & MAX_BITS) as f64)
            }
            Builtin::Rshift => {
                let x = self.bits(args, 0, "rshift")?;
                let n = self.bits(args, 1, "rshift")?;
                num(x.checked_shr(n as u32).unwrap_or(0) as f64)
            }
            Builtin::Compl => {
                let x = self.bits(args, 0, "compl")?;
                num((!x & MAX_BITS) as f64)
            }
            Builtin::Typeof => {
                let kind = match args.first() {
                    None => "untyped",
                    Some(Expr::Regex(_)) => "regexp",
                    Some(Expr::Var(v)) => match self.cell(*v).clone() {
                        Cell::Arr(_) => "array",
                        Cell::Uninit => "untyped",
                        Cell::Val(v) => v.type_name(),
                    },
                    Some(e) => {
                        let v = self.eval(e)?;
                        v.type_name()
                    }
                };
                Ok(Value::str(kind))
            }
            Builtin::Isarray => {
                let is = matches!(args.first(), Some(Expr::Var(v)) if matches!(self.cell(*v), Cell::Arr(_)));
                num(if is { 1.0 } else { 0.0 })
            }
        }
    }

    fn bits(&mut self, args: &[Expr], i: usize, name: &str) -> R<u64> {
        let v = self.arg(args, i)?.num();
        if v < 0.0 {
            return fatal(format!("{name}: argument {} negative value {} is not allowed", i + 1, num_to_str(v, "%.6g")));
        }
        Ok(v.trunc() as u64)
    }

    /// `sub` (`which` 1), `gsub` (0: every match) and `gensub` (the nth).
    fn substitute(&mut self, re: &Rc<RefCell<Regex>>, text: &str, repl: &str, which: usize, gensub: bool) -> R<(String, usize)> {
        let mut out = String::with_capacity(text.len());
        let mut pos = 0;
        let mut copied = 0;
        let mut count = 0;
        let mut nth = 0;
        let mut after_nonempty: Option<usize> = None;
        while pos <= text.len() {
            let Some(regs) = self.find_groups(re, text, pos)? else { break };
            let (s, e) = regs[0].unwrap_or((pos, pos));
            if s == e && after_nonempty == Some(s) {
                if s >= text.len() {
                    break;
                }
                pos = s + char_len(text, s);
                continue;
            }
            nth += 1;
            if which == 0 || nth == which {
                out.push_str(&text[copied..s]);
                expand(&mut out, repl, text, &regs, gensub);
                copied = e;
                count += 1;
            }
            if s == e {
                if s >= text.len() {
                    break;
                }
                pos = s + char_len(text, s);
            } else {
                pos = e;
                after_nonempty = Some(e);
            }
            if which != 0 && nth >= which {
                break;
            }
        }
        out.push_str(&text[copied.min(text.len())..]);
        Ok((out, count))
    }
}

/// The largest value gawk's bit functions keep: 53 bits.
const MAX_BITS: u64 = (1 << 53) - 1;

fn now_secs() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// gawk's `mktime("YYYY MM DD HH MM SS [DST]")`, out-of-range parts carried.
fn mktime(spec: &str, tz: jiff::tz::TimeZone) -> Option<i64> {
    let parts: Vec<i64> = spec.split_whitespace().map(|p| p.parse::<i64>().ok()).collect::<Option<Vec<_>>>()?;
    if parts.len() < 6 {
        return None;
    }
    let year = i16::try_from(parts[0]).ok()?;
    let base = jiff::civil::date(year, 1, 1).to_datetime(jiff::civil::Time::midnight());
    let span = jiff::Span::new()
        .try_months(parts[1] - 1)
        .ok()?
        .try_days(parts[2] - 1)
        .ok()?
        .try_hours(parts[3])
        .ok()?
        .try_minutes(parts[4])
        .ok()?
        .try_seconds(parts[5])
        .ok()?;
    let dt = base.checked_add(span).ok()?;
    Some(dt.to_zoned(tz).ok()?.timestamp().as_second())
}

/// gawk's `strtonum`: `0x` hexadecimal, a leading `0` octal, else decimal.
fn strtonum(text: &str) -> f64 {
    let t = text.trim_start();
    let (neg, body) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let v = if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        let digits: String = hex.chars().take_while(char::is_ascii_hexdigit).collect();
        u64::from_str_radix(&digits, 16).map_or(0.0, |v| v as f64)
    } else if body.len() > 1 && body.starts_with('0') && body.as_bytes()[1].is_ascii_digit() {
        let digits: String = body.chars().take_while(|c| ('0'..='7').contains(c)).collect();
        u64::from_str_radix(&digits, 8).map_or(0.0, |v| v as f64)
    } else {
        value::str_to_num(body)
    };
    if neg { -v } else { v }
}

/// Order for `asort` and value-sorted loops: numbers first, by value; then
/// strings, by their bytes.
fn sort_order(x: &Value, y: &Value) -> std::cmp::Ordering {
    match (x.number(), y.number()) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => x.text("").as_bytes().cmp(y.text("").as_bytes()),
    }
}

fn char_len(text: &str, at: usize) -> usize {
    text[at..].chars().next().map_or(1, char::len_utf8)
}

/// Writes `repl` for one match: `&` is the match; for `sub` and `gsub`
/// `\&` is `&` and `\\` is `\`; for `gensub` also `\0`..`\9`.
fn expand(out: &mut String, repl: &str, text: &str, regs: &[Option<(usize, usize)>], gensub: bool) {
    let group = |g: usize| regs.get(g).copied().flatten().map_or("", |(s, e)| &text[s..e]);
    let mut chars = repl.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.peek().copied() {
                Some('&') => {
                    chars.next();
                    out.push('&');
                }
                Some('\\') => {
                    chars.next();
                    out.push('\\');
                }
                Some(d) if gensub && d.is_ascii_digit() => {
                    chars.next();
                    out.push_str(group(d as usize - '0' as usize));
                }
                _ => out.push('\\'),
            },
            '&' => out.push_str(group(0)),
            c => out.push(c),
        }
    }
}

/// A field of the current record: its place in the record until it is read
/// or set, so a record costs no allocation for the fields nobody reads.
#[derive(Clone)]
enum Field {
    At(usize, usize),
    Val(Value),
}

/// Pushes the places of `text`'s fields when `mode` splits at blanks or at
/// one ASCII character matched as is, starting at byte `from` and stopping
/// once `fields` holds `limit` places; false, with nothing pushed, for any
/// other split (which [`Interp::split_text`] makes). Returns whether this
/// split applies, whether the end of the record was reached, and the byte
/// to resume from: a stopped split is resumed by calling again with that
/// byte, so a field read only pays for the fields up to it (F23). Blanks
/// and an ASCII character are single bytes that no UTF-8 sequence holds, so
/// a byte scan finds the same fields as a scan of characters.
fn split_spans(fields: &mut Vec<Field>, text: &str, from: usize, limit: usize, mode: &Split, paragraph: bool) -> (bool, bool, usize) {
    let bytes = text.as_bytes();
    match mode {
        Split::Default => {
            // A byte at a time: for the short fields of a field-heavy file
            // this beats a `memchr3` per field, whose per-call setup costs
            // more than scanning the few bytes to the next blank (measured
            // on 200k x 13 fields, release: byte loop 10.7 ms, memchr3
            // 37.6 ms for the scan alone; F23). Re-checked 13 Dec 2026 in
            // a standalone micro-bench on the same shape: unchecked
            // indexing, iterator `position` and a memchr2-style scan are
            // all within noise of this loop, and a SWAR word scan is only
            // ~7% faster, so the loop stays.
            let blank = |b: u8| matches!(b, b' ' | b'\t' | b'\n');
            let mut i = from;
            loop {
                while i < bytes.len() && blank(bytes[i]) {
                    i += 1;
                }
                if i == bytes.len() {
                    return (true, true, i);
                }
                let start = i;
                while i < bytes.len() && !blank(bytes[i]) {
                    i += 1;
                }
                fields.push(Field::At(start, i));
                if fields.len() >= limit {
                    // Only blanks can follow the wanted fields: skip
                    // them, and the split is complete when nothing but
                    // blanks is left.
                    while i < bytes.len() && blank(bytes[i]) {
                        i += 1;
                    }
                    return (true, i == bytes.len(), i);
                }
            }
        }
        Split::Char(c) if c.is_ascii() && !paragraph => {
            if bytes.is_empty() {
                return (true, true, 0);
            }
            let c = *c as u8;
            let mut start = from;
            for (i, &b) in bytes.iter().enumerate().skip(from) {
                if b == c {
                    fields.push(Field::At(start, i));
                    if fields.len() >= limit {
                        return (true, false, i + 1);
                    }
                    start = i + 1;
                }
            }
            fields.push(Field::At(start, bytes.len()));
            (true, true, bytes.len())
        }
        _ => (false, false, from),
    }
}
/// How `FS` (or `split`'s separator) splits.
fn fs_split(fs: &str) -> Split {
    let mut chars = fs.chars();
    match (chars.next(), chars.next()) {
        (Some(' '), None) => Split::Default,
        (None, _) => Split::Each,
        (Some('\\'), None) => Split::Char('\\'),
        (Some(c), None) => Split::Char(c),
        _ => Split::Regex(Rc::from(fs)),
    }
}

/// `name=value` if `arg` is a command-line assignment.
pub(super) fn assignment(arg: &str) -> Option<(&str, &str)> {
    let (name, value) = arg.split_once('=')?;
    let mut chars = name.chars();
    let first = chars.next()?;
    if !((first.is_ascii_alphabetic() || first == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')) {
        return None;
    }
    Some((name, value))
}

/// An awk regular expression in GNU ERE: awk's escapes done (`\y` is the
/// word boundary), and a backslash in a bracket expression escaping the
/// next character, as gawk reads it.
pub(super) fn gnu_text(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let special = |c: char| ".[]()*+?{}|^$\\".contains(c);
    let push_literal = |out: &mut String, c: char| {
        if special(c) {
            out.push('\\');
        }
        out.push(c);
    };
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' if i + 1 < chars.len() => {
                let e = chars[i + 1];
                i += 2;
                match e {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'f' => out.push('\x0c'),
                    'v' => out.push('\x0b'),
                    'a' => out.push('\x07'),
                    'b' => out.push('\x08'),
                    'y' => out.push_str("\\b"),
                    '/' | '"' => out.push(e),
                    '0'..='7' => {
                        let mut n = e.to_digit(8).unwrap_or(0);
                        let mut k = 0;
                        while k < 2 && i < chars.len() && chars[i].is_digit(8) {
                            n = n * 8 + chars[i].to_digit(8).unwrap_or(0);
                            i += 1;
                            k += 1;
                        }
                        push_literal(&mut out, char::from_u32(n & 0xff).unwrap_or('\0'));
                    }
                    _ => {
                        out.push('\\');
                        out.push(e);
                    }
                }
            }
            '[' => {
                i += 1;
                let mut negate = false;
                if chars.get(i) == Some(&'^') {
                    negate = true;
                    i += 1;
                }
                let mut items = String::new();
                let mut close = false;
                let mut dash = false;
                if chars.get(i) == Some(&']') {
                    close = true;
                    i += 1;
                }
                while i < chars.len() && chars[i] != ']' {
                    let c = chars[i];
                    if c == '[' && matches!(chars.get(i + 1), Some(':' | '.' | '=')) {
                        let kind = chars[i + 1];
                        let mut j = i + 2;
                        while j + 1 < chars.len() && !(chars[j] == kind && chars[j + 1] == ']') {
                            j += 1;
                        }
                        let end = (j + 2).min(chars.len());
                        items.extend(&chars[i..end]);
                        i = end;
                        continue;
                    }
                    if c == '\\' && i + 1 < chars.len() {
                        let e = chars[i + 1];
                        i += 2;
                        let lit = match e {
                            'n' => '\n',
                            't' => '\t',
                            'r' => '\r',
                            'f' => '\x0c',
                            'v' => '\x0b',
                            'a' => '\x07',
                            'b' => '\x08',
                            other => other,
                        };
                        match lit {
                            ']' => close = true,
                            '-' => dash = true,
                            '^' if items.is_empty() && !close => items.push_str("\\^"),
                            c => items.push(c),
                        }
                        continue;
                    }
                    items.push(c);
                    i += 1;
                }
                i += 1;
                out.push('[');
                if negate {
                    out.push('^');
                }
                if close {
                    out.push(']');
                }
                // A `^` moved off the front needs no escape in GNU brackets.
                out.push_str(&items.replace("\\^", "^"));
                if dash {
                    out.push('-');
                }
                out.push(']');
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// Which parameters of each function are used as arrays.
fn array_params(prog: &Program) -> Vec<Vec<bool>> {
    let mut arrays: Vec<Vec<bool>> = prog.funcs.iter().map(|f| vec![false; f.params.len()]).collect();
    let mut calls: Vec<Vec<(usize, usize, usize)>> = vec![Vec::new(); prog.funcs.len()];
    for (f, func) in prog.funcs.iter().enumerate() {
        let mut scan = Scan { arrays: &mut arrays[f], calls: &mut calls[f] };
        for s in &func.body {
            scan.stmt(s);
        }
    }
    loop {
        let mut changed = false;
        for f in 0..prog.funcs.len() {
            for &(callee, pos, local) in &calls[f].clone() {
                if arrays[callee].get(pos).copied().unwrap_or(false) && !arrays[f][local] {
                    arrays[f][local] = true;
                    changed = true;
                }
            }
        }
        if !changed {
            return arrays;
        }
    }
}

struct Scan<'a> {
    arrays: &'a mut Vec<bool>,
    calls: &'a mut Vec<(usize, usize, usize)>,
}

impl Scan<'_> {
    fn mark(&mut self, v: &Var) {
        if let Var::Local(i) = v
            && let Some(slot) = self.arrays.get_mut(*i)
        {
            *slot = true;
        }
    }

    fn mark_expr(&mut self, e: Option<&Expr>) {
        if let Some(Expr::Var(v)) = e {
            self.mark(v);
        }
    }

    fn stmt(&mut self, s: &Stmt) {
        match &s.kind {
            StmtKind::Expr(e) => self.expr(e),
            StmtKind::Print { args, redirect, .. } => {
                args.iter().for_each(|a| self.expr(a));
                if let Some(Redirect::File(e) | Redirect::Append(e) | Redirect::Pipe(e)) = redirect {
                    self.expr(e);
                }
            }
            StmtKind::If(c, a, b) => {
                self.expr(c);
                self.stmt(a);
                if let Some(b) = b {
                    self.stmt(b);
                }
            }
            StmtKind::While(c, b) | StmtKind::Do(b, c) => {
                self.expr(c);
                self.stmt(b);
            }
            StmtKind::For(i, c, st, b) => {
                if let Some(i) = i {
                    self.stmt(i);
                }
                if let Some(c) = c {
                    self.expr(c);
                }
                if let Some(st) = st {
                    self.stmt(st);
                }
                self.stmt(b);
            }
            StmtKind::ForIn(_, a, b) => {
                self.mark(a);
                self.stmt(b);
            }
            StmtKind::Block(b) => b.iter().for_each(|s| self.stmt(s)),
            StmtKind::Exit(Some(e)) | StmtKind::Return(Some(e)) => self.expr(e),
            StmtKind::Delete(v, keys) => {
                self.mark(v);
                keys.iter().flatten().for_each(|k| self.expr(k));
            }
            StmtKind::Switch(e, cases) => {
                self.expr(e);
                cases.iter().flat_map(|(_, b)| b).for_each(|s| self.stmt(s));
            }
            _ => {}
        }
    }

    fn expr(&mut self, e: &Expr) {
        match e {
            Expr::Index(v, keys) => {
                self.mark(v);
                keys.iter().for_each(|k| self.expr(k));
            }
            Expr::In(keys, v) => {
                self.mark(v);
                keys.iter().for_each(|k| self.expr(k));
            }
            Expr::Field(x) | Expr::Group(x) | Expr::Not(x) | Expr::Neg(x) | Expr::Plus(x) => self.expr(x),
            Expr::Incr { target, .. } => self.expr(target),
            Expr::List(l) => l.iter().for_each(|x| self.expr(x)),
            Expr::Assign(_, a, b)
            | Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::Bin(_, a, b)
            | Expr::Cmp(_, a, b)
            | Expr::Match(_, a, b)
            | Expr::Concat(a, b) => {
                self.expr(a);
                self.expr(b);
            }
            Expr::Cond(a, b, c) => {
                self.expr(a);
                self.expr(b);
                self.expr(c);
            }
            Expr::Call(f, args) => {
                for (pos, a) in args.iter().enumerate() {
                    if let Expr::Var(Var::Local(l)) = a {
                        self.calls.push((*f, pos, *l));
                    }
                    self.expr(a);
                }
            }
            Expr::Indirect(_, args) => args.iter().for_each(|a| self.expr(a)),
            Expr::Builtin(b, args) => {
                match b {
                    Builtin::Split | Builtin::Patsplit => {
                        self.mark_expr(args.get(1));
                        self.mark_expr(args.get(3));
                    }
                    Builtin::Match => self.mark_expr(args.get(2)),
                    Builtin::Asort | Builtin::Asorti => {
                        self.mark_expr(args.first());
                        self.mark_expr(args.get(1));
                    }
                    _ => {}
                }
                args.iter().for_each(|a| self.expr(a));
            }
            Expr::Getline { source, target } => {
                if let Source::File(x) | Source::Command(x) = source {
                    self.expr(x);
                }
                if let Some(t) = target {
                    self.expr(t);
                }
            }
            Expr::Num(_) | Expr::Str(_) | Expr::Regex(_) | Expr::Var(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fields `split_spans` finds in `text`, or `None` when it leaves the
    /// split to `split_text`.
    fn spans(text: &str, mode: Split, paragraph: bool) -> Option<Vec<&str>> {
        let mut fields = Vec::new();
        let (handled, complete, _) = split_spans(&mut fields, text, 0, usize::MAX, &mode, paragraph);
        if !handled {
            assert!(fields.is_empty());
            return None;
        }
        assert!(complete, "a full split reaches the end of {text:?}");
        Some(fields.iter().map(|f| if let Field::At(a, b) = f { &text[*a..*b] } else { panic!("a value") }).collect())
    }

    /// The fields `split_spans` finds in `text` when it is stopped after
    /// `first` fields and then resumed to the end, with whether each step
    /// reached the end of the record.
    fn spans_resumed(text: &str, mode: Split, paragraph: bool, first: usize) -> (Option<Vec<&str>>, bool, bool) {
        let mut fields = Vec::new();
        let (handled, complete1, at) = split_spans(&mut fields, text, 0, first, &mode, paragraph);
        if !handled {
            assert!(fields.is_empty());
            return (None, false, false);
        }
        // A complete first step already holds every field: resuming
        // would push the last field twice.
        let complete2 = if complete1 {
            true
        } else {
            let (handled2, complete2, _) = split_spans(&mut fields, text, at, usize::MAX, &mode, paragraph);
            assert!(handled2, "a resumed span split stays a span split");
            complete2
        };
        let out = fields.iter().map(|f| if let Field::At(a, b) = f { &text[*a..*b] } else { panic!("a value") }).collect();
        (Some(out), complete1, complete2)
    }

    #[test]
    fn split_spans_resumed_matches_a_full_split() {
        // Every stop point, on every shape of record: stopping after `k`
        // fields and resuming finds the same fields as one full split, and
        // the first step only claims to be complete when it really reached
        // the end of the record.
        let cases: &[(&str, Split, bool)] = &[
            ("a b c d e", Split::Default, false),
            ("  a\tbé  c\n", Split::Default, false),
            ("a  b\t\tc\n\nd ", Split::Default, false),
            ("abc", Split::Default, false),
            ("", Split::Default, false),
            (" \t ", Split::Default, false),
            ("a\nb", Split::Default, true),
            (":a::é:", Split::Char(':'), false),
            ("a::b:", Split::Char(':'), false),
            ("::", Split::Char(':'), false),
            ("abc", Split::Char(':'), false),
            ("a\tb\tc", Split::Char('\t'), false),
            ("1a2A3a4", Split::Char('a'), false),
        ];
        for (text, mode, paragraph) in cases {
            let full = spans(text, mode.clone(), *paragraph).unwrap();
            let n = full.len();
            // `first` is a number of fields wanted, so it starts at 1:
            // field 0 is the record, never a split.
            for k in 1..=n + 1 {
                let (resumed, complete1, complete2) = spans_resumed(text, mode.clone(), *paragraph, k);
                assert_eq!(resumed.as_deref(), Some(full.as_slice()), "resume after {k} of {text:?}");
                assert!(complete2, "the resumed split reaches the end of {text:?}");
                // Complete at the first step only when the stop point is
                // past the last field (or the record has no fields at all).
                assert_eq!(complete1, k >= n, "complete after {k} of {n} fields in {text:?}");
            }
        }
        // Non-span splits do not resume: they are left to `split_text`.
        assert_eq!(spans_resumed("a,b", Split::Regex(Rc::from(",+")), false, 1), (None, false, false));
    }

    #[test]
    fn split_spans_finds_the_fields_a_split_by_characters_finds() {
        assert_eq!(spans("  a\tbé  c\n", Split::Default, false), Some(vec!["a", "bé", "c"]));
        assert_eq!(spans("a\nb", Split::Default, true), Some(vec!["a", "b"]));
        assert_eq!(spans("", Split::Default, false), Some(vec![]));
        assert_eq!(spans(" \t ", Split::Default, false), Some(vec![]));
        // Mixed blanks, leading and trailing runs, and a field at the end
        // with no separator after it: the blank scan must not lose or
        // merge a field at any of those places.
        assert_eq!(spans("a  b\t\tc\n\nd ", Split::Default, false), Some(vec!["a", "b", "c", "d"]));
        assert_eq!(spans(" \t a b \n", Split::Default, false), Some(vec!["a", "b"]));
        assert_eq!(spans("abc", Split::Default, false), Some(vec!["abc"]));
        assert_eq!(spans("a b\tc\nd", Split::Default, false), Some(vec!["a", "b", "c", "d"]));
        assert_eq!(spans(":a::é:", Split::Char(':'), false), Some(vec!["", "a", "", "é", ""]));
        assert_eq!(spans("a\tb", Split::Char('\t'), false), Some(vec!["a", "b"]));
        assert_eq!(spans("", Split::Char(':'), false), Some(vec![]));
        assert_eq!(spans("a::b:", Split::Char(':'), false), Some(vec!["a", "", "b", ""]));
        assert_eq!(spans("::", Split::Char(':'), false), Some(vec!["", "", ""]));
        assert_eq!(spans("abc", Split::Char(':'), false), Some(vec!["abc"]));
        assert_eq!(spans("x:y", Split::Char(':'), false), Some(vec!["x", "y"]));
        assert_eq!(spans("aéb", Split::Char('é'), false), None, "a character of more bytes than one");
        assert_eq!(spans("aAb", Split::Char('a'), false), Some(vec!["", "Ab"]), "a letter separator is literal, case and all");
        assert_eq!(spans("a:b\nc", Split::Char(':'), true), None, "paragraph mode splits at newlines too");
        assert_eq!(spans("a,b", Split::Regex(Rc::from(",+")), false), None);
    }

    #[test]
    fn fixed_field_print_splits_once_to_its_largest_field() {
        let field = |n: f64| Expr::Field(Box::new(Expr::Num(n)));
        assert_eq!(Interp::fixed_field_max(&[field(1.0), field(5.0), field(13.0)]), Some(13));
        assert_eq!(Interp::fixed_field_max(&[field(13.0), field(1.0), field(13.0)]), Some(13));
        assert_eq!(Interp::fixed_field_max(&[field(0.0), field(2.0)]), Some(2));
        assert_eq!(Interp::fixed_field_max(&[field(0.0)]), Some(0));
        assert_eq!(Interp::fixed_field_max(&[field(1.9), field(2.9)]), Some(2), "a fraction truncates, as `field_index` reads it");
        assert_eq!(Interp::fixed_field_max(&[field(1.0), field(1e30)]), Some(usize::MAX), "a huge index saturates, as there");
        assert_eq!(Interp::fixed_field_max(&[field(f64::INFINITY)]), Some(usize::MAX), "an infinite index saturates, as there");
        assert_eq!(Interp::fixed_field_max(&[field(-0.9)]), Some(0), "a fraction above -1 truncates to `$0`");
        // Anything whose evaluation belongs in argument order, and a
        // negative constant whose fatal belongs where it stands.
        assert_eq!(Interp::fixed_field_max(&[field(f64::NAN)]), None, "NaN is not a fixed field");
        assert_eq!(Interp::fixed_field_max(&[field(1.0), field(-1.0)]), None);
        assert_eq!(Interp::fixed_field_max(&[field(1.0), Expr::Var(Var::Global(NF))]), None, "`NF` is not a fixed field");
        assert_eq!(Interp::fixed_field_max(&[Expr::Field(Box::new(Expr::Var(Var::Global(30))))]), None, "a dynamic index");
        assert_eq!(Interp::fixed_field_max(&[Expr::Field(Box::new(Expr::Neg(Box::new(Expr::Num(1.0)))))]), None, "`$-1`");
        assert_eq!(Interp::fixed_field_max(&[Expr::Group(Box::new(field(1.0)))]), None, "a grouped field keeps the old path");
        let assign = Expr::Assign(None, Box::new(field(2.0)), Box::new(Expr::Num(9.0)));
        assert_eq!(Interp::fixed_field_max(&[field(1.0), assign]), None, "an assignment");
        assert_eq!(Interp::fixed_field_max(&[field(1.0), Expr::Call(0, Vec::new())]), None, "a call");
        let incr = Expr::Incr { pre: false, delta: 1.0, target: Box::new(Expr::Var(Var::Global(30))) };
        assert_eq!(Interp::fixed_field_max(&[Expr::Field(Box::new(incr))]), None, "an increment in the index");
    }

    #[test]
    fn awk_patterns_become_gnu_ere() {
        assert_eq!(gnu_text("a\\/b"), "a/b");
        assert_eq!(gnu_text("\\yword\\y"), "\\bword\\b");
        assert_eq!(gnu_text("[\\]a]"), "[]a]");
        assert_eq!(gnu_text("[a\\-z]"), "[az-]");
        assert_eq!(gnu_text("x\\.y"), "x\\.y");
        assert_eq!(gnu_text("a\\tb"), "a\tb");
        assert_eq!(gnu_text("[[:digit:]]+"), "[[:digit:]]+");
    }

    #[test]
    fn replacement_text_follows_posix_rules() {
        let regs = vec![Some((0, 1))];
        let mut out = String::new();
        expand(&mut out, "<&>\\&\\\\", "a", &regs, false);
        assert_eq!(out, "<a>&\\");
        let regs = vec![Some((0, 2)), Some((0, 1)), Some((1, 2))];
        let mut out = String::new();
        expand(&mut out, "\\2\\1", "a1", &regs, true);
        assert_eq!(out, "1a");
    }

    #[test]
    fn bit_and_number_helpers() {
        assert_eq!(strtonum("0x1F"), 31.0);
        assert_eq!(strtonum("017"), 15.0);
        assert_eq!(strtonum("9"), 9.0);
        assert_eq!(assignment("v=1"), Some(("v", "1")));
        assert_eq!(assignment("1v=1"), None);
        assert_eq!(assignment("a/b=c"), None);
    }
}
