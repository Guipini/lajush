//! `fd`'s command line, read by the rules of fd's own parser: an option given twice counts once, and of two opposite ones the last counts.

use std::ffi::OsString;

use lexopt::{Arg, Parser, ValueExt};

use super::filter::{Size, Types};
use super::run::{Template, templates};

/// What a pattern is.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    #[default]
    Regex,
    Fixed,
    Glob,
    Exact,
}

/// Whether `./` is left out before a name.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) enum Strip {
    #[default]
    Auto,
    Always,
    Never,
}

/// Which files of rules are not heeded.
#[derive(Default, Debug)]
pub(super) struct Unheeded {
    pub(super) all: bool,
    pub(super) vcs: bool,
    pub(super) parent: bool,
    pub(super) global: bool,
}

#[derive(Default, Debug)]
pub(super) struct Options {
    /// Those of `--and`, then the first word of the command line.
    pub(super) patterns: Vec<String>,
    pub(super) paths: Vec<String>,
    pub(super) kind: Kind,
    pub(super) ignore_case: bool,
    pub(super) case_sensitive: bool,
    pub(super) hidden: bool,
    pub(super) unheeded: Unheeded,
    pub(super) no_require_git: bool,
    pub(super) ignore_files: Vec<String>,
    pub(super) ignore_contain: Vec<String>,
    pub(super) excludes: Vec<String>,
    pub(super) one_file_system: bool,
    pub(super) follow: bool,
    pub(super) prune: bool,
    pub(super) full_path: bool,
    pub(super) max_depth: Option<usize>,
    pub(super) min_depth: Option<usize>,
    pub(super) threads: Option<usize>,
    pub(super) types: Option<Types>,
    pub(super) extensions: Vec<String>,
    pub(super) sizes: Vec<Size>,
    pub(super) changed_within: Option<String>,
    pub(super) changed_before: Option<String>,
    #[cfg(unix)]
    pub(super) owner: Option<super::filter::Owner>,
    pub(super) max_results: Option<usize>,
    pub(super) quiet: bool,
    pub(super) absolute: bool,
    pub(super) print0: bool,
    pub(super) strip: Strip,
    pub(super) separator: Option<String>,
    pub(super) format: Option<String>,
    pub(super) show_errors: bool,
    pub(super) base: Option<String>,
    /// The commands of `-x`, or those of `-X` and `-l` if `batch` is set.
    pub(super) commands: Vec<Vec<Template>>,
    pub(super) batch: bool,
    pub(super) batch_size: usize,
}

/// What a command line asks for.
#[derive(Debug)]
pub(super) enum Asked {
    Search(Box<Options>),
    Text(String),
}

/// A command line while it is read: what one option says of another shows only at its end.
#[derive(Default)]
struct Reading {
    o: Options,
    pattern: Option<String>,
    paths: Vec<String>,
    search_paths: Vec<String>,
    hidden: Option<bool>,
    no_ignore: Option<bool>,
    unrestricted: bool,
    glob: bool,
    fixed: bool,
    exact: bool,
    depth: Option<usize>,
    exact_depth: Option<usize>,
    most: Option<usize>,
    one: bool,
    list: bool,
    each: Vec<Vec<String>>,
    all: Vec<Vec<String>>,
    batch_size: Option<usize>,
    strip: Option<Strip>,
    /// What was given, as messages name it: where two do not go together, the first is named first.
    given: Vec<String>,
}

/// @param args: the command line. @returns what it asks for, or what is wrong with it.
pub(super) fn parse(args: Vec<String>) -> Result<Asked, String> {
    let mut parser = Parser::from_args(args.into_iter().map(OsString::from));
    let mut r = Reading::default();
    while let Some(arg) = parser.next().map_err(fault)? {
        let name = match arg {
            Arg::Value(word) if r.pattern.is_none() => {
                r.pattern = Some(text(word)?);
                continue;
            }
            Arg::Value(word) => {
                r.given.push("[path]...".to_owned());
                r.paths.push(text(word)?);
                continue;
            }
            Arg::Short(letter) => format!("-{letter}"),
            Arg::Long(name) => format!("--{name}"),
        };
        if let Some(text) = r.option(&name, &mut parser)? {
            return Ok(Asked::Text(text));
        }
        r.given.push(full(&name).to_owned());
    }
    r.done().map(|o| Asked::Search(Box::new(o)))
}

/// @param e: what is wrong with a word of the command line. @returns how fd says it.
fn fault(e: lexopt::Error) -> String {
    match e {
        lexopt::Error::UnexpectedValue { option, value } => {
            format!("unexpected value '{}' for '{}' found; no more were expected", value.to_string_lossy(), full(&option))
        }
        e => e.to_string(),
    }
}

/// @param word: one of the command line. @returns it as text.
fn text(word: OsString) -> Result<String, String> {
    word.string().map_err(|e| e.to_string())
}

/// An option with the value it takes, as messages name it. @param name: the option.
fn full(name: &str) -> &str {
    match name {
        "--and" => "--and <pattern>",
        "-d" | "--max-depth" | "--maxdepth" => "--max-depth <depth>",
        "--min-depth" | "--mindepth" => "--min-depth <depth>",
        "--exact-depth" => "--exact-depth <depth>",
        "-E" | "--exclude" => "--exclude <glob>",
        "-t" | "--type" => "--type <filetype>",
        "-e" | "--extension" => "--extension <ext>",
        "-S" | "--size" => "--size <size>",
        "--changed-within" | "--change-newer-than" | "--newer" | "--changed-after" => "--changed-within <date|dur>",
        "--changed-before" | "--change-older-than" | "--older" => "--changed-before <date|dur>",
        "-o" | "--owner" => "--owner <user:group>",
        "--format" => "--format <fmt>",
        "-x" | "--exec" => "--exec <cmd>...",
        "-X" | "--exec-batch" => "--exec-batch <cmd>...",
        "--batch-size" => "--batch-size <size>",
        "--ignore-file" => "--ignore-file <path>",
        "--ignore-contain" => "--ignore-contain <name>",
        "-c" | "--color" => "--color <when>",
        "-j" | "--threads" => "--threads <num>",
        "--max-results" => "--max-results <count>",
        "-C" | "--base-directory" => "--base-directory <path>",
        "--path-separator" => "--path-separator <separator>",
        "--search-path" => "--search-path <search-path>",
        "--strip-cwd-prefix" => "--strip-cwd-prefix[=<when>]",
        "-g" => "--glob",
        "-F" | "--literal" => "--fixed-strings",
        "-l" => "--list-details",
        "-a" => "--absolute-path",
        "-0" => "--print0",
        "-q" | "--has-results" => "--quiet",
        "-H" => "--hidden",
        other => other,
    }
}

/// What is wrong where an option has no value. @param name: the option.
fn missing(name: &str) -> String {
    format!("a value is required for '{}' but none was supplied", full(name))
}

/// The value an option needs. @param parser: the command line. @param name: the option.
fn value(parser: &mut Parser, name: &str) -> Result<String, String> {
    if let Some(value) = parser.optional_value() {
        return text(value);
    }
    let mut rest = parser.raw_args().map_err(|e| e.to_string())?;
    let value = rest.next_if(|word| !word.to_str().is_some_and(|word| word.len() > 1 && word.starts_with('-')));
    value.map_or_else(|| Err(missing(name)), text)
}

/// The value of an option that may begin with `-`. @param parser: the command line. @param name: the option.
fn any_value(parser: &mut Parser, name: &str) -> Result<String, String> {
    parser.value().map_err(|_| missing(name)).and_then(text)
}

/// The number an option needs. @param parser: the command line. @param name: the option.
fn number(parser: &mut Parser, name: &str) -> Result<usize, String> {
    let value = value(parser, name)?;
    value.parse().map_err(|e| format!("invalid value '{value}' for '{}': {e}", full(name)))
}

/// The command after `-x` or `-X`: every word up to a `;`. @param parser: the command line. @param name: the option.
fn command(parser: &mut Parser, name: &str) -> Result<Vec<String>, String> {
    if let Some(word) = parser.optional_value() {
        return Ok(vec![text(word)?]);
    }
    let mut rest = parser.raw_args().map_err(|e| e.to_string())?;
    let mut words = Vec::new();
    while let Some(word) = rest.next_if(|word| word != ";") {
        words.push(text(word)?);
    }
    rest.next();
    if words.is_empty() { Err(missing(name)) } else { Ok(words) }
}

impl Reading {
    /// Reads one option. @param name: the option. @param parser: what follows it. @returns the text it asks for instead of a search.
    fn option(&mut self, name: &str, parser: &mut Parser) -> Result<Option<String>, String> {
        let o = &mut self.o;
        match name {
            "-h" | "--help" => return Ok(Some(include_str!("usage.txt").to_owned())),
            "-V" | "--version" => return Ok(Some(format!("fd (lajush) {}\n", env!("CARGO_PKG_VERSION")))),
            "-H" | "--hidden" => self.hidden = Some(true),
            "--no-hidden" => self.hidden = Some(false),
            "-I" | "--no-ignore" => self.no_ignore = Some(true),
            "--ignore" => self.no_ignore = Some(false),
            "-u" | "--unrestricted" => self.unrestricted = true,
            "--no-ignore-vcs" => o.unheeded.vcs = true,
            "--ignore-vcs" => o.unheeded.vcs = false,
            "--no-ignore-parent" => o.unheeded.parent = true,
            "--ignore-parent" => o.unheeded.parent = false,
            "--no-global-ignore-file" => o.unheeded.global = true,
            "--no-require-git" => o.no_require_git = true,
            "--require-git" => o.no_require_git = false,
            "-s" | "--case-sensitive" => (o.case_sensitive, o.ignore_case) = (true, false),
            "-i" | "--ignore-case" => (o.case_sensitive, o.ignore_case) = (false, true),
            "-g" | "--glob" => self.glob = true,
            "--regex" => self.glob = false,
            "-F" | "--fixed-strings" | "--literal" => self.fixed = true,
            "--exact" => self.exact = true,
            "--and" => o.patterns.push(any_value(parser, name)?),
            "-a" | "--absolute-path" => o.absolute = true,
            "--relative-path" => o.absolute = false,
            "-l" | "--list-details" => self.list = true,
            "-L" | "--follow" | "--dereference" => o.follow = true,
            "--no-follow" => o.follow = false,
            "-p" | "--full-path" => o.full_path = true,
            "-0" | "--print0" => o.print0 = true,
            "-d" | "--max-depth" | "--maxdepth" => self.depth = Some(number(parser, name)?),
            "--min-depth" | "--mindepth" => o.min_depth = Some(number(parser, name)?),
            "--exact-depth" => self.exact_depth = Some(number(parser, name)?),
            "-E" | "--exclude" => o.excludes.push(value(parser, name)?),
            "--prune" => o.prune = true,
            "-t" | "--type" => o.types.get_or_insert_default().add(&value(parser, name)?)?,
            "-e" | "--extension" => o.extensions.push(value(parser, name)?),
            "-S" | "--size" => o.sizes.push(any_value(parser, name)?.parse()?),
            "--changed-within" | "--change-newer-than" | "--newer" | "--changed-after" => o.changed_within = Some(value(parser, name)?),
            "--changed-before" | "--change-older-than" | "--older" => o.changed_before = Some(value(parser, name)?),
            #[cfg(unix)]
            "-o" | "--owner" => o.owner = Some(value(parser, name)?.parse()?),
            "--format" => o.format = Some(any_value(parser, name)?),
            "-x" | "--exec" => self.each.push(command(parser, name)?),
            "-X" | "--exec-batch" => self.all.push(command(parser, name)?),
            "--batch-size" => self.batch_size = Some(number(parser, name)?),
            "--ignore-file" => o.ignore_files.push(value(parser, name)?),
            "--ignore-contain" => o.ignore_contain.push(value(parser, name)?),
            "-c" | "--color" => match value(parser, name)?.as_str() {
                "auto" | "always" | "never" => {}
                other => return Err(format!("invalid value '{other}' for '--color <when>'\n  [possible values: auto, always, never]")),
            },
            "-j" | "--threads" => {
                let threads = number(parser, name)?;
                if threads == 0 {
                    return Err("invalid value '0' for '--threads <num>': number would be zero for non-zero type".to_owned());
                }
                o.threads = Some(threads);
            }
            "--max-buffer-time" => {
                number(parser, name)?;
            }
            "--max-results" => (self.most, self.one) = (Some(number(parser, name)?), false),
            "-1" => (self.most, self.one) = (None, true),
            "-q" | "--quiet" | "--has-results" => o.quiet = true,
            "--show-errors" => o.show_errors = true,
            "-C" | "--base-directory" => o.base = Some(value(parser, name)?),
            "--path-separator" => o.separator = Some(value(parser, name)?),
            "--search-path" => self.search_paths.push(value(parser, name)?),
            "--strip-cwd-prefix" => {
                self.strip = Some(match parser.optional_value().map(text).transpose()?.as_deref() {
                    None | Some("always") => Strip::Always,
                    Some("auto") => Strip::Auto,
                    Some("never") => Strip::Never,
                    Some(other) => {
                        let values = "[possible values: auto, always, never]";
                        return Err(format!("invalid value '{other}' for '--strip-cwd-prefix[=<when>]'\n  {values}"));
                    }
                });
            }
            "--one-file-system" | "--mount" | "--xdev" => o.one_file_system = true,
            _ => return Err(format!("unexpected argument '{name}' found")),
        }
        Ok(None)
    }

    /// What the whole command line says, once each option has been read.
    fn done(self) -> Result<Options, String> {
        let mut o = self.o;
        let runners = ["--exec <cmd>...", "--exec-batch <cmd>...", "--list-details"];
        let runner = match (self.each.is_empty(), self.all.is_empty()) {
            (false, _) => runners[0],
            (_, false) => runners[1],
            _ => runners[2],
        };
        let runs = !self.each.is_empty() || !self.all.is_empty() || self.list;
        let clashes = [
            (self.glob && self.fixed, "--glob", "--fixed-strings"),
            (self.glob && self.exact, "--exact", "--glob"),
            (self.fixed && self.exact, "--exact", "--fixed-strings"),
            (self.list && o.absolute, "--list-details", "--absolute-path"),
            (self.list && o.print0, "--print0", "--list-details"),
            (self.list && o.format.is_some(), "--format <fmt>", "--list-details"),
            (self.list && !self.each.is_empty(), "--exec <cmd>...", "--list-details"),
            (self.list && !self.all.is_empty(), "--exec-batch <cmd>...", "--list-details"),
            (!self.each.is_empty() && !self.all.is_empty(), "--exec-batch <cmd>...", "--exec <cmd>..."),
            (runs && self.most.is_some(), "--max-results <count>", runner),
            (runs && self.one, "-1", runner),
            (runs && o.quiet, "--quiet", runner),
            (o.quiet && self.most.is_some(), "--quiet", "--max-results <count>"),
            (self.exact_depth.is_some() && self.depth.is_some(), "--exact-depth <depth>", "--max-depth <depth>"),
            (self.exact_depth.is_some() && o.min_depth.is_some(), "--exact-depth <depth>", "--min-depth <depth>"),
            (o.prune && !o.sizes.is_empty(), "--prune", "--size <size>"),
            (o.prune && self.exact_depth.is_some(), "--prune", "--exact-depth <depth>"),
            (!self.paths.is_empty() && !self.search_paths.is_empty(), "--search-path <search-path>", "[path]..."),
            (self.strip.is_some() && !self.paths.is_empty(), "--strip-cwd-prefix[=<when>]", "[path]..."),
            (self.strip.is_some() && !self.search_paths.is_empty(), "--strip-cwd-prefix[=<when>]", "--search-path <search-path>"),
        ];
        if let Some((_, a, b)) = clashes.into_iter().find(|(clash, ..)| *clash) {
            let first = self.given.iter().find(|name| [a, b].contains(&name.as_str()));
            let (a, b) = if first.is_some_and(|first| first == b) { (b, a) } else { (a, b) };
            let any_runner = b == runner && ["-1", "--quiet", "--max-results <count>"].contains(&a);
            let others = runners.into_iter().filter(|other| any_runner && *other != b);
            let all: Vec<_> = std::iter::once(b).chain(others).collect();
            let with = if any_runner { format!(":\n  {}", all.join("\n  ")) } else { format!(" '{b}'") };
            return Err(format!("the argument '{a}' cannot be used with{with}"));
        }
        if self.batch_size.is_some() && self.all.is_empty() {
            return Err("the following required arguments were not provided:\n  --exec-batch <cmd>...".to_owned());
        }
        o.kind = match (self.glob, self.exact, self.fixed) {
            (true, ..) => Kind::Glob,
            (_, true, _) => Kind::Exact,
            (.., true) => Kind::Fixed,
            _ => Kind::Regex,
        };
        o.hidden = self.hidden.unwrap_or(self.unrestricted);
        o.unheeded.all = self.no_ignore.unwrap_or(self.unrestricted);
        o.patterns.extend(self.pattern);
        o.paths = if self.paths.is_empty() { self.search_paths } else { self.paths };
        o.max_depth = self.depth.or(self.exact_depth);
        o.min_depth = o.min_depth.or(self.exact_depth);
        o.max_results = self.most.filter(|&most| most > 0).or_else(|| self.one.then_some(1));
        o.strip = self.strip.unwrap_or_default();
        o.batch = self.each.is_empty() && runs;
        o.batch_size = self.batch_size.unwrap_or(0);
        let list = self.list.then(|| ["ls", "-l", "-h", "-d", "--color=never"].map(str::to_owned).to_vec());
        o.commands = templates(&[self.each, self.all, Vec::from_iter(list)].concat(), o.batch)?;
        Ok(o)
    }
}

#[cfg(test)]
mod tests {
    use super::{Asked, Options, Template, parse};

    /// @param words: a command line. @returns what it asks for.
    fn asked(words: &[&str]) -> Result<Options, String> {
        match parse(words.iter().map(|&word| word.to_owned()).collect())? {
            Asked::Search(o) => Ok(*o),
            Asked::Text(text) => Err(text),
        }
    }

    #[test]
    fn options_take_values_attached_or_apart() {
        let o = asked(&["-d1", "-e", "md", "x", "d1"]).unwrap();
        assert_eq!((o.max_depth, o.extensions), (Some(1), vec!["md".to_owned()]));
        assert_eq!((o.patterns, o.paths), (vec!["x".to_owned()], vec!["d1".to_owned()]));
        assert!(asked(&["-e", "-H"]).is_err());
    }

    #[test]
    fn a_command_goes_on_to_a_semicolon() {
        let o = asked(&["-x", "ls", "-la", "--", "{}", ";", "-HI", "pat", "-x", "b"]).unwrap();
        // @param words: those of a command.
        let words = |words: &[&str]| words.iter().map(|word| Template::new(word)).collect::<Vec<_>>();
        assert_eq!(o.commands, [words(&["ls", "-la", "--", "{}"]), words(&["b", "{}"])]);
        assert_eq!((o.hidden, o.unheeded.all, o.patterns), (true, true, vec!["pat".to_owned()]));
    }

    #[test]
    fn of_two_opposite_options_the_last_counts() {
        let o = asked(&["-H", "--no-hidden", "-I", "-s", "-i", "-1", "--max-results", "3", "--", "-HI"]).unwrap();
        assert_eq!((o.hidden, o.unheeded.all, o.ignore_case, o.max_results), (false, true, true, Some(3)));
        assert_eq!(o.patterns, ["-HI"]);
        assert!(asked(&["-u", "--no-hidden"]).is_ok_and(|o| !o.hidden && o.unheeded.all));
        assert_eq!(
            asked(&["-q", "-x", "ls"]).unwrap_err(),
            "the argument '--quiet' cannot be used with:\n  --exec <cmd>...\n  --exec-batch <cmd>...\n  --list-details"
        );
        assert_eq!(asked(&["-F", "x", "-g"]).unwrap_err(), "the argument '--fixed-strings' cannot be used with '--glob'");
    }
}
