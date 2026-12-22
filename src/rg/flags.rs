//! The options of `rg`: those of ripgrep 16, with its names, its rules for which of two wins, and its words for a wrong one.

use std::collections::BTreeSet;
use std::ffi::OsString;

use grep_printer::UserColorSpec;
use grep_searcher::Encoding;
use lexopt::Arg;

/// One option: its long name, its letter (`\0` for none), the name that takes it back, what its value is called, and what it does.
type Flag = (&'static str, char, &'static str, &'static str, &'static str);

const NONE: char = '\0';

const FLAGS: &[Flag] = &[
    ("regexp", 'e', "", "PATTERN", "A pattern to search for."),
    ("file", 'f', "", "PATTERNFILE", "Search for patterns from the given file."),
    ("in", NONE, "", "INPUTFILE", "Read paths to search from the given text file."),
    ("in0", NONE, "", "INPUTFILE", "Read paths to search from the given binary file."),
    ("pre", NONE, "no-pre", "COMMAND", "Search output of COMMAND for each PATH."),
    ("pre-glob", NONE, "", "GLOB", "Include or exclude files from a preprocessor."),
    ("search-zip", 'z', "no-search-zip", "", "Search in compressed files."),
    ("case-sensitive", 's', "", "", "Search case sensitively (default)."),
    ("crlf", NONE, "no-crlf", "", "Use CRLF line terminators (nice for Windows)."),
    ("dfa-size-limit", NONE, "", "NUM+SUFFIX?", "The upper size limit of the regex DFA."),
    ("encoding", 'E', "no-encoding", "ENCODING", "Specify the text encoding of files to search."),
    ("engine", NONE, "", "ENGINE", "Specify which regex engine to use."),
    ("fixed-strings", 'F', "no-fixed-strings", "", "Treat all patterns as literals."),
    ("ignore-case", 'i', "", "", "Case insensitive search."),
    ("invert-match", 'v', "no-invert-match", "", "Invert matching."),
    ("line-regexp", 'x', "", "", "Show matches surrounded by line boundaries."),
    ("max-bytes", NONE, "", "NUM", "Limit the number of bytes examined."),
    ("max-count", 'm', "", "NUM", "Limit the number of matching lines."),
    ("mmap", NONE, "no-mmap", "", "Accepted; lajush reads files."),
    ("multiline", 'U', "no-multiline", "", "Enable searching across multiple lines."),
    ("multiline-dotall", NONE, "no-multiline-dotall", "", "Make '.' match line terminators."),
    ("no-unicode", NONE, "unicode", "", "Disable Unicode mode."),
    ("null-data", NONE, "", "", "Use NUL as a line terminator."),
    ("pcre2", 'P', "no-pcre2", "", "Perl's syntax: look-around, backreferences."),
    ("regex-size-limit", NONE, "", "NUM+SUFFIX?", "The size limit of the compiled regex."),
    ("smart-case", 'S', "", "", "Smart case search."),
    ("stop-on-nonmatch", NONE, "", "", "Stop searching after a non-match."),
    ("text", 'a', "no-text", "", "Search binary files as if they were text."),
    ("threads", 'j', "", "NUM", "Set the approximate number of threads to use."),
    ("word-regexp", 'w', "", "", "Show matches surrounded by word boundaries."),
    ("auto-hybrid-regex", NONE, "no-auto-hybrid-regex", "", "Perl's syntax where the pattern needs it."),
    ("no-pcre2-unicode", NONE, "pcre2-unicode", "", "Disable Unicode mode."),
    ("binary", NONE, "no-binary", "", "Search binary files."),
    ("follow", 'L', "no-follow", "", "Follow symbolic links."),
    ("glob", 'g', "", "GLOB", "Include or exclude file paths."),
    ("glob-case-insensitive", NONE, "no-glob-case-insensitive", "", "Process all glob patterns case insensitively."),
    ("glob-not", 'G', "", "GLOB", "Exclude files and directories matching GLOB."),
    ("hidden", '.', "no-hidden", "", "Search hidden files and directories."),
    ("iglob", NONE, "", "GLOB", "Include/exclude paths case insensitively."),
    ("ignore-file", NONE, "", "PATH", "Specify additional ignore files."),
    ("ignore-file-case-insensitive", NONE, "no-ignore-file-case-insensitive", "", "Process ignore files case insensitively."),
    ("max-depth", 'd', "", "NUM", "Descend at most NUM directories."),
    ("max-filesize", NONE, "", "NUM+SUFFIX?", "Ignore files larger than NUM in size."),
    ("no-ignore", NONE, "ignore", "", "Don't use ignore files."),
    ("no-ignore-dot", NONE, "ignore-dot", "", "Don't use .ignore or .rgignore files."),
    ("no-ignore-exclude", NONE, "ignore-exclude", "", "Don't use local exclusion files."),
    ("no-ignore-files", NONE, "ignore-files", "", "Don't use --ignore-file arguments."),
    ("no-ignore-global", NONE, "ignore-global", "", "Don't use global ignore files."),
    ("no-ignore-parent", NONE, "ignore-parent", "", "Don't use ignore files in parent directories."),
    ("no-ignore-vcs", NONE, "ignore-vcs", "", "Don't use ignore files from source control."),
    ("no-require-git", NONE, "require-git", "", "Use .gitignore outside of git repositories."),
    ("one-file-system", NONE, "no-one-file-system", "", "Skip directories on other file systems."),
    ("type", 't', "", "TYPE", "Only search files matching TYPE."),
    ("type-not", 'T', "", "TYPE", "Do not search files matching TYPE."),
    ("type-add", NONE, "", "TYPESPEC", "Add a new glob for a file type."),
    ("type-clear", NONE, "", "TYPE", "Clear globs for a file type."),
    ("unrestricted", 'u', "", "", "Reduce the level of \"smart\" filtering."),
    ("after-context", 'A', "", "NUM", "Show NUM lines after each match."),
    ("before-context", 'B', "", "NUM", "Show NUM lines before each match."),
    ("block-buffered", NONE, "no-block-buffered", "", "Accepted; changes nothing."),
    ("byte-offset", 'b', "no-byte-offset", "", "Print the byte offset for each matching line."),
    ("color", NONE, "", "WHEN", "When to use color."),
    ("colors", NONE, "", "COLOR_SPEC", "Configure color settings and styles."),
    ("column", NONE, "no-column", "", "Show column numbers."),
    ("context", 'C', "", "NUM", "Show NUM lines before and after each match."),
    ("context-separator", NONE, "no-context-separator", "SEPARATOR", "Set the separator for contextual chunks."),
    ("field-context-separator", NONE, "", "SEPARATOR", "Set the field context separator."),
    ("field-match-separator", NONE, "", "SEPARATOR", "Set the field match separator."),
    ("heading", NONE, "no-heading", "", "Print matches grouped by each file."),
    ("help", 'h', "", "", "Show help output."),
    ("hostname-bin", NONE, "", "COMMAND", "Accepted; changes nothing."),
    ("hyperlink-format", NONE, "", "FORMAT", "Set the format of hyperlinks."),
    ("include-zero", NONE, "no-include-zero", "", "Include zero matches in summary output."),
    ("line-buffered", NONE, "no-line-buffered", "", "Write each file's results at once."),
    ("line-number", 'n', "", "", "Show line numbers."),
    ("no-line-number", 'N', "", "", "Suppress line numbers."),
    ("max-columns", 'M', "", "NUM", "Omit lines longer than this limit."),
    ("max-columns-preview", NONE, "no-max-columns-preview", "", "Show preview for lines exceeding the limit."),
    ("null", '0', "", "", "Print a NUL byte after file paths."),
    ("only-matching", 'o', "", "", "Print only matched parts of a line."),
    ("path-separator", NONE, "", "SEPARATOR", "Set the path separator for printing paths."),
    ("passthru", NONE, "", "", "Print both matching and non-matching lines."),
    ("pretty", 'p', "", "", "Alias for colors, headings and line numbers."),
    ("quiet", 'q', "", "", "Do not print anything to stdout."),
    ("replace", 'r', "", "REPLACEMENT", "Replace matches with the given text."),
    ("sort", NONE, "", "SORTBY", "Sort results in ascending order (path is the default)."),
    ("sortr", NONE, "", "SORTBY", "Sort results in descending order."),
    ("sort-files", NONE, "no-sort-files", "", "Sort results by file path."),
    ("trim", NONE, "no-trim", "", "Trim prefix whitespace from matches."),
    ("vimgrep", NONE, "", "", "Print results in a vim compatible format."),
    ("with-filename", 'H', "", "", "Print the file path with each matching line."),
    ("no-filename", 'I', "", "", "Never print the path with each matching line."),
    ("count", 'c', "", "", "Show count of matching lines for each file."),
    ("count-matches", NONE, "", "", "Show count of every match for each file."),
    ("files-with-matches", 'l', "", "", "Print the paths with at least one match."),
    ("files-without-match", NONE, "", "", "Print the paths that contain zero matches."),
    ("json", NONE, "no-json", "", "Show search results in a JSON Lines format."),
    ("debug", NONE, "", "", "Accepted; changes nothing."),
    ("no-ignore-messages", NONE, "ignore-messages", "", "Suppress gitignore parse error messages."),
    ("no-messages", NONE, "messages", "", "Suppress some error messages."),
    ("stats", NONE, "no-stats", "", "Print statistics about the search."),
    ("trace", NONE, "", "", "Accepted; changes nothing."),
    ("files", NONE, "", "", "Print each file that would be searched."),
    ("generate", NONE, "", "KIND", "Generate man pages and completion scripts."),
    ("no-config", NONE, "", "", "Never read configuration files."),
    ("pcre2-version", NONE, "", "", "Say what -P uses."),
    ("type-list", NONE, "", "", "Show all supported file types."),
    ("version", 'V', "", "", "Print the version."),
];

/// Other names of options.
const ALIASES: [(&str, &str); 2] = [("maxdepth", "max-depth"), ("passthrough", "passthru")];

/// What is printed.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum Mode {
    #[default]
    Lines,
    WithMatch,
    WithoutMatch,
    Count,
    CountMatches,
    Json,
    Files,
    Types,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Case {
    #[default]
    Sensitive,
    Insensitive,
    Smart,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Boundary {
    Line,
    Word,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Engine {
    #[default]
    Rust,
    Perl,
    Auto,
}

/// What a file with a NUL byte is taken for.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Binary {
    #[default]
    Auto,
    Search,
    Text,
}

#[derive(Clone, Default)]
pub(super) enum Coding {
    #[default]
    Auto,
    Raw,
    Given(Encoding),
}

/// The lines printed around a match.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Context {
    pub(super) all: bool,
    before: Option<usize>,
    after: Option<usize>,
    both: Option<usize>,
}

impl Context {
    /// How many lines before and after a match: `-B` and `-A` win over `-C`, wherever they stand.
    pub(super) fn lines(self) -> (usize, usize) {
        let both = self.both.unwrap_or(0);
        (self.before.unwrap_or(both), self.after.unwrap_or(both))
    }

    /// The same without `--passthru`, which a count of lines takes back.
    fn limited(self) -> Self {
        if self.all { Self::default() } else { self }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum By {
    Path,
    Modified,
    Accessed,
    Created,
}

/// Where a pattern comes from.
pub(super) enum Source {
    Text(String),
    File(String),
}

/// Where a path comes from.
pub(super) enum Input {
    Path(String),
    /// A file with a path on each line.
    Lines(String),
    /// A file with a NUL byte after each path.
    Nul(String),
}

/// A change to the file types.
pub(super) enum Type {
    Select(String),
    Negate(String),
    Add(String),
    Clear(String),
}

/// What not to heed of the files that say what is left out.
#[derive(Clone, Copy, Default)]
pub(super) struct Unheeded {
    pub(super) dot: bool,
    pub(super) exclude: bool,
    pub(super) global: bool,
    pub(super) parent: bool,
    pub(super) vcs: bool,
    pub(super) files: bool,
}

/// What a command line asks for.
#[derive(Default)]
pub(super) struct Options {
    pub(super) mode: Mode,
    pub(super) patterns: Vec<Source>,
    pub(super) inputs: Vec<Input>,
    pub(super) case: Case,
    pub(super) boundary: Option<Boundary>,
    pub(super) engine: Engine,
    pub(super) fixed: bool,
    pub(super) ascii: bool,
    pub(super) multiline: bool,
    pub(super) dot_all: bool,
    pub(super) crlf: bool,
    pub(super) null_data: bool,
    pub(super) regex_limit: Option<usize>,
    pub(super) dfa_limit: Option<usize>,
    pub(super) invert: bool,
    pub(super) max_count: Option<u64>,
    pub(super) max_bytes: Option<u64>,
    pub(super) stop_on_nonmatch: bool,
    pub(super) coding: Coding,
    pub(super) binary: Binary,
    pub(super) zip: bool,
    pub(super) pre: Option<String>,
    pub(super) follow: bool,
    pub(super) hidden: bool,
    pub(super) globs: Vec<String>,
    pub(super) iglobs: Vec<String>,
    pub(super) globs_ignore_case: bool,
    pub(super) ignore_files: Vec<String>,
    pub(super) ignore_files_ignore_case: bool,
    pub(super) unheeded: Unheeded,
    pub(super) no_require_git: bool,
    pub(super) one_file_system: bool,
    pub(super) max_depth: Option<usize>,
    pub(super) max_filesize: Option<u64>,
    pub(super) types: Vec<Type>,
    unrestricted: u8,
    pub(super) threads: Option<usize>,
    pub(super) context: Context,
    pub(super) byte_offset: bool,
    pub(super) color: bool,
    pub(super) colors: Vec<UserColorSpec>,
    pub(super) column: Option<bool>,
    pub(super) heading: bool,
    pub(super) hyperlink: grep_printer::HyperlinkFormat,
    pub(super) include_zero: bool,
    pub(super) line_number: Option<bool>,
    pub(super) max_columns: Option<u64>,
    pub(super) max_columns_preview: bool,
    pub(super) null: bool,
    pub(super) only_matching: bool,
    pub(super) path_separator: Option<u8>,
    /// Between parts that do not touch, between the fields of a line around a match, and between those of a match.
    pub(super) separators: Separators,
    pub(super) quiet: bool,
    pub(super) replace: Option<String>,
    pub(super) sort: Option<(By, bool)>,
    pub(super) stats: bool,
    pub(super) trim: bool,
    pub(super) vimgrep: bool,
    pub(super) with_filename: Option<bool>,
    pub(super) at_once: bool,
    pub(super) no_messages: bool,
    pub(super) no_ignore_messages: bool,
    no_config: bool,
    special: Option<Special>,
}

pub(super) struct Separators {
    pub(super) chunks: Option<Vec<u8>>,
    pub(super) around: Vec<u8>,
    pub(super) matched: Vec<u8>,
}

impl Default for Separators {
    fn default() -> Self {
        Self { chunks: Some(b"--".to_vec()), around: b"-".to_vec(), matched: b":".to_vec() }
    }
}

/// What is answered without a search, whatever else a command line says.
#[derive(Clone, Copy)]
enum Special {
    Help,
    Version,
    Perl,
}

/// What a command line comes to.
pub(super) enum Asked {
    Search(Box<Options>),
    Text(String),
}

/// Reads a command line, after the options of the file `RIPGREP_CONFIG_PATH` names. @param args: what follows the name.
/// @param config: gives the options of that file. @returns what it asks for, or what is wrong with it.
pub(super) fn parse(args: &[String], config: impl FnOnce() -> Vec<String>) -> Result<Asked, String> {
    let mut options = read(args.to_vec())?;
    if options.special.is_none() && !options.no_config {
        let mut all = config();
        if !all.is_empty() {
            all.extend_from_slice(args);
            options = read(all)?;
        }
    }
    Ok(match options.special {
        Some(Special::Help) => Asked::Text(help()),
        Some(Special::Version) => Asked::Text(format!("rg (lajush) {}\n", env!("CARGO_PKG_VERSION"))),
        Some(Special::Perl) => {
            let (major, minor) = grep_pcre2::version();
            let jit = if grep_pcre2::is_jit_available() { "available" } else { "unavailable" };
            Asked::Text(format!("PCRE2 {major}.{minor} is available (JIT is {jit})\n"))
        }
        None => Asked::Search(Box::new(options)),
    })
}

/// @param args: a command line.
fn read(args: Vec<String>) -> Result<Options, String> {
    let mut options = Options::default();
    // @param e: what is wrong with a word.
    let wrong = |e: lexopt::Error| format!("invalid CLI arguments: {e}");
    let mut parser = lexopt::Parser::from_args(args.into_iter().map(OsString::from));
    while let Some(arg) = parser.next().map_err(wrong)? {
        let (shown, found) = match arg {
            Arg::Value(path) => {
                options.inputs.push(Input::Path(path.to_string_lossy().into_owned()));
                continue;
            }
            Arg::Short(letter) => {
                (format!("-{letter}"), FLAGS.iter().find(|flag| flag.1 == letter && letter != NONE).map(|flag| (flag, true)))
            }
            Arg::Long(name) => {
                let known = ALIASES.iter().find(|(alias, _)| *alias == name).map_or(name, |(_, known)| *known);
                let on = FLAGS.iter().find(|flag| flag.0 == known).map(|flag| (flag, true));
                let off = || FLAGS.iter().find(|flag| !flag.2.is_empty() && flag.2 == name).map(|flag| (flag, false));
                (format!("--{name}"), on.or_else(off))
            }
        };
        let Some((flag, on)) = found else {
            return Err(unknown(&shown));
        };
        let mut value = None;
        if on && !flag.3.is_empty() {
            let given = parser.value().map_err(|e| format!("missing value for flag {shown}: {e}"))?;
            value = Some(given.to_string_lossy().into_owned());
        }
        set(&mut options, flag.0, value, on).map_err(|e| format!("error parsing flag {shown}: {e}"))?;
    }
    Ok(options)
}

/// @param shown: an option there is none of. @returns what is said of it, with the options whose names share enough groups of three letters with it.
fn unknown(shown: &str) -> String {
    let mut text = format!("unrecognized flag {shown}");
    let Some(name) = shown.strip_prefix("--") else { return text };
    let names = FLAGS.iter().flat_map(|flag| [flag.0, flag.2]).chain(ALIASES.iter().map(|(alias, _)| *alias));
    let given = triples(name);
    let near: Vec<String> =
        names.filter(|name| !name.is_empty() && alike(&given, &triples(name))).map(|name| format!("--{name}")).collect();
    if !near.is_empty() {
        text.push_str("\n\nsimilar flags that are available: ");
        text.push_str(&near.join(", "));
    }
    text
}

/// @param name: the name of an option. @returns its groups of three letters.
fn triples(name: &str) -> BTreeSet<[u8; 3]> {
    match *name.as_bytes() {
        [] => BTreeSet::from([*b"!!!"]),
        [a] => BTreeSet::from([[a, b'!', b'!']]),
        [a, b] => BTreeSet::from([[a, b, b'!']]),
        ref long => long.windows(3).map(|three| [three[0], three[1], three[2]]).collect(),
    }
}

/// @param a: the triples of one name. @param b: those of another. @returns whether two in five of all are in both.
fn alike(a: &BTreeSet<[u8; 3]>, b: &BTreeSet<[u8; 3]>) -> bool {
    a.intersection(b).count() * 5 >= a.union(b).count() * 2
}

/// @param text: a value.
fn number<T: std::str::FromStr<Err = std::num::ParseIntError>>(text: &str) -> Result<T, String> {
    text.parse().map_err(|e| format!("value is not a valid number: {e}"))
}

/// @param text: a size, such as `10M`.
fn size(text: &str) -> Result<u64, String> {
    grep_cli::parse_human_readable_size(text).map_err(|e| format!("invalid size: {e}"))
}

/// @param text: what the results are sorted by.
fn by(text: &str) -> Result<Option<By>, String> {
    Ok(Some(match text {
        "none" => return Ok(None),
        "path" => By::Path,
        "modified" => By::Modified,
        "accessed" => By::Accessed,
        "created" => By::Created,
        _ => return Err(format!("choice '{text}' is unrecognized")),
    }))
}

/// Carries out one option. @param o: what is asked for so far. @param name: the option's long name. @param value: its value, if it takes one.
/// @param on: false for the name that takes it back.
fn set(o: &mut Options, name: &str, value: Option<String>, on: bool) -> Result<(), String> {
    // @param engine: the one an option turns on.
    let engine = |engine| if on { engine } else { Engine::Rust };
    let text = value.unwrap_or_default();
    match name {
        "regexp" => o.patterns.push(Source::Text(text)),
        "file" => o.patterns.push(Source::File(text)),
        "in" => o.inputs.push(Input::Lines(text)),
        "in0" => o.inputs.push(Input::Nul(text)),
        "pre" => {
            o.pre = Some(text).filter(|command| !command.is_empty());
            o.zip &= o.pre.is_none();
        }
        "search-zip" => {
            o.zip = on;
            o.pre = o.pre.take().filter(|_| !on);
        }
        "case-sensitive" => o.case = Case::Sensitive,
        "ignore-case" => o.case = Case::Insensitive,
        "smart-case" => o.case = Case::Smart,
        "crlf" => {
            o.crlf = on;
            o.null_data &= !on;
        }
        "null-data" => (o.crlf, o.null_data) = (false, true),
        "dfa-size-limit" => o.dfa_limit = Some(usize::try_from(size(&text)?).map_err(|_| "size is too big".to_owned())?),
        "regex-size-limit" => o.regex_limit = Some(usize::try_from(size(&text)?).map_err(|_| "size is too big".to_owned())?),
        "encoding" => {
            o.coding = match &*text {
                "" if !on => Coding::Auto,
                "auto" => Coding::Auto,
                "none" => Coding::Raw,
                label => Coding::Given(Encoding::new(label).map_err(|e| e.to_string())?),
            };
        }
        "engine" => {
            o.engine = match &*text {
                "default" => Engine::Rust,
                "pcre2" => Engine::Perl,
                "auto" => Engine::Auto,
                _ => return Err(format!("unrecognized regex engine '{text}'")),
            };
        }
        "pcre2" => o.engine = engine(Engine::Perl),
        "auto-hybrid-regex" => o.engine = engine(Engine::Auto),
        "fixed-strings" => o.fixed = on,
        "no-unicode" | "no-pcre2-unicode" => o.ascii = on,
        "invert-match" => o.invert = on,
        "line-regexp" => o.boundary = Some(Boundary::Line),
        "word-regexp" => o.boundary = Some(Boundary::Word),
        "max-bytes" => o.max_bytes = Some(number(&text)?),
        "max-count" => o.max_count = Some(number(&text)?),
        "multiline" => {
            o.multiline = on;
            o.stop_on_nonmatch &= !on;
        }
        "multiline-dotall" => o.dot_all = on,
        "stop-on-nonmatch" => (o.stop_on_nonmatch, o.multiline) = (true, false),
        "text" => o.binary = if on { Binary::Text } else { Binary::Auto },
        "binary" => o.binary = if on { Binary::Search } else { Binary::Auto },
        "threads" => o.threads = Some(number(&text)?).filter(|threads| *threads != 0),
        "follow" => o.follow = on,
        "hidden" => o.hidden = on,
        "glob" => o.globs.push(text),
        "glob-not" => o.globs.push(text.strip_prefix('!').map_or_else(|| format!("!{text}"), str::to_owned)),
        "iglob" => o.iglobs.push(text),
        "glob-case-insensitive" => o.globs_ignore_case = on,
        "ignore-file" => o.ignore_files.push(text),
        "ignore-file-case-insensitive" => o.ignore_files_ignore_case = on,
        "max-depth" => o.max_depth = Some(number(&text)?),
        "max-filesize" => o.max_filesize = Some(size(&text)?),
        "no-ignore" => o.unheeded = Unheeded { dot: on, exclude: on, global: on, parent: on, vcs: on, files: o.unheeded.files },
        "no-ignore-dot" => o.unheeded.dot = on,
        "no-ignore-exclude" => o.unheeded.exclude = on,
        "no-ignore-files" => o.unheeded.files = on,
        "no-ignore-global" => o.unheeded.global = on,
        "no-ignore-parent" => o.unheeded.parent = on,
        "no-ignore-vcs" => o.unheeded.vcs = on,
        "no-require-git" => o.no_require_git = on,
        "one-file-system" => o.one_file_system = on,
        "type" => o.types.push(Type::Select(text)),
        "type-not" => o.types.push(Type::Negate(text)),
        "type-add" => o.types.push(Type::Add(text)),
        "type-clear" => o.types.push(Type::Clear(text)),
        "unrestricted" => {
            o.unrestricted += 1;
            match o.unrestricted {
                1 => set(o, "no-ignore", None, true)?,
                2 => o.hidden = true,
                3 => o.binary = Binary::Search,
                _ => return Err("flag can only be repeated up to 3 times".to_owned()),
            }
        }
        "after-context" => o.context = Context { after: Some(number(&text)?), ..o.context.limited() },
        "before-context" => o.context = Context { before: Some(number(&text)?), ..o.context.limited() },
        "context" => o.context = Context { both: Some(number(&text)?), ..o.context.limited() },
        "passthru" => o.context = Context { all: true, ..Context::default() },
        "byte-offset" => o.byte_offset = on,
        "color" => {
            o.color = match &*text {
                "never" | "auto" => false,
                "always" | "ansi" => true,
                _ => return Err(format!("choice '{text}' is unrecognized")),
            };
        }
        "colors" => o.colors.push(text.parse().map_err(|e: grep_printer::ColorError| e.to_string())?),
        "column" => o.column = Some(on),
        "context-separator" => o.separators.chunks = on.then(|| grep_cli::unescape(&text)),
        "field-context-separator" => o.separators.around = grep_cli::unescape(&text),
        "field-match-separator" => o.separators.matched = grep_cli::unescape(&text),
        "heading" => o.heading = on,
        "hyperlink-format" => {
            o.hyperlink = text.parse().map_err(|e: grep_printer::HyperlinkFormatError| format!("invalid hyperlink format: {e}"))?;
        }
        "include-zero" => o.include_zero = on,
        "line-buffered" => o.at_once = on,
        "line-number" => o.line_number = Some(true),
        "no-line-number" => o.line_number = Some(false),
        "max-columns" => o.max_columns = Some(number(&text)?).filter(|columns| *columns != 0),
        "max-columns-preview" => o.max_columns_preview = on,
        "null" => o.null = true,
        "only-matching" => o.only_matching = true,
        "path-separator" => {
            let raw = grep_cli::unescape(&text);
            if raw.len() > 1 {
                return Err(format!(
                    "A path separator must be exactly one byte, but the given separator is {} bytes: {text}\n\
                     In some shells on Windows '/' is automatically expanded. Use '//' instead.",
                    raw.len()
                ));
            }
            o.path_separator = raw.first().copied();
        }
        "pretty" => (o.color, o.heading, o.line_number) = (true, true, Some(true)),
        "quiet" => o.quiet = true,
        "replace" => o.replace = Some(text),
        "sort" => o.sort = by(&text)?.map(|by| (by, false)),
        "sortr" => o.sort = by(&text)?.map(|by| (by, true)),
        "sort-files" => o.sort = on.then_some((By::Path, false)),
        "trim" => o.trim = on,
        "vimgrep" => o.vimgrep = true,
        "with-filename" => o.with_filename = Some(true),
        "no-filename" => o.with_filename = Some(false),
        "count" => o.mode = Mode::Count,
        "count-matches" => o.mode = Mode::CountMatches,
        "files-with-matches" => o.mode = Mode::WithMatch,
        "files-without-match" => o.mode = Mode::WithoutMatch,
        "json" if on => o.mode = Mode::Json,
        "json" if o.mode == Mode::Json => o.mode = Mode::Lines,
        "files" => o.mode = Mode::Files,
        "type-list" => o.mode = Mode::Types,
        "stats" => o.stats = on,
        "no-messages" => o.no_messages = on,
        "no-ignore-messages" => o.no_ignore_messages = on,
        "no-config" => o.no_config = true,
        "generate" => return Err("lajush has no man page or completion scripts for rg".to_owned()),
        "help" => o.special = Some(Special::Help),
        "version" => o.special = Some(Special::Version),
        "pcre2-version" => o.special = Some(Special::Perl),
        _ => {}
    }
    Ok(())
}

/// What `--help` prints.
fn help() -> String {
    let mut text =
        "Usage: rg [OPTIONS] PATTERN [PATH ...]\n       rg [OPTIONS] --files [PATH ...]\n\nOptions (as ripgrep 16 has them):\n".to_owned();
    for (name, letter, _, value, what) in FLAGS {
        let letter = if *letter == NONE { "    ".to_owned() } else { format!("-{letter}, ") };
        let value = if value.is_empty() { String::new() } else { format!("={value}") };
        text.push_str(&format!("  {letter}{:<40} {what}\n", format!("--{name}{value}")));
    }
    text
}
