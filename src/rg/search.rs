//! Searches what [`super::find`] found, and prints as ripgrep does.

use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use grep_matcher::{LineTerminator, Matcher};
use grep_pcre2::{RegexMatcher as Perl, RegexMatcherBuilder as PerlBuilder};
use grep_printer::{
    ColorSpecs, HyperlinkConfig, HyperlinkEnvironment, JSON, JSONBuilder, PathPrinterBuilder, Standard, StandardBuilder, Stats, Summary,
    SummaryBuilder, SummaryKind,
};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, MmapChoice, Searcher, SearcherBuilder};

use super::desk::{Desk, Page, Sheet};
use super::flags::{Binary, Boundary, Case, Coding, Engine, Mode, Options};
use super::{Found, Item, error_text};
use crate::stop::{Here, Watched, caught, check};

/// So many files, if they are no larger than this together, are searched by one thread: others cost more than they save.
const FEW: usize = 16;
const SMALL: u64 = 1 << 19;

/// What finds the patterns.
#[derive(Clone)]
pub(super) enum Finder {
    Rust(RegexMatcher),
    Perl(Perl),
}

impl Finder {
    /// @param o: what is asked for. @param patterns: what to search for.
    pub(super) fn new(o: &Options, patterns: &[String]) -> Result<Self, String> {
        match o.engine {
            Engine::Perl => perl(o, patterns).map(Self::Perl),
            Engine::Rust => rust(o, patterns).map(Self::Rust).map_err(|message| {
                if message.contains("backreferences") || message.contains("look-around") {
                    format!("{message}\n\nConsider enabling PCRE2 with the --pcre2 flag, which can handle backreferences\nand look-around.")
                } else {
                    message
                }
            }),
            Engine::Auto => rust(o, patterns).map(Self::Rust).or_else(|first| {
                let line = "~".repeat(79);
                perl(o, patterns).map(Self::Perl).map_err(|second| {
                    format!(
                        "regex could not be compiled with either the default regex engine or with PCRE2.\n\n\
                         default regex engine error:\n{line}\n{first}\n{line}\n\nPCRE2 regex engine error:\n{second}"
                    )
                })
            }),
        }
    }
}

/// PCRE2 may use this much memory of its own for its place in a line, as in ripgrep.
const PERL_STACK: usize = 10 << 20;

/// @param o: what is asked for. @param patterns: what to search for, in Perl's syntax.
fn perl(o: &Options, patterns: &[String]) -> Result<Perl, String> {
    let mut builder = PerlBuilder::new();
    builder.multi_line(true).fixed_strings(o.fixed).crlf(o.crlf).dotall(o.multiline && o.dot_all).utf(!o.ascii).ucp(!o.ascii);
    builder.caseless(o.case == Case::Insensitive).case_smart(o.case == Case::Smart);
    builder.whole_line(o.boundary == Some(Boundary::Line)).word(o.boundary == Some(Boundary::Word));
    builder.jit_if_available(cfg!(target_pointer_width = "64")).max_jit_stack_size(Some(PERL_STACK));
    builder.build_many(patterns).map_err(|e| e.to_string())
}

/// @param o: what is asked for. @param patterns: what to search for, in the syntax of Rust's `regex` crate.
fn rust(o: &Options, patterns: &[String]) -> Result<RegexMatcher, String> {
    let mut builder = RegexMatcherBuilder::new();
    builder.multi_line(true).unicode(!o.ascii).octal(false).fixed_strings(o.fixed);
    match o.case {
        Case::Sensitive => {}
        Case::Insensitive => {
            builder.case_insensitive(true);
        }
        Case::Smart => {
            builder.case_smart(true);
        }
    }
    match o.boundary {
        Some(Boundary::Line) => {
            builder.whole_line(true);
        }
        Some(Boundary::Word) => {
            builder.word(true);
        }
        None => {}
    }
    if o.multiline {
        builder.dot_matches_new_line(o.dot_all);
        if o.crlf {
            builder.crlf(true).line_terminator(None);
        }
    } else {
        builder.line_terminator(Some(b'\n')).dot_matches_new_line(false);
        if o.crlf {
            builder.crlf(true);
        }
        if o.null_data {
            builder.line_terminator(Some(0));
        }
    }
    if let Some(limit) = o.regex_limit {
        builder.size_limit(limit);
    }
    if let Some(limit) = o.dfa_limit {
        builder.dfa_size_limit(limit);
    }
    if o.binary != Binary::Text && !o.null_data {
        builder.ban_byte(Some(0));
    }
    builder.build_many(patterns).map_err(|e| {
        let mut message = e.to_string();
        if message.contains("the literal") && message.contains("not allowed") {
            message.push_str(
                "\n\nConsider enabling multiline mode with the --multiline flag (or -U for short).\n\
                 When multiline mode is enabled, new line characters can be matched.",
            );
        }
        if message.contains("pattern contains \"\\0\"") {
            message.push_str(
                "\n\nConsider enabling text mode with the --text flag (or -a for short). Otherwise,\n\
                 binary detection is enabled and matching a NUL byte is impossible.",
            );
        }
        message
    })
}

/// @param o: what is asked for. @param line_number: whether lines are counted.
fn searcher(o: &Options, line_number: bool) -> Searcher {
    let mut builder = SearcherBuilder::new();
    let end = if o.crlf { LineTerminator::crlf() } else { LineTerminator::byte(if o.null_data { 0 } else { b'\n' }) };
    builder
        .max_matches(o.max_count)
        .line_terminator(end)
        .invert_match(o.invert)
        .line_number(line_number)
        .multi_line(o.multiline)
        .memory_map(MmapChoice::never())
        .stop_on_nonmatch(o.stop_on_nonmatch)
        .max_bytes(o.max_bytes);
    if o.context.all {
        builder.passthru(true);
    } else {
        let (before, after) = o.context.lines();
        builder.before_context(before).after_context(after);
    }
    match &o.coding {
        Coding::Auto => {}
        Coding::Raw => {
            builder.bom_sniffing(false);
        }
        Coding::Given(encoding) => {
            builder.encoding(Some(encoding.clone()));
        }
    }
    builder.build()
}

/// @param o: what is asked for.
fn colors(o: &Options) -> ColorSpecs {
    let mut specs = grep_printer::default_color_specs();
    specs.extend(o.colors.iter().cloned());
    ColorSpecs::new(&specs)
}

/// @param o: what is asked for.
fn links(o: &Options) -> HyperlinkConfig {
    let mut environment = HyperlinkEnvironment::new();
    environment.host(grep_cli::hostname().ok().and_then(|name| name.into_string().ok()));
    HyperlinkConfig::new(environment, o.hyperlink.clone())
}

/// What prints the matches of a file.
enum Printer<'a> {
    Lines(Standard<Page<'a>>),
    Summary(Summary<Page<'a>>),
    Json(JSON<Page<'a>>),
}

impl<'a> Printer<'a> {
    /// @param o: what is asked for. @param mode: what is printed. @param with_filename: whether with the names of files. @param page: where to.
    fn new(o: &Options, mode: Mode, with_filename: bool, page: Page<'a>) -> Self {
        let kind = match mode {
            Mode::WithoutMatch if o.quiet => SummaryKind::QuietWithoutMatch,
            _ if o.quiet => SummaryKind::QuietWithMatch,
            Mode::WithMatch => SummaryKind::PathWithMatch,
            Mode::WithoutMatch => SummaryKind::PathWithoutMatch,
            Mode::Count => SummaryKind::Count,
            Mode::CountMatches => SummaryKind::CountMatches,
            Mode::Json => {
                return Self::Json(
                    JSONBuilder::new().always_begin_end(false).replacement(o.replace.clone().map(String::into_bytes)).build(page),
                );
            }
            _ => {
                let mut builder = StandardBuilder::new();
                builder
                    .byte_offset(o.byte_offset)
                    .color_specs(colors(o))
                    .column(o.column.unwrap_or(o.vimgrep))
                    .heading(o.heading && !o.vimgrep)
                    .hyperlink(links(o))
                    .max_columns_preview(o.max_columns_preview)
                    .max_columns(o.max_columns)
                    .only_matching(o.only_matching)
                    .path(with_filename)
                    .path_terminator(o.null.then_some(0))
                    .per_match_one_line(true)
                    .per_match(o.vimgrep)
                    .replacement(o.replace.clone().map(String::into_bytes))
                    .separator_context(o.separators.chunks.clone())
                    .separator_field_context(o.separators.around.clone())
                    .separator_field_match(o.separators.matched.clone())
                    .separator_path(o.path_separator)
                    .stats(o.stats)
                    .trim_ascii(o.trim);
                return Self::Lines(builder.build(page));
            }
        };
        let mut builder = SummaryBuilder::new();
        builder
            .color_specs(colors(o))
            .exclude_zero(!o.include_zero)
            .hyperlink(links(o))
            .kind(kind)
            .path(with_filename)
            .path_terminator(o.null.then_some(0))
            .separator_field(b":".to_vec())
            .separator_path(o.path_separator)
            .stats(o.stats);
        Self::Summary(builder.build(page))
    }

    fn page(&mut self) -> &mut Page<'a> {
        match self {
            Self::Lines(printer) => printer.get_mut(),
            Self::Summary(printer) => printer.get_mut(),
            Self::Json(printer) => printer.get_mut(),
        }
    }

    /// Searches one input. @param matcher: what finds the patterns. @param searcher: what reads. @param path: how the input is shown.
    /// @param from: the input. @returns whether anything matched, and the numbers `--stats` gives.
    fn search(
        &mut self,
        matcher: impl Matcher,
        searcher: &mut Searcher,
        path: &Path,
        from: impl Read,
    ) -> io::Result<(bool, Option<Stats>)> {
        match self {
            Self::Lines(printer) => {
                let mut sink = printer.sink_with_path(&matcher, path);
                searcher.search_reader(&matcher, from, &mut sink)?;
                Ok((sink.has_match(), sink.stats().cloned()))
            }
            Self::Summary(printer) => {
                let mut sink = printer.sink_with_path(&matcher, path);
                searcher.search_reader(&matcher, from, &mut sink)?;
                Ok((sink.has_match(), sink.stats().cloned()))
            }
            Self::Json(printer) => {
                let mut sink = printer.sink_with_path(&matcher, path);
                searcher.search_reader(&matcher, from, &mut sink)?;
                Ok((sink.has_match(), Some(sink.stats().clone())))
            }
        }
    }
}

/// Reads a compressed file, by its name or its first bytes; any other as it is. @param path: how it is shown. @param file: the file.
fn unpacked(path: &Path, file: impl Read + 'static) -> io::Result<Box<dyn Read>> {
    let mut start = Vec::new();
    let mut file = file;
    (&mut file).take(6).read_to_end(&mut start)?;
    let name = path.extension().map(|end| end.to_string_lossy().into_owned()).unwrap_or_default();
    // @param magic: how a kind of file begins.
    let is = |magic: &[u8]| start.starts_with(magic);
    let kind = match &*name {
        "gz" | "tgz" => "gz",
        "bz2" | "tbz2" => "bz2",
        "xz" | "txz" => "xz",
        "lzma" | "lz4" | "br" | "zst" | "zstd" | "Z" => {
            return Err(io::Error::other(format!("lajush does not read .{name} files (-z knows gz, bz2 and xz)")));
        }
        _ if is(b"\x1F\x8B") => "gz",
        _ if is(b"BZh") => "bz2",
        _ if is(b"\xFD7zXZ\0") => "xz",
        _ => "",
    };
    let whole = BufReader::with_capacity(crate::builtin_io::CHUNK, io::Cursor::new(start).chain(file));
    Ok(match kind {
        "gz" => Box::new(flate2::bufread::MultiGzDecoder::new(whole)),
        "bz2" => Box::new(bzip2::bufread::MultiBzDecoder::new(whole)),
        "xz" => Box::new(lzma_rust2::XzReader::new(whole, true)),
        _ => Box::new(whole),
    })
}

/// Searches one item. @param o: what is asked for. @param item: what to search. @param path: how it is shown. @param finder: what finds the patterns.
/// @param searcher: what reads. @param printer: what prints. @returns whether anything matched, and the numbers `--stats` gives.
fn one(
    o: &Options,
    item: &Item,
    path: &Path,
    finder: &Finder,
    searcher: &mut Searcher,
    printer: &mut Printer,
) -> io::Result<(bool, Option<Stats>)> {
    searcher.set_binary_detection(match (o.binary, item) {
        (Binary::Text, _) => BinaryDetection::none(),
        _ if o.null_data => BinaryDetection::none(),
        (Binary::Auto, Item::Below(..)) => BinaryDetection::quit(0),
        _ => BinaryDetection::convert(0),
    });
    // @param from: what to read.
    let mut go = |from: &mut dyn Read| match finder {
        Finder::Rust(matcher) => printer.search(matcher, searcher, path, from),
        Finder::Perl(matcher) => printer.search(matcher, searcher, path, from),
    };
    match item {
        Item::Open(_, file) => {
            let file = file.lock().unwrap_or_else(PoisonError::into_inner).take();
            file.map_or(Ok((false, None)), |file| go(&mut Watched(file)))
        }
        Item::Named(_, file) | Item::Below(_, file) => {
            let file = Watched(File::open(file)?);
            if o.zip { go(&mut unpacked(path, file)?) } else { go(&mut { file }) }
        }
    }
}

/// Searches everything, with as many threads as it is worth. @param o: what is asked for. @param finder: what finds the patterns. @param found: what to search.
/// @param threads: how many threads there may be. @param out: where results go. @param err: where messages go. @returns whether anything matched.
pub(super) fn search(
    o: &Options,
    finder: &Finder,
    found: &mut Found,
    threads: usize,
    out: impl Write + Send + 'static,
    err: impl Write + Send + 'static,
) -> Result<bool, String> {
    let started = Instant::now();
    let mode = match o.mode {
        Mode::CountMatches if o.invert => Mode::Count,
        Mode::Count if o.only_matching => Mode::CountMatches,
        mode => mode,
    };
    let with_filename = o.with_filename.unwrap_or(o.vimgrep || !found.single);
    let line_number = !o.quiet
        && match mode {
            Mode::Json => o.line_number.unwrap_or(true),
            Mode::Lines => o.line_number.unwrap_or(o.column.unwrap_or(o.vimgrep) || o.vimgrep),
            _ => o.line_number.unwrap_or(false),
        };
    let between = match mode {
        _ if o.quiet || mode != Mode::Lines => None,
        _ if o.heading && !o.vimgrep => Some(Vec::new()),
        _ if !o.context.all && o.context.lines() != (0, 0) => o.separators.chunks.clone(),
        _ => None,
    };
    let desk = Desk::new(out, err, between, o.at_once);
    let (next, matched, errored) = (AtomicUsize::new(0), AtomicBool::new(false), AtomicBool::new(false));
    let counts = (o.stats || mode == Mode::Json).then(|| Mutex::new(Stats::new()));
    let items = &*found;
    let work = || {
        let mut searcher = searcher(o, line_number);
        let mut printer = Printer::new(o, mode, with_filename, Page { desk: &desk, number: 0, bytes: Vec::new(), color: o.color });
        loop {
            let number = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.items.get(number) else { return };
            if desk.is_over() {
                return;
            }
            desk.wait_for_room(number);
            check();
            let path = items.shown(item);
            printer.page().number = number;
            let result = one(o, item, &path, finder, &mut searcher, &mut printer);
            let mut sheet = Sheet { bytes: std::mem::take(&mut printer.page().bytes), message: None };
            match result {
                Ok((any, stats)) => {
                    matched.fetch_or(any, Ordering::Relaxed);
                    if let (Some(counts), Some(stats)) = (&counts, stats) {
                        *counts.lock().unwrap_or_else(PoisonError::into_inner) += stats;
                    }
                }
                Err(_) if desk.is_over() => return,
                Err(e) => {
                    errored.store(true, Ordering::Relaxed);
                    sheet.message = (!o.no_messages).then(|| format!("{}: {}", path.display(), error_text(&e)));
                }
            }
            desk.hand_in(number, sheet);
            if o.quiet && counts.is_none() && matched.load(Ordering::Relaxed) {
                return desk.end();
            }
        }
    };
    let threads = if is_small(items) { 1 } else { threads.min(items.items.len()) };
    let here = Here::now();
    std::thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(|| {
                let _before = here.clone().enter();
                if caught(work).is_none() {
                    desk.end();
                }
            });
        }
        if caught(work).is_none() {
            desk.end();
        }
    });
    check();
    if let Some(counts) = counts {
        let counts = counts.into_inner().unwrap_or_else(PoisonError::into_inner);
        let bytes = summary(mode, &counts, started);
        desk.hand_in(items.items.len(), Sheet { bytes, message: None });
    }
    let failed = desk.close();
    found.errored |= errored.into_inner();
    match failed {
        Some(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(error_text(&e)),
        _ => Ok(matched.into_inner()),
    }
}

/// @param found: what to search. @returns whether that is little.
fn is_small(found: &Found) -> bool {
    // @param item: something to search. @returns its size; an open file may be of any.
    let size = |item: &Item| match item {
        Item::Open(..) => None,
        Item::Named(_, path) | Item::Below(_, path) => path.metadata().ok().map(|data| data.len()),
    };
    found.items.len() <= FEW
        && found
            .items
            .iter()
            .map(size)
            .try_fold(0, |sum: u64, size| size.map(|size| sum.saturating_add(size)))
            .is_some_and(|sum| sum <= SMALL)
}

/// What `--stats` or `--json` prints last. @param mode: what is printed. @param stats: the numbers of all files. @param started: when the search began.
fn summary(mode: Mode, stats: &Stats, started: Instant) -> Vec<u8> {
    let whole = started.elapsed();
    if mode == Mode::Json {
        let stats = serde_json::to_value(stats).unwrap_or_default();
        let (secs, nanos) = (whole.as_secs(), whole.subsec_nanos());
        return format!(
            "{{\"data\":{{\"elapsed_total\":{{\"human\":\"{:0.6}s\",\"nanos\":{nanos},\"secs\":{secs}}},\"stats\":{stats}}},\"type\":\"summary\"}}\n",
            whole.as_secs_f64()
        )
        .into_bytes();
    }
    format!(
        "\n{} matches\n{} matched lines\n{} files contained matches\n{} files searched\n{} bytes printed\n{} bytes searched\n\
         {:0.6} seconds spent searching\n{:0.6} seconds total\n",
        stats.matches(),
        stats.matched_lines(),
        stats.searches_with_match(),
        stats.searches(),
        stats.bytes_printed(),
        stats.bytes_searched(),
        stats.elapsed().as_secs_f64(),
        whole.as_secs_f64()
    )
    .into_bytes()
}

/// `--files`: prints the names. @param o: what is asked for. @param found: the files. @param out: where to. @returns whether there are any.
pub(super) fn list(o: &Options, found: &Found, out: impl Write + Send + 'static) -> io::Result<bool> {
    if o.quiet {
        return Ok(!found.items.is_empty());
    }
    let desk = Desk::new(Watched(out), io::sink(), None, o.at_once);
    let mut page = Page { desk: &desk, number: 0, bytes: Vec::new(), color: o.color };
    let mut builder = PathPrinterBuilder::new();
    builder.color_specs(colors(o)).hyperlink(links(o)).separator(o.path_separator).terminator(if o.null { 0 } else { b'\n' });
    let mut printer = builder.build(&mut page);
    for item in &found.items {
        if printer.write(&found.shown(item)).is_err() {
            break;
        }
    }
    desk.hand_in(0, Sheet { bytes: page.bytes, message: None });
    match desk.close() {
        Some(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e),
        _ => Ok(!found.items.is_empty()),
    }
}
