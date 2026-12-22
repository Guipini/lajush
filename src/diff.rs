//! `diff`: every option, output form and message of GNU diffutils 3.12, but for `-l` and `--sdiff-merge-assist`, which are left to the system's program.
//! Exit status: 0 same, 1 different, 2 trouble.

mod files;
mod formats;
mod script;
mod show;
mod text;

use std::io::Write;

use brush_core::rawbytes;

use self::files::Run;
use self::formats::Formats;
use self::script::Search;
use self::show::{Columns, Look, Page, Palette, Style};
use self::text::{Rule, Space, Text, Trifles};
use crate::builtin_io::BROKEN_PIPE_STATUS;
use crate::getopt::{Item, Spec, scan_with_origins};
use crate::gnu_regex::{self, Syntax};
use crate::posix_match::Regex;
use crate::tool::{Io, broken_pipe, tool};

tool!(Diff, "diff", "compare files line by line", run);

const SPEC: Spec = Spec {
    flags: "0123456789abBcdeEfhHilnNpPqrstTuvwyZ",
    valued: "CDFILSUWxX",
    optional: &["color", "context", "unified"],
    long: &[
        ("binary", false),
        ("brief", false),
        ("changed-group-format", true),
        ("color", false),
        ("context", false),
        ("ed", false),
        ("exclude", true),
        ("exclude-from", true),
        ("expand-tabs", false),
        ("forward-ed", false),
        ("from-file", true),
        ("help", false),
        ("horizon-lines", true),
        ("ifdef", true),
        ("ignore-all-space", false),
        ("ignore-blank-lines", false),
        ("ignore-case", false),
        ("ignore-file-name-case", false),
        ("ignore-matching-lines", true),
        ("ignore-space-change", false),
        ("ignore-tab-expansion", false),
        ("ignore-trailing-space", false),
        ("inhibit-hunk-merge", false),
        ("initial-tab", false),
        ("label", true),
        ("left-column", false),
        ("line-format", true),
        ("minimal", false),
        ("new-file", false),
        ("new-group-format", true),
        ("new-line-format", true),
        ("no-dereference", false),
        ("no-ignore-file-name-case", false),
        ("normal", false),
        ("old-group-format", true),
        ("old-line-format", true),
        ("paginate", false),
        ("palette", true),
        ("rcs", false),
        ("recursive", false),
        ("report-identical-files", false),
        ("sdiff-merge-assist", false),
        ("show-c-function", false),
        ("show-function-line", true),
        ("side-by-side", false),
        ("speed-large-files", false),
        ("starting-file", true),
        ("strip-trailing-cr", false),
        ("suppress-blank-empty", false),
        ("suppress-common-lines", false),
        ("tabsize", true),
        ("text", false),
        ("to-file", true),
        ("unchanged-group-format", true),
        ("unchanged-line-format", true),
        ("unidirectional-new-file", false),
        ("unified", false),
        ("version", false),
        ("width", true),
    ],
};

/// Every option by its short form or its name.
const HELP: &str = "\
Usage: diff [OPTION]... FILES
Compare files line by line. FILES are 'FILE1 FILE2', 'FOLDER1 FOLDER2', 'FOLDER FILE' or 'FILE FOLDER'; '-' is standard input.

Output:
      --normal                normal output (the default)
  -q, --brief                 only say that files differ
  -s, --report-identical-files  say when two files are the same
  -c, -C NUM, --context[=NUM]   NUM (3) lines of context
  -u, -U NUM, --unified[=NUM]   the same, both files in one column
  -e, --ed                    a script for ed
  -f, --forward-ed            the same, first change first
  -n, --rcs                   as RCS keeps changes
  -y, --side-by-side          two columns
  -W, --width=NUM             at most NUM (130) columns with -y
      --left-column           common lines on the left only
      --suppress-common-lines  no common lines
  -p, --show-c-function       the C function each change is in
  -F, --show-function-line=RE  the last line before it that matches RE
  -L, --label=LABEL           LABEL in place of a file's name and time
  -D, --ifdef=NAME            both files in one, with '#ifdef NAME'
      --GTYPE-group-format=FORMAT  how to write groups of lines
      --line-format=FORMAT, --LTYPE-line-format=FORMAT  how to write lines
  -t, --expand-tabs           tabs as spaces
  -T, --initial-tab           a tab before each line
      --tabsize=NUM           a tab stop every NUM (8) columns
      --suppress-blank-empty  no space or tab before an empty line
      --color[=WHEN]          'never', 'always' or 'auto'
      --palette=PALETTE       the colors, as rs=0:hd=1:ad=32:de=31:ln=36

Folders:
  -r, --recursive             folders within folders too
      --no-dereference        compare symbolic links, not what they lead to
  -N, --new-file              a missing file is empty
  -P, --unidirectional-new-file  a missing first file is empty
      --ignore-file-name-case, --no-ignore-file-name-case
  -x, --exclude=PATTERN       leave out names that match PATTERN
  -X, --exclude-from=FILE     the same for every pattern in FILE
  -S, --starting-file=NAME    start with NAME
      --from-file=FILE        compare FILE with every operand
      --to-file=FILE          compare every operand with FILE

Lines:
  -i, --ignore-case           capitals are small letters
  -E, --ignore-tab-expansion  a tab is as many spaces as it reaches over
  -Z, --ignore-trailing-space  no white space at the end
  -b, --ignore-space-change   any amount of white space is one
  -w, --ignore-all-space      no white space
  -B, --ignore-blank-lines    changes of blank lines alone do not count
  -I, --ignore-matching-lines=RE  nor those of lines that all match RE
  -a, --text                  every file is text
      --strip-trailing-cr     no carriage return at the end
  -d, --minimal               the smallest set of changes
      --horizon-lines=NUM     keep NUM lines of the common start and end
  -H, --speed-large-files     many small changes in a large file

      --help, -v, --version

LTYPE is 'old', 'new' or 'unchanged'; GTYPE is one of them or 'changed'.
Status: 0 same, 1 different, 2 trouble.
";

/// What the command line asks for.
struct Options {
    look: Look,
    search: Search,
    /// Whether a symbolic link is what it leads to.
    follow: bool,
    /// `-N`, and `-P`, which is that for the first file alone.
    new_file: bool,
    new_first: bool,
    recursive: bool,
    text: bool,
    brief: bool,
    report_same: bool,
    strip: bool,
    labels: Vec<String>,
    exclude: Vec<Vec<char>>,
    /// `-S`.
    start: Option<String>,
    fold_names: bool,
    /// The options as the line that names two files shows them.
    switches: String,
}

impl Options {
    /// Whether two files that are the same give no output.
    fn quiet_when_same(&self) -> bool {
        match &self.look.style {
            Style::Columns(columns) => columns.changes_only,
            Style::Formats(formats) => formats.quiet_when_same(),
            _ => true,
        }
    }

    /// Whether files that differ in a byte differ: with `-q` and nothing left out of the comparison.
    fn bytes_alone(&self) -> bool {
        self.brief && self.search.rule.is_plain() && self.look.trifles.is_none() && !self.strip
    }
}

/// What the options say, before it is made into [`Options`].
#[derive(Default)]
struct Given {
    style: Option<char>,
    /// The context of `-C` and `-U`, and that of `-NUM`.
    context: usize,
    is_explicit: bool,
    short_context: Option<usize>,
    formats: Formats,
    functions: Vec<String>,
    /// `-p`.
    names_c: bool,
    like: Vec<String>,
    /// How far white space counts: `-E` and `-Z` as they are given, unless more is.
    tabs: bool,
    trailing: bool,
    space: Option<Space>,
    fold: bool,
    blank: bool,
    width: Option<usize>,
    tab: Option<usize>,
    horizon: usize,
    minimal: bool,
    scattered: bool,
    left: bool,
    changes_only: bool,
    expand: bool,
    lead: bool,
    bare: bool,
    color: Option<bool>,
    palette: Option<String>,
    from: Option<String>,
    to: Option<String>,
    start: Option<String>,
}

/// Why there is nothing to compare.
enum Stop {
    /// A message, with the advice to read the help.
    Usage(String),
    Fatal(String),
    Help,
    Version,
    /// An option for the system's program.
    System(&'static str),
}

/// The most lines or columns there can be.
const MOST: usize = isize::MAX as usize / 4;

/// Reads a count as `strtol` does, which takes nothing for 0; none when it is no number. @param value: the text.
fn count(value: &str) -> Option<usize> {
    if value.is_empty() {
        return Some(0);
    }
    let digits = value.trim_ascii_start();
    let digits = digits.strip_prefix('+').unwrap_or(digits);
    let is_number = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    is_number.then(|| digits.parse().unwrap_or(MOST).min(MOST))
}

/// Sets an option that may be given again only with the same value. @param slot: where it is kept. @param option: the option. @param value: its value.
fn once(slot: &mut Option<String>, option: &str, value: String) -> Result<(), Stop> {
    match slot {
        Some(old) if *old != value => Err(Stop::Usage(format!("conflicting {option} option value '{value}'"))),
        _ => {
            *slot = Some(value);
            Ok(())
        }
    }
}

impl Given {
    /// @param style: the letter of an output form.
    fn style(&mut self, style: char) -> Result<(), Stop> {
        match self.style.replace(style) {
            Some(old) if old != style => Err(Stop::Usage("conflicting output style options".into())),
            _ => Ok(()),
        }
    }

    /// @param unified: whether for `-U`, not `-C`. @param value: the number of lines, if one is given.
    fn context(&mut self, unified: bool, value: Option<&str>) -> Result<(), Stop> {
        let lines = match value {
            Some(value) => count(value).ok_or_else(|| Stop::Usage(format!("invalid context length '{value}'")))?,
            None => 3,
        };
        self.style(if unified { 'u' } else { 'c' })?;
        self.context = self.context.max(lines);
        self.is_explicit = true;
        Ok(())
    }

    /// @param of: what the format is for, as its place in [`Formats`]. @param option: the option. @param value: the format.
    fn group(&mut self, of: usize, option: &str, value: String) -> Result<(), Stop> {
        self.style('D')?;
        once(&mut self.formats.groups[of], option, value)
    }

    /// @param of: what the format is for. @param option: the option. @param value: the format.
    fn line(&mut self, of: usize, option: &str, value: String) -> Result<(), Stop> {
        self.style('D')?;
        once(&mut self.formats.lines[of], option, value)
    }

    /// How far white space counts.
    fn space(&self) -> Space {
        match (self.space, self.tabs, self.trailing) {
            (Some(space), ..) => space,
            (None, true, true) => Space::TabsAndTrailing,
            (None, true, false) => Space::Tabs,
            (None, false, true) => Space::Trailing,
            (None, false, false) => Space::Counts,
        }
    }

    /// The number of lines of context. @param style: the letter of the form.
    fn lines_around(&self, style: char) -> usize {
        let short = self.short_context.filter(|&short| matches!(style, 'c' | 'u') && (short > self.context || !self.is_explicit));
        short.unwrap_or(self.context)
    }
}

/// Makes one regular expression of all given. @param patterns: the expressions.
fn regex(patterns: &[String]) -> Result<Option<Regex>, Stop> {
    let mut one = None;
    for pattern in patterns {
        let parsed = gnu_regex::parse(pattern, Syntax::Basic, false, &mut Vec::new());
        let parsed = parsed.map_err(|e| Stop::Fatal(format!("{}: {e}", crate::ls::quotef(&rawbytes::encode(pattern)))))?;
        one = Some((parsed, pattern.clone()));
    }
    if patterns.len() > 1 {
        let all = patterns.join("\\|");
        one = gnu_regex::parse(&all, Syntax::Basic, false, &mut Vec::new()).ok().map(|parsed| (parsed, all));
    }
    let Some((parsed, source)) = one else { return Ok(None) };
    Regex::new(parsed, source.into_bytes(), false, false).map(Some).map_err(Stop::Fatal)
}

/// Where the two columns of `-y` stand. @param width: how wide the output is. @param tab: how wide a tab is, 1 where none is written.
fn columns(width: usize, tab: usize) -> (usize, usize) {
    let middle = (width >> 1) + ((tab + 3) >> 1) + (width & (tab + 3) & 1);
    let second = middle - middle % tab;
    let half = second.saturating_sub(3).min(width.saturating_sub(second));
    (half, if half > 0 { second } else { width })
}

/// Reads the command line. @param io: the command's streams. @param args: its words. @returns the options and the pairs to compare.
fn parse(io: &mut Io, args: &[&str]) -> Result<(Options, Vec<(String, String)>), Stop> {
    let mut o = Options {
        look: Look {
            style: Style::Normal,
            context: 0,
            function: None,
            expand: false,
            tab: 8,
            lead: false,
            bare: false,
            trifles: None,
            palette: None,
        },
        search: Search {
            rule: Rule { fold: false, space: Space::Counts, tab: 8 },
            horizon: 0,
            minimal: false,
            scattered: false,
            ends_count: true,
        },
        follow: true,
        new_file: false,
        new_first: false,
        recursive: false,
        text: false,
        brief: false,
        report_same: false,
        strip: false,
        labels: Vec::new(),
        exclude: Vec::new(),
        start: None,
        fold_names: false,
        switches: String::new(),
    };
    let mut given = Given::default();
    let mut is_operand = vec![false; args.len()];
    let mut operands = Vec::new();
    let mut after_digit = false;
    for item in scan_with_origins(args, &SPEC) {
        let (at, item) = item.map_err(Stop::Usage)?;
        if let Item::Operand(name) = item {
            is_operand[at] = true;
            operands.push(name);
            continue;
        }
        let digit = if let Item::Short(c @ '0'..='9', _) = item { c.to_digit(10) } else { None };
        if let Some(digit) = digit {
            let before = given.short_context.filter(|_| after_digit).unwrap_or(0);
            given.short_context = Some((before * 10 + digit as usize).min(MOST));
        }
        after_digit = digit.is_some();
        if !after_digit {
            option(io, &mut o, &mut given, item)?;
        }
    }
    let style = given.style.unwrap_or(if given.names_c { 'c' } else { 'o' });
    if given.style.is_none() && given.names_c {
        given.context = 3;
    }
    let tab = given.tab.unwrap_or(8);
    o.look.style = match style {
        'c' => Style::Context,
        'u' => Style::Unified,
        'e' => Style::Ed,
        'f' => Style::Forward,
        'n' => Style::Rcs,
        'y' => {
            let (half, second) = columns(given.width.unwrap_or(130), if given.expand { 1 } else { tab });
            Style::Columns(Columns { half, second, left: given.left, changes_only: given.changes_only })
        }
        'D' => {
            let mut formats = std::mem::take(&mut given.formats);
            formats.complete();
            Style::Formats(formats)
        }
        _ => Style::Normal,
    };
    let space = given.space();
    o.look.context = given.lines_around(style);
    o.look.function = regex(&given.functions)?;
    o.look.expand = given.expand;
    o.look.tab = tab;
    o.look.lead = given.lead;
    o.look.bare = given.bare;
    if given.blank || !given.like.is_empty() {
        o.look.trifles = Some(Trifles { blank: given.blank, space, like: regex(&given.like)? });
    }
    if given.color.unwrap_or(false) {
        match Palette::read(&rawbytes::encode(given.palette.as_deref().unwrap_or_default())) {
            Ok(palette) => o.look.palette = Some(palette),
            Err(faults) => faults.iter().for_each(|fault| io.complain("diff", fault)),
        }
    }
    o.search = Search {
        rule: Rule { fold: given.fold, space, tab },
        horizon: given.horizon.max(o.look.context),
        minimal: given.minimal,
        scattered: given.scattered,
        ends_count: !matches!(o.look.style, Style::Ed | Style::Forward),
    };
    o.start = given.start;
    o.switches = args.iter().zip(&is_operand).filter(|(_, is_operand)| !**is_operand).map(|(word, _)| files::switch(word)).collect();
    let pairs = match (given.from, given.to) {
        (Some(_), Some(_)) => return Err(Stop::Fatal("--from-file and --to-file both specified".into())),
        (Some(from), None) => operands.into_iter().map(|name| (from.clone(), name)).collect(),
        (None, Some(to)) => operands.into_iter().map(|name| (name, to.clone())).collect(),
        (None, None) => {
            if let Some(extra) = operands.get(2) {
                return Err(Stop::Usage(format!("extra operand '{extra}'")));
            }
            let last = operands.last().map(String::as_str).or(args.last().copied()).unwrap_or("diff").to_owned();
            let [a, b] = <[String; 2]>::try_from(operands).map_err(|_| Stop::Usage(format!("missing operand after '{last}'")))?;
            vec![(a, b)]
        }
    };
    Ok((o, pairs))
}

/// Takes one option. @param io: the command's streams. @param o: what it sets. @param given: the rest it sets. @param item: the option.
fn option(io: &mut Io, o: &mut Options, given: &mut Given, item: Item) -> Result<(), Stop> {
    let (name, value) = match item {
        Item::Short(c, value) => (long_name(c), value),
        Item::Long(name, value) => (name, value),
        Item::Operand(_) => return Ok(()),
    };
    let text = value.clone().unwrap_or_default();
    match name {
        "binary" | "inhibit-hunk-merge" => {}
        "brief" => o.brief = true,
        "changed-group-format" => given.group(formats::CHANGED, "--changed-group-format", text)?,
        "color" => {
            given.color = Some(match value.as_deref() {
                Some("always") => true,
                Some("never") => false,
                None | Some("auto") => io.out_is_tty && io.env("TERM").is_some_and(|term| term != "dumb"),
                Some(other) => return Err(Stop::Usage(format!("invalid color '{other}'"))),
            });
        }
        "-c" | "-u" => {
            given.style(if name == "-u" { 'u' } else { 'c' })?;
            given.context = given.context.max(3);
        }
        "context" | "unified" => given.context(name == "unified", value.as_deref())?,
        "ed" => given.style('e')?,
        "exclude" => o.exclude.push(text.chars().collect()),
        "exclude-from" => o.exclude.extend(files::patterns(io, &text).map_err(Stop::Fatal)?),
        "expand-tabs" => given.expand = true,
        "forward-ed" => given.style('f')?,
        "from-file" => once(&mut given.from, "--from-file", text)?,
        "help" => return Err(Stop::Help),
        "horizon-lines" => {
            let lines = count(&text).ok_or_else(|| Stop::Usage(format!("invalid horizon length '{text}'")))?;
            given.horizon = given.horizon.max(lines);
        }
        "ifdef" => {
            for (of, format) in Formats::ifdef(&text).into_iter().enumerate() {
                given.group(of, "-D", format)?;
            }
        }
        "ignore-all-space" => given.space = Some(Space::Ignored),
        "ignore-blank-lines" => given.blank = true,
        "ignore-case" => given.fold = true,
        "ignore-file-name-case" => o.fold_names = true,
        "ignore-matching-lines" => {
            given.like.push(text);
            regex(&given.like[given.like.len() - 1..])?;
        }
        "ignore-space-change" => given.space = given.space.or(Some(Space::Amount)),
        "ignore-tab-expansion" => given.tabs = true,
        "ignore-trailing-space" => given.trailing = true,
        "initial-tab" => given.lead = true,
        "label" if o.labels.len() == 2 => return Err(Stop::Fatal("too many file label options".into())),
        "label" => o.labels.push(text),
        "left-column" => given.left = true,
        "line-format" => {
            for of in [formats::OLD, formats::NEW, formats::UNCHANGED] {
                given.line(of, "--line-format", text.clone())?;
            }
        }
        "minimal" => given.minimal = true,
        "new-file" => o.new_file = true,
        "new-group-format" => given.group(formats::NEW, "--new-group-format", text)?,
        "new-line-format" => given.line(formats::NEW, "--new-line-format", text)?,
        "no-dereference" => o.follow = false,
        "no-ignore-file-name-case" => o.fold_names = false,
        "normal" => given.style('o')?,
        "old-group-format" => given.group(formats::OLD, "--old-group-format", text)?,
        "old-line-format" => given.line(formats::OLD, "--old-line-format", text)?,
        "paginate" => return Err(Stop::System("-l needs the program 'pr'")),
        "palette" => given.palette = Some(text),
        "rcs" => given.style('n')?,
        "recursive" => o.recursive = true,
        "report-identical-files" => o.report_same = true,
        "sdiff-merge-assist" => return Err(Stop::System("--sdiff-merge-assist is for the program 'sdiff'")),
        "show-c-function" => {
            given.names_c = true;
            given.functions.push("^[[:alpha:]$_]".into());
        }
        "show-function-line" => {
            given.functions.push(text);
            regex(&given.functions[given.functions.len() - 1..])?;
        }
        "side-by-side" => given.style('y')?,
        "speed-large-files" => given.scattered = true,
        "starting-file" => once(&mut given.start, "-S", text)?,
        "strip-trailing-cr" => o.strip = true,
        "suppress-blank-empty" => given.bare = true,
        "suppress-common-lines" => given.changes_only = true,
        "tabsize" | "width" => {
            let slot = if name == "width" { &mut given.width } else { &mut given.tab };
            let number = count(&text).filter(|&number| number > 0).ok_or_else(|| Stop::Usage(format!("invalid {name} '{text}'")))?;
            if slot.replace(number).is_some_and(|old| old != number) {
                return Err(Stop::Fatal(format!("conflicting {name} options")));
            }
        }
        "text" => o.text = true,
        "to-file" => once(&mut given.to, "--to-file", text)?,
        "unchanged-group-format" => given.group(formats::UNCHANGED, "--unchanged-group-format", text)?,
        "unchanged-line-format" => given.line(formats::UNCHANGED, "--unchanged-line-format", text)?,
        "unidirectional-new-file" => o.new_first = true,
        "version" => return Err(Stop::Version),
        other => return Err(Stop::Usage(format!("unrecognized option '--{other}'"))),
    }
    Ok(())
}

/// The name of an option that has a letter too; `-c` and `-u` are their own, for they set no context of their own. @param letter: the letter.
fn long_name(letter: char) -> &'static str {
    match letter {
        'a' => "text",
        'b' => "ignore-space-change",
        'B' => "ignore-blank-lines",
        'c' => "-c",
        'C' => "context",
        'd' => "minimal",
        'D' => "ifdef",
        'e' => "ed",
        'E' => "ignore-tab-expansion",
        'f' => "forward-ed",
        'F' => "show-function-line",
        'h' => "inhibit-hunk-merge",
        'H' => "speed-large-files",
        'i' => "ignore-case",
        'I' => "ignore-matching-lines",
        'l' => "paginate",
        'L' => "label",
        'n' => "rcs",
        'N' => "new-file",
        'p' => "show-c-function",
        'P' => "unidirectional-new-file",
        'q' => "brief",
        'r' => "recursive",
        's' => "report-identical-files",
        'S' => "starting-file",
        't' => "expand-tabs",
        'T' => "initial-tab",
        'u' => "-u",
        'U' => "unified",
        'v' => "version",
        'w' => "ignore-all-space",
        'W' => "width",
        'x' => "exclude",
        'X' => "exclude-from",
        'y' => "side-by-side",
        _ => "ignore-trailing-space",
    }
}

/// Runs `diff`; returns the status. @param io: the command's streams. @param args: the command line.
fn run(io: &mut Io, args: &[&str]) -> u8 {
    let (o, pairs) = match parse(io, args) {
        Ok(asked) => asked,
        Err(Stop::Usage(message)) => {
            io.complain("diff", &message);
            io.complain("diff", "Try 'diff --help' for more information.");
            return 2;
        }
        Err(Stop::Fatal(message)) => {
            io.complain("diff", &message);
            return 2;
        }
        Err(Stop::System(message)) => return io.refuse(2, &format!("diff: {message}")),
        Err(stop) => {
            let version = concat!("diff (lajush) ", env!("CARGO_PKG_VERSION"), "\n");
            let text = if matches!(stop, Stop::Help) { HELP } else { version };
            return if io.out.write_all(text.as_bytes()).is_ok() { 0 } else { 2 };
        }
    };
    let mut run = Run { io: &mut *io, o: &o };
    let done = pairs.iter().try_fold(0, |status, (a, b)| run.operands(a, b).map(|one| status.max(one)));
    match done.and_then(|status| io.out.flush().map(|()| status)) {
        Ok(status) => status,
        Err(e) if broken_pipe(&e) => BROKEN_PIPE_STATUS,
        Err(e) => {
            io.complain_io("diff", "standard output", &e);
            2
        }
    }
}

/// The hunks of `diff -u`, without the lines that name the files, that turn one text into another; empty where they are the same. @param a: the first text. @param b: the second. @param context: how many lines around each change.
pub(crate) fn unified_hunks(a: &[u8], b: &[u8], context: usize) -> Vec<u8> {
    let look = Look {
        style: Style::Unified,
        context,
        function: None,
        expand: false,
        tab: 8,
        lead: false,
        bare: false,
        trifles: None,
        palette: None,
    };
    let rule = Rule { fold: false, space: Space::Counts, tab: 8 };
    let how = Search { rule, horizon: context, minimal: false, scattered: false, ends_count: true };
    let (a, b) = (Text::new(a.into()), Text::new(b.into()));
    let mut out = Vec::new();
    let shown = Page::new(&mut out, &look, Vec::new(), &a, &b).show(&script::changes(&a, &b, &how));
    if shown.is_ok() { out } else { Vec::new() }
}

#[cfg(test)]
mod tests {
    use super::unified_hunks;

    #[test]
    fn hunks_alone_with_their_context() {
        let (a, b) = (b"1\n2\n3\n4\n5\n6\n7\n", b"1\n2\n3\nfour\n5\n6\n7\n");
        assert_eq!(unified_hunks(a, b, 2), b"@@ -2,5 +2,5 @@\n 2\n 3\n-4\n+four\n 5\n 6\n");
        assert_eq!(unified_hunks(a, a, 2), b"");
        assert_eq!(unified_hunks(b"x\n", b"x", 0), b"@@ -1 +1 @@\n-x\n+x\n\\ No newline at end of file\n");
    }
}
