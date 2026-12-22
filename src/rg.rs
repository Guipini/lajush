//! `rg`: searches files for a pattern as ripgrep does: Rust regex syntax,
//! recursive by default, files named by `.gitignore` (in a git work tree),
//! `.ignore` and `.rgignore` and hidden files left out, files holding a NUL
//! byte skipped, names shown with `/`. With no path it searches standard
//! input when that is a pipe or a file, else the current folder. Files are
//! searched in path order (ripgrep's own order varies from run to run).
//!
//! Options: `-e`, `-f`, `-i`, `-s`, `-S`, `-F`, `-w`, `-x`, `-v`, `-c`, `-l`,
//! `--files-without-match`, `-o`, `-n`, `-N`, `-H`, `-I`, `-q`, `-m N`,
//! `-A`/`-B`/`-C N`, `-g GLOB`, `--iglob`, `-t TYPE`, `-T TYPE`, `--hidden`,
//! `--no-ignore`, `-u`, `-L`, `--files`, `--type-list`; `-j`, `--color`,
//! `--heading`, `--no-heading` and `--sort` are accepted and change nothing.

use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::{OpenFile, OpenFiles};
use regex_automata::{Input, meta};
use regex_syntax::hir::{Hir, Look};

use crate::builtin_io::{BROKEN_PIPE_STATUS, os_error_text};
use crate::fnmatch::fnmatch;
use crate::stop::Watched;

/// The `rg` builtin.
pub struct Rg {
    args: Vec<CommandArg>,
}

impl ParseArgs for Rg {
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - search files for a pattern, as ripgrep does\n"),
            _ => String::new(),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

/// File types for `-t`/`-T`, as ripgrep names them.
const TYPES: &[(&str, &[&str])] = &[
    ("ada", &["*.adb", "*.ads"]),
    ("agda", &["*.agda", "*.lagda"]),
    ("aidl", &["*.aidl"]),
    ("alire", &["alire.toml"]),
    ("amake", &["*.bp", "*.mk"]),
    ("asciidoc", &["*.adoc", "*.asc", "*.asciidoc"]),
    ("asm", &["*.S", "*.asm", "*.s"]),
    ("asp", &["*.ascx", "*.ascx.cs", "*.ascx.vb", "*.asp", "*.aspx", "*.aspx.cs", "*.aspx.vb"]),
    ("ats", &["*.ats", "*.dats", "*.hats", "*.sats"]),
    ("avro", &["*.avdl", "*.avpr", "*.avsc"]),
    ("awk", &["*.awk"]),
    ("bat", &["*.bat"]),
    ("batch", &["*.bat"]),
    ("bazel", &["*.BUILD", "*.bazel", "*.bazelrc", "*.bzl", "BUILD", "MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"]),
    ("bitbake", &["*.bb", "*.bbappend", "*.bbclass", "*.conf", "*.inc"]),
    ("brotli", &["*.br"]),
    ("buildstream", &["*.bst"]),
    ("bzip2", &["*.bz2", "*.tbz2"]),
    ("c", &["*.[chH]", "*.[chH].in", "*.cats"]),
    ("cabal", &["*.cabal"]),
    ("candid", &["*.did"]),
    ("carp", &["*.carp"]),
    ("cbor", &["*.cbor"]),
    ("ceylon", &["*.ceylon"]),
    ("clojure", &["*.clj", "*.cljc", "*.cljs", "*.cljx"]),
    ("cmake", &["*.cmake", "CMakeLists.txt"]),
    ("cmd", &["*.bat", "*.cmd"]),
    ("cml", &["*.cml"]),
    ("coffeescript", &["*.coffee"]),
    ("config", &["*.cfg", "*.conf", "*.config", "*.ini"]),
    ("coq", &["*.v"]),
    (
        "cpp",
        &["*.[ChH]", "*.[ChH].in", "*.[ch]pp", "*.[ch]pp.in", "*.[ch]xx", "*.[ch]xx.in", "*.cc", "*.cc.in", "*.hh", "*.hh.in", "*.inl"],
    ),
    ("creole", &["*.creole"]),
    ("crystal", &["*.cr", "*.ecr", "Projectfile", "shard.yml"]),
    ("cs", &["*.cs"]),
    ("csharp", &["*.cs"]),
    ("cshtml", &["*.cshtml"]),
    ("csproj", &["*.csproj"]),
    ("css", &["*.css", "*.scss"]),
    ("csv", &["*.csv"]),
    ("cuda", &["*.cu", "*.cuh"]),
    ("cython", &["*.pxd", "*.pxi", "*.pyx"]),
    ("d", &["*.d"]),
    ("dart", &["*.dart"]),
    ("devicetree", &["*.dts", "*.dtsi"]),
    ("dhall", &["*.dhall"]),
    ("diff", &["*.diff", "*.patch"]),
    ("dita", &["*.dita", "*.ditamap", "*.ditaval"]),
    ("docker", &["*Dockerfile*"]),
    ("dockercompose", &["docker-compose.*.yml", "docker-compose.yml"]),
    ("dts", &["*.dts", "*.dtsi"]),
    ("dvc", &["*.dvc", "Dvcfile"]),
    ("ebuild", &["*.ebuild", "*.eclass"]),
    ("edn", &["*.edn"]),
    ("elisp", &["*.el"]),
    ("elixir", &["*.eex", "*.ex", "*.exs", "*.heex", "*.leex", "*.livemd"]),
    ("elm", &["*.elm"]),
    ("erb", &["*.erb"]),
    ("erlang", &["*.erl", "*.hrl"]),
    ("fennel", &["*.fnl"]),
    ("fidl", &["*.fidl"]),
    ("fish", &["*.fish"]),
    ("flatbuffers", &["*.fbs"]),
    ("fortran", &["*.F", "*.F77", "*.F90", "*.F95", "*.f", "*.f77", "*.f90", "*.f95", "*.pfo"]),
    ("fsharp", &["*.fs", "*.fsi", "*.fsx"]),
    ("fut", &["*.fut"]),
    ("gap", &["*.g", "*.gap", "*.gd", "*.gi", "*.tst"]),
    ("gn", &["*.gn", "*.gni"]),
    ("go", &["*.go"]),
    ("gprbuild", &["*.gpr"]),
    ("gradle", &["*.gradle", "*.gradle.kts", "gradle-wrapper.*", "gradle.properties", "gradlew", "gradlew.bat"]),
    ("graphql", &["*.graphql", "*.graphqls"]),
    ("groovy", &["*.gradle", "*.groovy"]),
    ("gzip", &["*.gz", "*.tgz"]),
    ("h", &["*.h", "*.hh", "*.hpp"]),
    ("haml", &["*.haml"]),
    ("hare", &["*.ha"]),
    ("haskell", &["*.c2hs", "*.cpphs", "*.hs", "*.hsc", "*.lhs"]),
    ("hbs", &["*.hbs"]),
    ("hs", &["*.hs", "*.lhs"]),
    ("html", &["*.ejs", "*.htm", "*.html"]),
    ("hy", &["*.hy"]),
    ("idris", &["*.idr", "*.lidr"]),
    ("janet", &["*.janet"]),
    ("java", &["*.java", "*.jsp", "*.jspx", "*.properties"]),
    ("jinja", &["*.j2", "*.jinja", "*.jinja2"]),
    ("jl", &["*.jl"]),
    ("js", &["*.cjs", "*.js", "*.jsx", "*.mjs", "*.vue"]),
    ("json", &["*.json", "*.sarif", "composer.lock"]),
    ("jsonl", &["*.jsonl"]),
    ("julia", &["*.jl"]),
    ("jupyter", &["*.ipynb", "*.jpynb"]),
    ("k", &["*.k"]),
    ("kotlin", &["*.kt", "*.kts"]),
    ("lean", &["*.lean"]),
    ("less", &["*.less"]),
    (
        "license",
        &[
            "*[.-]LICEN[CS]E*",
            "AGPL-*[0-9]*",
            "APACHE-*[0-9]*",
            "BSD-*[0-9]*",
            "CC-BY-*",
            "COPYING",
            "COPYING[.-]*",
            "COPYRIGHT",
            "COPYRIGHT[.-]*",
            "EULA",
            "EULA[.-]*",
            "GFDL-*[0-9]*",
            "GNU-*[0-9]*",
            "GPL-*[0-9]*",
            "LGPL-*[0-9]*",
            "LICEN[CS]E",
            "LICEN[CS]E[.-]*",
            "MIT-*[0-9]*",
            "MPL-*[0-9]*",
            "NOTICE",
            "NOTICE[.-]*",
            "OFL-*[0-9]*",
            "PATENTS",
            "PATENTS[.-]*",
            "UNLICEN[CS]E",
            "UNLICEN[CS]E[.-]*",
            "agpl[.-]*",
            "gpl[.-]*",
            "lgpl[.-]*",
            "licen[cs]e",
            "licen[cs]e.*",
        ],
    ),
    ("lilypond", &["*.ily", "*.ly"]),
    ("lisp", &["*.el", "*.jl", "*.lisp", "*.lsp", "*.sc", "*.scm"]),
    ("lock", &["*.lock", "package-lock.json"]),
    ("log", &["*.log"]),
    ("lua", &["*.lua"]),
    ("lz4", &["*.lz4"]),
    ("lzma", &["*.lzma"]),
    ("m4", &["*.ac", "*.m4"]),
    (
        "make",
        &[
            "*.mak",
            "*.mk",
            "[Gg][Nn][Uu]makefile",
            "[Gg][Nn][Uu]makefile.am",
            "[Gg][Nn][Uu]makefile.in",
            "[Mm]akefile",
            "[Mm]akefile.am",
            "[Mm]akefile.in",
        ],
    ),
    ("mako", &["*.mako", "*.mao"]),
    ("man", &["*.[0-9][cEFMmpSx]", "*.[0-9lnpx]"]),
    ("markdown", &["*.markdown", "*.md", "*.mdown", "*.mdwn", "*.mdx", "*.mkd", "*.mkdn"]),
    ("matlab", &["*.m"]),
    ("md", &["*.markdown", "*.md", "*.mdown", "*.mdwn", "*.mdx", "*.mkd", "*.mkdn"]),
    ("meson", &["meson.build", "meson.options", "meson_options.txt"]),
    ("minified", &["*.min.css", "*.min.html", "*.min.js"]),
    ("mint", &["*.mint"]),
    ("mk", &["mkfile"]),
    ("ml", &["*.ml"]),
    ("motoko", &["*.mo"]),
    ("msbuild", &["*.csproj", "*.fsproj", "*.proj", "*.props", "*.sln", "*.targets", "*.vcxproj"]),
    ("nim", &["*.nim", "*.nimble", "*.nimf", "*.nims"]),
    ("nix", &["*.nix"]),
    ("objc", &["*.h", "*.m"]),
    ("objcpp", &["*.h", "*.mm"]),
    ("ocaml", &["*.ml", "*.mli", "*.mll", "*.mly"]),
    ("org", &["*.org", "*.org_archive"]),
    ("pants", &["BUILD"]),
    ("pascal", &["*.dpr", "*.inc", "*.lpr", "*.pas", "*.pp"]),
    ("pdf", &["*.pdf"]),
    ("perl", &["*.PL", "*.perl", "*.pl", "*.plh", "*.plx", "*.pm", "*.t"]),
    ("php", &["*.php", "*.php3", "*.php4", "*.php5", "*.php7", "*.php8", "*.pht", "*.phtml"]),
    ("po", &["*.po"]),
    ("pod", &["*.pod"]),
    ("postscript", &["*.eps", "*.ps"]),
    ("prolog", &["*.P", "*.pl", "*.pro", "*.prolog"]),
    ("protobuf", &["*.proto"]),
    ("ps", &["*.cdxml", "*.ps1", "*.ps1xml", "*.psd1", "*.psm1"]),
    ("puppet", &["*.epp", "*.erb", "*.pp", "*.rb"]),
    ("purs", &["*.purs"]),
    ("py", &["*.py", "*.pyi"]),
    ("python", &["*.py", "*.pyi"]),
    ("qmake", &["*.prf", "*.pri", "*.pro"]),
    ("qml", &["*.qml"]),
    ("r", &["*.R", "*.Rmd", "*.Rnw", "*.r"]),
    ("racket", &["*.rkt"]),
    ("raku", &["*.p6", "*.pl6", "*.pm6", "*.raku", "*.rakudoc", "*.rakumod", "*.rakutest"]),
    ("rdoc", &["*.rdoc"]),
    ("readme", &["*README", "README*"]),
    ("reasonml", &["*.re", "*.rei"]),
    ("red", &["*.r", "*.red", "*.reds"]),
    ("rescript", &["*.res", "*.resi"]),
    ("robot", &["*.robot"]),
    ("rst", &["*.rst"]),
    ("ruby", &["*.gemspec", "*.rb", "*.rbw", ".irbrc", "Gemfile", "Rakefile", "config.ru"]),
    ("rust", &["*.rs"]),
    ("sass", &["*.sass", "*.scss"]),
    ("scala", &["*.sbt", "*.scala"]),
    (
        "sh",
        &[
            "*.bash",
            "*.bashrc",
            "*.csh",
            "*.cshrc",
            "*.ksh",
            "*.kshrc",
            "*.sh",
            "*.tcsh",
            "*.zsh",
            ".bash_login",
            ".bash_logout",
            ".bash_profile",
            ".bashrc",
            ".cshrc",
            ".kshrc",
            ".login",
            ".logout",
            ".profile",
            ".tcshrc",
            ".zlogin",
            ".zlogout",
            ".zprofile",
            ".zshenv",
            ".zshrc",
            "bash_login",
            "bash_logout",
            "bash_profile",
            "bashrc",
            "profile",
            "zlogin",
            "zlogout",
            "zprofile",
            "zshenv",
            "zshrc",
        ],
    ),
    ("slim", &["*.skim", "*.slim", "*.slime"]),
    ("smarty", &["*.tpl"]),
    ("sml", &["*.sig", "*.sml"]),
    ("solidity", &["*.sol"]),
    ("soy", &["*.soy"]),
    ("spark", &["*.spark"]),
    ("spec", &["*.spec"]),
    ("sql", &["*.psql", "*.sql"]),
    ("stylus", &["*.styl"]),
    ("sv", &["*.h", "*.sv", "*.svh", "*.v", "*.vg"]),
    ("svg", &["*.svg"]),
    ("swift", &["*.swift"]),
    ("swig", &["*.def", "*.i"]),
    (
        "systemd",
        &[
            "*.automount",
            "*.conf",
            "*.device",
            "*.link",
            "*.mount",
            "*.path",
            "*.scope",
            "*.service",
            "*.slice",
            "*.socket",
            "*.swap",
            "*.target",
            "*.timer",
        ],
    ),
    ("taskpaper", &["*.taskpaper"]),
    ("tcl", &["*.tcl"]),
    ("tex", &["*.bib", "*.cls", "*.dtx", "*.ins", "*.ltx", "*.sty", "*.tex"]),
    ("texinfo", &["*.texi"]),
    ("textile", &["*.textile"]),
    (
        "tf",
        &[
            "*.auto.tfvars",
            "*.auto.tfvars.json",
            "*.terraform.lock.hcl",
            "*.terraformrc",
            "*.tf",
            "*.tf.json",
            "*.tfrc",
            "terraform.rc",
            "terraform.tfvars",
            "terraform.tfvars.json",
        ],
    ),
    ("thrift", &["*.thrift"]),
    ("toml", &["*.toml", "Cargo.lock"]),
    ("ts", &["*.cts", "*.mts", "*.ts", "*.tsx"]),
    ("twig", &["*.twig"]),
    ("txt", &["*.txt"]),
    ("typescript", &["*.cts", "*.mts", "*.ts", "*.tsx"]),
    ("typoscript", &["*.ts", "*.typoscript"]),
    ("usd", &["*.usd", "*.usda", "*.usdc"]),
    ("v", &["*.v", "*.vsh"]),
    ("vala", &["*.vala"]),
    ("vb", &["*.vb"]),
    ("vcl", &["*.vcl"]),
    ("verilog", &["*.sv", "*.svh", "*.v", "*.vh"]),
    ("vhdl", &["*.vhd", "*.vhdl"]),
    ("vim", &["*.vim", ".gvimrc", ".vimrc", "_gvimrc", "_vimrc", "gvimrc", "vimrc"]),
    ("vimscript", &["*.vim", ".gvimrc", ".vimrc", "_gvimrc", "_vimrc", "gvimrc", "vimrc"]),
    ("webidl", &["*.idl", "*.webidl", "*.widl"]),
    ("wiki", &["*.mediawiki", "*.wiki"]),
    ("xml", &["*.dtd", "*.rng", "*.sch", "*.xhtml", "*.xjb", "*.xml", "*.xml.dist", "*.xsd", "*.xsl", "*.xslt"]),
    ("xz", &["*.txz", "*.xz"]),
    ("yacc", &["*.y"]),
    ("yaml", &["*.yaml", "*.yml"]),
    ("yang", &["*.yang"]),
    ("z", &["*.Z"]),
    ("zig", &["*.zig"]),
    ("zsh", &["*.zsh", ".zlogin", ".zlogout", ".zprofile", ".zshenv", ".zshrc", "zlogin", "zlogout", "zprofile", "zshenv", "zshrc"]),
    ("zstd", &["*.zst", "*.zstd"]),
];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Lines,
    Count,
    FilesWith,
    FilesWithout,
    Quiet,
    ListFiles,
}

#[derive(Debug)]
struct Options {
    patterns: Vec<String>,
    pattern_files: Vec<String>,
    case: Case,
    fixed: bool,
    word: bool,
    line: bool,
    invert: bool,
    mode: Mode,
    only_matching: bool,
    line_number: Option<bool>,
    with_filename: Option<bool>,
    max_count: Option<u64>,
    before: usize,
    after: usize,
    globs: Vec<(String, bool)>,
    types: Vec<(String, bool)>,
    hidden: bool,
    no_ignore: bool,
    text: bool,
    quiet: bool,
    action: Option<Action>,
    max_depth: Option<usize>,
    paths: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Action {
    Version,
    Help,
    TypeList,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Case {
    Sensitive,
    Insensitive,
    Smart,
}

/// @param code: one number of an ansi256 or RGB colour. @returns whether it fits in a byte, decimal or `0x` hex.
fn color_byte(code: &str) -> bool {
    match code.strip_prefix("0x") {
        Some(hex) => u8::from_str_radix(hex, 16).is_ok(),
        None => code.parse::<u8>().is_ok(),
    }
}

/// @param color: colour of a `--colors` spec. @returns ripgrep's reason to refuse it, if any.
fn color_error(color: &str) -> Option<String> {
    if matches!(color.to_lowercase().as_str(), "black" | "blue" | "green" | "red" | "cyan" | "magenta" | "yellow" | "white") {
        return None;
    }
    let codes: Vec<&str> = color.split(',').collect();
    if (codes.len() == 1 || codes.len() == 3) && codes.iter().copied().all(color_byte) {
        return None;
    }
    if codes.len() > 1 {
        return Some(format!("unrecognized RGB color triple, should be '[0-255],[0-255],[0-255]' (or a hex triple), but is '{color}'"));
    }
    if color.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return Some(format!("unrecognized ansi256 color number, should be '[0-255]' (or a hex number), but is '{color}'"));
    }
    Some(format!("unrecognized color name '{color}'. Choose from: black, blue, green, red, cyan, magenta, yellow, white"))
}

/// @param spec: a `--colors` value. @returns ripgrep's reason to refuse it, if any.
fn color_spec_error(spec: &str) -> Option<String> {
    let parts: Vec<&str> = spec.split(':').collect();
    let format = || Some(format!("invalid color spec format: '{spec}'. Valid format is '(path|line|column|match):(fg|bg|style):(value)'."));
    let (output, kind, value) = match parts[..] {
        [output, kind] => (output, kind, None),
        [output, kind, value] => (output, kind, Some(value)),
        _ => return format(),
    };
    if !matches!(output.to_lowercase().as_str(), "path" | "line" | "column" | "match") {
        return Some(format!("unrecognized output type '{output}'. Choose from: path, line, column, match."));
    }
    match (kind.to_lowercase().as_str(), value) {
        ("none", _) => None,
        ("fg" | "bg" | "style", None) => format(),
        ("fg" | "bg", Some(color)) => color_error(color),
        ("style", Some(style)) => match style.to_lowercase().as_str() {
            "bold" | "nobold" | "underline" | "nounderline" | "intense" | "nointense" => None,
            _ => Some(format!(
                "unrecognized style attribute '{style}'. Choose from: nobold, bold, nointense, intense, nounderline, underline."
            )),
        },
        _ => Some(format!("unrecognized spec type '{kind}'. Choose from: fg, bg, style, none.")),
    }
}

/// @param args: command-line arguments.
fn parse(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        patterns: Vec::new(),
        pattern_files: Vec::new(),
        case: Case::Sensitive,
        fixed: false,
        word: false,
        line: false,
        invert: false,
        mode: Mode::Lines,
        only_matching: false,
        line_number: None,
        with_filename: None,
        max_count: None,
        before: 0,
        after: 0,
        globs: Vec::new(),
        types: Vec::new(),
        hidden: false,
        no_ignore: false,
        text: false,
        quiet: false,
        action: None,
        max_depth: None,
        paths: Vec::new(),
    };
    let mut positional = Vec::new();
    let mut i = 0;
    let mut options_end = false;
    /// @param flag: flag name. @param v: value text.
    fn number(flag: &str, v: &str) -> Result<u64, String> {
        match v.parse::<u64>() {
            Ok(parsed) => Ok(parsed),
            Err(e) => Err(format!("error parsing flag {flag}: value is not a valid number: {e}")),
        }
    }
    while i < args.len() {
        let a = args[i].as_str();
        i += 1;
        if options_end || !a.starts_with('-') || a == "-" {
            positional.push(a.to_owned());
            continue;
        }
        if a == "--" {
            options_end = true;
            continue;
        }
        // (name, inline value) for long options and short ones.
        let (name, inline): (String, Option<String>) = if let Some(long) = a.strip_prefix("--") {
            match long.split_once('=') {
                Some((k, v)) => (format!("--{k}"), Some(v.to_owned())),
                None => (a.to_owned(), None),
            }
        } else {
            // Short flags may be bundled; a valued one takes the rest.
            let chars: Vec<char> = a[1..].chars().collect();
            let mut k = 0;
            let mut last = None;
            while k < chars.len() {
                let c = chars[k];
                k += 1;
                if "eftTgmABCjd".contains(c) {
                    let rest: String = chars[k..].iter().collect();
                    let value = match rest.strip_prefix('=') {
                        Some(v) => Some(v.to_owned()),
                        None => (!rest.is_empty()).then_some(rest),
                    };
                    last = Some((format!("-{c}"), value));
                    break;
                }
                flag(&mut o, c)?;
            }
            match last {
                Some(pair) => pair,
                None => continue,
            }
        };
        if name.starts_with("--") && inline.is_some() && name.len() == 3 && !"eftTgmABCjd".contains(&name[2..]) {
            return Err(format!(
                "invalid CLI arguments: unexpected argument for option '{name}': \"{}\"",
                inline.as_deref().unwrap_or_default()
            ));
        }
        if name.starts_with("--")
            && inline.is_some()
            && !(name.len() == 3 && "eftTgmABCjd".contains(&name[2..]))
            && !matches!(
                name.as_str(),
                "--regexp"
                    | "--file"
                    | "--type"
                    | "--type-not"
                    | "--glob"
                    | "--iglob"
                    | "--max-count"
                    | "--after-context"
                    | "--before-context"
                    | "--context"
                    | "--threads"
                    | "--color"
                    | "--colors"
                    | "--sort"
                    | "--sortr"
                    | "--max-depth"
                    | "--ignore-case"
                    | "--case-sensitive"
                    | "--smart-case"
                    | "--fixed-strings"
                    | "--word-regexp"
                    | "--line-regexp"
                    | "--invert-match"
                    | "--count"
                    | "--files-with-matches"
                    | "--files-without-match"
                    | "--quiet"
                    | "--files"
                    | "--only-matching"
                    | "--line-number"
                    | "--no-line-number"
                    | "--with-filename"
                    | "--no-filename"
                    | "--hidden"
                    | "--text"
                    | "--no-text"
                    | "--no-ignore"
                    | "--version"
                    | "--help"
                    | "--type-list"
                    | "--follow"
                    | "--heading"
                    | "--no-heading"
                    | "--no-messages"
                    | "--no-config"
                    | "--trim"
                    | "--no-hidden"
                    | "--no-follow"
                    | "--no-trim"
                    | "--no-invert-match"
                    | "--no-fixed-strings"
            )
        {
            return Err(format!("unrecognized flag {name}"));
        }
        if name.starts_with("--")
            && inline.is_some()
            && !(name.len() == 3 && "eftTgmABCjd".contains(&name[2..]))
            && !matches!(
                name.as_str(),
                "--regexp"
                    | "--file"
                    | "--type"
                    | "--type-not"
                    | "--glob"
                    | "--iglob"
                    | "--max-count"
                    | "--after-context"
                    | "--before-context"
                    | "--context"
                    | "--threads"
                    | "--color"
                    | "--colors"
                    | "--sort"
                    | "--sortr"
                    | "--max-depth"
            )
        {
            return Err(format!(
                "invalid CLI arguments: unexpected argument for option '{name}': \"{}\"",
                inline.as_deref().unwrap_or_default()
            ));
        }
        let mut value = || -> Result<String, String> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            let v = args.get(i).cloned().ok_or_else(|| {
                if matches!(name.as_str(), "-d" | "--max-depth" | "--color" | "--sort" | "--sortr" | "--colors") {
                    format!("missing value for flag {name}: missing argument for option '{name}'")
                } else {
                    format!("flag '{name}' requires a value")
                }
            })?;
            i += 1;
            Ok(v)
        };
        let name = if name.starts_with("--") && name.len() == 3 && !matches!(&name[2..], "V" | "h") {
            format!("-{}", &name[2..])
        } else {
            name.clone()
        };
        match name.as_str() {
            "-e" | "--regexp" => o.patterns.push(value()?),
            "-f" | "--file" => o.pattern_files.push(value()?),
            "-t" | "--type" => o.types.push((value()?, true)),
            "-T" | "--type-not" => o.types.push((value()?, false)),
            "-g" | "--glob" => {
                let glob = value()?;
                if !glob.is_empty() {
                    o.globs.push((glob, false));
                }
            }
            "--iglob" => {
                let glob = value()?;
                if !glob.is_empty() {
                    o.globs.push((glob, true));
                }
            }
            "-m" | "--max-count" => o.max_count = Some(number(&name, &value()?)?),
            "-A" | "--after-context" => o.after = number(&name, &value()?)? as usize,
            "-B" | "--before-context" => o.before = number(&name, &value()?)? as usize,
            "-C" | "--context" => {
                let n = number(&name, &value()?)? as usize;
                (o.before, o.after) = (n, n);
            }
            "-j" | "--threads" => {
                let _ = number(&name, &value()?)?;
            }
            "--color" => {
                let choice = value()?;
                if !matches!(choice.as_str(), "never" | "auto" | "always" | "ansi") {
                    return Err(format!("error parsing flag --color: choice '{choice}' is unrecognized"));
                }
            }
            "--sort" | "--sortr" => {
                let choice = value()?;
                if !matches!(choice.as_str(), "none" | "path" | "modified" | "accessed" | "created") {
                    return Err(format!("error parsing flag {name}: choice '{choice}' is unrecognized"));
                }
            }
            "--colors" => {
                let spec = value()?;
                if let Some(why) = color_spec_error(&spec) {
                    return Err(format!("error parsing flag --colors: {why}"));
                }
            }
            "--no-hidden" => o.hidden = false,
            "--no-follow" | "--no-trim" => {}
            "--no-invert-match" => o.invert = false,
            "--no-fixed-strings" => o.fixed = false,
            "--ignore-case" => o.case = Case::Insensitive,
            "--case-sensitive" => o.case = Case::Sensitive,
            "--smart-case" => o.case = Case::Smart,
            "--fixed-strings" => o.fixed = true,
            "--word-regexp" => o.word = true,
            "--line-regexp" => o.line = true,
            "--invert-match" => o.invert = true,
            "--count" => {
                o.mode = Mode::Count;
                if o.action == Some(Action::TypeList) {
                    o.action = None;
                }
            }
            "--files-with-matches" => {
                o.mode = Mode::FilesWith;
                if o.action == Some(Action::TypeList) {
                    o.action = None;
                }
            }
            "--files-without-match" => {
                o.mode = Mode::FilesWithout;
                if o.action == Some(Action::TypeList) {
                    o.action = None;
                }
            }
            "--quiet" => {
                o.quiet = true;
                if o.mode == Mode::Lines {
                    o.mode = Mode::Quiet;
                }
            }
            "--files" => {
                o.mode = Mode::ListFiles;
                if o.action == Some(Action::TypeList) {
                    o.action = None;
                }
            }
            "--only-matching" => o.only_matching = true,
            "--line-number" => o.line_number = Some(true),
            "--no-line-number" => o.line_number = Some(false),
            "--with-filename" => o.with_filename = Some(true),
            "--no-filename" => o.with_filename = Some(false),
            "--hidden" => o.hidden = true,
            "--text" => {
                if let Some(v) = inline {
                    return Err(format!("invalid CLI arguments: unexpected argument for option '--text': \"{v}\""));
                }
                o.text = true;
            }
            "--no-text" => {
                if let Some(v) = inline {
                    return Err(format!("invalid CLI arguments: unexpected argument for option '--no-text': \"{v}\""));
                }
                o.text = false;
            }
            "--no-ignore" => o.no_ignore = true,
            "--version" => o.action = Some(Action::Version),
            "--help" => o.action = Some(Action::Help),
            "--type-list" => {
                if !matches!(o.action, Some(Action::Version | Action::Help)) {
                    o.action = Some(Action::TypeList);
                }
            }
            "-d" | "--max-depth" => {
                let v = value()?;
                o.max_depth = Some(match v.parse::<usize>() {
                    Ok(depth) => depth,
                    Err(e) => return Err(format!("error parsing flag {name}: value is not a valid number: {e}")),
                });
            }
            "--follow" | "--heading" | "--no-heading" | "--no-messages" | "--no-config" | "--trim" => {}
            _ if name.len() == 2 && name.starts_with('-') => flag(&mut o, name.chars().nth(1).unwrap_or(' '))?,
            _ => return Err(format!("unrecognized flag {name}")),
        }
    }
    let searching = !matches!(o.mode, Mode::ListFiles) && o.action.is_none();
    if searching && o.patterns.is_empty() && o.pattern_files.is_empty() {
        if positional.is_empty() {
            return Err("ripgrep requires at least one pattern to execute a search".to_owned());
        }
        o.patterns.push(positional.remove(0));
    }
    o.paths = positional;
    Ok(o)
}

/// @param o: options being built. @param c: flag letter.
fn flag(o: &mut Options, c: char) -> Result<(), String> {
    match c {
        'i' => o.case = Case::Insensitive,
        's' => o.case = Case::Sensitive,
        'S' => o.case = Case::Smart,
        'F' => o.fixed = true,
        'w' => o.word = true,
        'x' => o.line = true,
        'v' => o.invert = true,
        'c' => {
            o.mode = Mode::Count;
            if o.action == Some(Action::TypeList) {
                o.action = None;
            }
        }
        'l' => {
            o.mode = Mode::FilesWith;
            if o.action == Some(Action::TypeList) {
                o.action = None;
            }
        }
        'q' => {
            o.quiet = true;
            if o.mode == Mode::Lines {
                o.mode = Mode::Quiet;
            }
        }
        'o' => o.only_matching = true,
        'n' => o.line_number = Some(true),
        'N' => o.line_number = Some(false),
        'H' => o.with_filename = Some(true),
        'I' => o.with_filename = Some(false),
        '.' => o.hidden = true,
        'u' => {
            if o.no_ignore {
                o.hidden = true;
            }
            o.no_ignore = true;
        }
        'L' | 'p' => {}
        'a' => o.text = true,
        'V' => o.action = Some(Action::Version),
        'h' => o.action = Some(Action::Help),
        _ => return Err(format!("unrecognized flag -{c}")),
    }
    Ok(())
}

/// The compiled patterns.
fn matcher(o: &Options, patterns: &[String]) -> Result<meta::Regex, String> {
    let insensitive = match o.case {
        Case::Insensitive => true,
        Case::Sensitive => false,
        Case::Smart => !patterns.iter().any(|p| p.chars().any(char::is_uppercase)),
    };
    let mut branches = Vec::new();
    for p in patterns {
        let text = if o.fixed { regex_syntax::escape(p) } else { p.clone() };
        let hir = regex_syntax::ParserBuilder::new()
            .case_insensitive(insensitive)
            .utf8(false)
            .build()
            .parse(&text)
            .map_err(|e| format!("regex parse error:\n{e}"))?;
        branches.push(hir);
    }
    let mut hir = Hir::alternation(branches);
    if o.line {
        hir = Hir::concat(vec![Hir::look(Look::Start), hir, Hir::look(Look::End)]);
    } else if o.word {
        hir = Hir::concat(vec![Hir::look(Look::WordStartHalfUnicode), hir, Hir::look(Look::WordEndHalfUnicode)]);
    }
    meta::Regex::builder().build_from_hir(&hir).map_err(|e| e.to_string())
}

/// Ignore rules from one folder's `.gitignore`/`.ignore`/`.rgignore`.
pub(crate) struct Rules {
    /// The folder they came from, relative to the search root ("" for it).
    base: String,
    /// (pattern, negated, folders only, anchored).
    rules: Vec<(Vec<char>, bool, bool, bool)>,
}

/// Reads `.gitignore` (in a git work tree), `.ignore` and the tool's own file
/// (`own`: `.rgignore`, `.fdignore`) in `dir`.
pub(crate) fn read_rules(dir: &Path, base: &str, git: bool, own: &str) -> Option<Rules> {
    let mut rules = Vec::new();
    let names = if git { vec![".gitignore", ".ignore", own] } else { vec![".ignore", own] };
    for name in names {
        let Ok(text) = std::fs::read_to_string(dir.join(name)) else { continue };
        for line in text.lines() {
            let line = line.trim_end_matches('\r').trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, line) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let (dir_only, line) = match line.strip_suffix('/') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let anchored = line.contains('/');
            let line = line.trim_start_matches('/');
            rules.push((line.chars().collect(), negated, dir_only, anchored));
        }
    }
    (!rules.is_empty()).then(|| Rules { base: base.to_owned(), rules })
}

/// Whether the rules in force leave out `rel` (relative to the root).
pub(crate) fn ignored(stack: &[Rules], rel: &str, name: &str, is_dir: bool) -> bool {
    let mut verdict = false;
    for rules in stack {
        let below = rel.strip_prefix(rules.base.as_str()).and_then(|r| r.strip_prefix('/'));
        let inner = if rules.base.is_empty() { rel } else { below.unwrap_or(rel) };
        let inner: Vec<char> = inner.chars().collect();
        let name: Vec<char> = name.chars().collect();
        for (pattern, negated, dir_only, anchored) in &rules.rules {
            if *dir_only && !is_dir {
                continue;
            }
            let hit = if *anchored { glob(pattern, &inner) } else { glob(pattern, &name) };
            if hit {
                verdict = !negated;
            }
        }
    }
    verdict
}

/// A gitignore-style glob: `*` and `?` stop at `/`, `**` does not.
fn glob(pattern: &[char], name: &[char]) -> bool {
    let text: String = pattern.iter().collect();
    if text.contains("**") || !text.contains('/') {
        return fnmatch(pattern, name, false);
    }
    // Match segment by segment so `*` does not cross a `/`.
    let ps: Vec<&str> = text.split('/').collect();
    let name: String = name.iter().collect();
    let ns: Vec<&str> = name.split('/').collect();
    ps.len() == ns.len() && ps.iter().zip(&ns).all(|(p, n)| fnmatch(&p.chars().collect::<Vec<_>>(), &n.chars().collect::<Vec<_>>(), false))
}

/// Whether `-g` and `-t` let `rel` (a file) be searched.
fn selected(o: &Options, rel: &str, name: &str) -> bool {
    let name_chars: Vec<char> = name.chars().collect();
    let rel_chars: Vec<char> = rel.chars().collect();
    let pattern_hits = |g: &str, fold: bool| {
        let p: Vec<char> = g.chars().collect();
        if g.contains('/') { fnmatch(&p, &rel_chars, fold) } else { fnmatch(&p, &name_chars, fold) }
    };
    let includes: Vec<&(String, bool)> = o.globs.iter().filter(|(g, _)| !g.starts_with('!')).collect();
    if !includes.is_empty() && !includes.iter().any(|(g, fold)| pattern_hits(g, *fold)) {
        return false;
    }
    if o.globs.iter().filter_map(|(g, fold)| g.strip_prefix('!').map(|g| (g, fold))).any(|(g, fold)| pattern_hits(g, *fold)) {
        return false;
    }
    let globs_of = |t: &str| TYPES.iter().find(|(n, _)| *n == t).map_or(&[][..], |(_, g)| *g);
    let wanted: Vec<&str> = o.types.iter().filter(|(_, yes)| *yes).map(|(t, _)| t.as_str()).collect();
    if !wanted.is_empty() && !wanted.iter().any(|t| globs_of(t).iter().any(|g| pattern_hits(g, false))) {
        return false;
    }
    !o.types.iter().filter(|(_, yes)| !*yes).any(|(t, _)| globs_of(t).iter().any(|g| pattern_hits(g, false)))
}

/// Whether `dir` or a folder above it holds `.git`.
pub(crate) fn in_git_tree(dir: &Path) -> bool {
    dir.ancestors().any(|d| d.join(".git").exists())
}

/// @param o: options. @param dir: folder. @param shown: shown name. @param rel: relative path.
/// @param stack: ignore rules. @param git: in git tree. @param out: files found.
fn walk(o: &Options, dir: &Path, shown: &str, rel: &str, stack: &mut Vec<Rules>, git: bool, out: &mut Vec<(PathBuf, String, bool)>) {
    let depth = if rel.is_empty() { 0 } else { rel.matches('/').count() + 1 };
    let pushed = if o.no_ignore {
        false
    } else if let Some(rules) = read_rules(dir, rel, git, ".rgignore") {
        stack.push(rules);
        true
    } else {
        false
    };
    let mut entries: Vec<(String, PathBuf, bool)> = match std::fs::read_dir(dir) {
        Ok(read) => read
            .filter_map(Result::ok)
            .map(|e| {
                let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
                (e.file_name().to_string_lossy().into_owned(), e.path(), is_dir)
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path, is_dir) in entries {
        crate::stop::check();
        if name == ".git" || (!o.hidden && name.starts_with('.')) {
            continue;
        }
        let child_rel = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        if ignored(stack, &child_rel, &name, is_dir) {
            continue;
        }
        let child_shown = if shown.is_empty() { name.clone() } else { format!("{}/{name}", shown.trim_end_matches('/')) };
        if is_dir {
            if o.max_depth.is_none() || depth + 1 < o.max_depth.unwrap_or(usize::MAX) {
                walk(o, &path, &child_shown, &child_rel, stack, git, out);
            }
        } else if selected(o, &child_rel, &name) && depth < o.max_depth.unwrap_or(usize::MAX) {
            out.push((path, child_shown, false));
        }
    }
    if pushed {
        stack.pop();
    }
}

/// Prints the results for one input; returns whether it matched.
struct Printer<'a, W: Write> {
    o: &'a Options,
    re: &'a meta::Regex,
    out: W,
    with_filename: bool,
    line_number: bool,
    /// Something was printed with context on, so the next distant group
    /// gets a `--` line first.
    printed_group: bool,
}

impl<W: Write> Printer<'_, W> {
    fn prefix(&mut self, name: &str, no: usize, sep: u8) -> io::Result<()> {
        if self.with_filename {
            self.out.write_all(name.as_bytes())?;
            self.out.write_all(&[sep])?;
        }
        if self.line_number {
            write!(self.out, "{no}")?;
            self.out.write_all(&[sep])?;
        }
        Ok(())
    }

    /// @param name: shown name. @param data: input bytes. @param explicit: named on the command line or stdin.
    fn search(&mut self, name: &str, data: &[u8], explicit: bool) -> io::Result<bool> {
        let o = self.o;
        let mut lines: Vec<(usize, usize)> = Vec::new();
        let mut start = 0;
        for (i, &b) in data.iter().enumerate() {
            if b == b'\n' {
                lines.push((start, i));
                start = i + 1;
            }
        }
        if start < data.len() {
            lines.push((start, data.len()));
        }
        let hit = |&(s, e): &(usize, usize)| self.re.is_match(Input::new(&data[s..e])) != o.invert;
        let selected: Vec<usize> = if o.max_count == Some(0) {
            Vec::new()
        } else {
            let mut found = Vec::new();
            for (i, l) in lines.iter().enumerate() {
                if hit(l) {
                    found.push(i);
                    if o.max_count.is_some_and(|m| found.len() as u64 >= m) {
                        break;
                    }
                }
            }
            found
        };
        let mut selected = selected;
        let matched = !selected.is_empty() || (o.max_count == Some(0) && o.mode == Mode::FilesWithout);
        let mut nul = None;
        if !o.text {
            for (index, byte) in data.iter().enumerate() {
                if *byte == 0 {
                    nul = Some(index);
                    break;
                }
            }
        }
        let mut binary_note: Option<String> = None;
        if let Some(at) = nul {
            let mut cutoff = lines.len();
            for (index, span) in lines.iter().enumerate() {
                if at <= span.1 {
                    cutoff = index;
                    break;
                }
            }
            if !explicit {
                match o.mode {
                    Mode::FilesWithout => return Ok(o.max_count == Some(0)),
                    Mode::Count => return Ok(false),
                    Mode::FilesWith | Mode::Quiet => {
                        if at < 65536 {
                            return Ok(false);
                        }
                        let mut early = false;
                        for &i in &selected {
                            if lines[i].1 < 65536 {
                                early = true;
                            }
                        }
                        if !early {
                            return Ok(false);
                        }
                    }
                    Mode::Lines if at < 65536 => return Ok(false),
                    Mode::Lines => {
                        while let Some(last) = selected.last() {
                            if lines[*last].1 < 65536 {
                                break;
                            }
                            selected.pop();
                        }
                        if selected.is_empty() {
                            return Ok(false);
                        }
                        if matched && (selected.len() as u64) < o.max_count.unwrap_or(u64::MAX) {
                            binary_note =
                                Some(format!("WARNING: stopped searching binary file after match (found \"\\0\" byte around offset {at})"));
                        }
                    }
                    _ => {}
                }
            } else if o.mode == Mode::Lines && matched && (at < 65536 || selected.contains(&cutoff)) {
                if at < 65536 {
                    selected.clear();
                } else {
                    while let Some(last) = selected.last() {
                        if *last < cutoff {
                            break;
                        }
                        selected.pop();
                    }
                }
                binary_note = Some(format!("binary file matches (found \"\\0\" byte around offset {at})"));
            }
        }
        match o.mode {
            Mode::Quiet | Mode::ListFiles => {}
            Mode::FilesWith => {
                if matched && !o.quiet {
                    writeln!(self.out, "{name}")?;
                }
            }
            Mode::FilesWithout => {
                if !matched && !o.quiet {
                    writeln!(self.out, "{name}")?;
                }
            }
            Mode::Count => {
                if matched && !o.quiet {
                    if self.with_filename {
                        write!(self.out, "{name}:")?;
                    }
                    writeln!(self.out, "{}", selected.len())?;
                }
            }
            Mode::Lines => {
                let context = o.before > 0 || o.after > 0;
                let mut next_unprinted = 0usize;
                let mut last_printed: Option<usize> = None;
                for (k, &i) in selected.iter().enumerate() {
                    let from = i.saturating_sub(o.before).max(next_unprinted);
                    if context && self.printed_group && last_printed.is_none_or(|l| from > l + 1) {
                        self.out.write_all(b"--\n")?;
                    }
                    for (c, &l) in lines.iter().enumerate().take(i).skip(from) {
                        self.line(name, data, l, c, b'-')?;
                    }
                    if o.only_matching && !o.invert {
                        let (s, e) = lines[i];
                        let hay = &data[s..e];
                        let mut at = 0;
                        while at <= hay.len() {
                            let Some(m) = self.re.search(&Input::new(hay).range(at..)) else { break };
                            if m.end() > m.start() {
                                self.prefix(name, i + 1, b':')?;
                                self.out.write_all(&hay[m.start()..m.end()])?;
                                self.out.write_all(b"\n")?;
                            }
                            at = if m.end() > m.start() { m.end() } else { m.end() + 1 };
                        }
                    } else {
                        self.line(name, data, lines[i], i, b':')?;
                    }
                    let mut end = i + 1;
                    let limit = selected.get(k + 1).copied().unwrap_or(lines.len());
                    while end < lines.len() && end <= i + o.after && end < limit {
                        self.line(name, data, lines[end], end, b'-')?;
                        end += 1;
                    }
                    next_unprinted = end;
                    last_printed = Some(end - 1);
                    if context {
                        self.printed_group = true;
                    }
                }
                if let Some(note) = binary_note {
                    if self.with_filename {
                        write!(self.out, "{name}: ")?;
                    }
                    writeln!(self.out, "{note}")?;
                }
            }
        }
        Ok(matched)
    }

    fn line(&mut self, name: &str, data: &[u8], (s, e): (usize, usize), i: usize, sep: u8) -> io::Result<()> {
        self.prefix(name, i + 1, sep)?;
        self.out.write_all(&data[s..e])?;
        self.out.write_all(b"\n")
    }
}

fn error_text(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => format!("{} (os error {code})", os_error_text(e)),
        None => os_error_text(e),
    }
}

impl<SE: ShellExtensions> Builtin<SE> for Rg {
    type Error = brush_core::Error;

    /// Runs `rg`.
    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let args = crate::builtin_io::arg_texts(&self.args);
        match parse(&args) {
            Ok(o) => Ok(ExecutionResult::new(run(&context, o))),
            Err(message) => match crate::system::program(&context) {
                Some(program) => crate::system::run(context, program, self.args).await,
                None => {
                    let _ = writeln!(context.stderr(), "rg: {message}");
                    Ok(ExecutionResult::new(2))
                }
            },
        }
    }
}

const HELP: &str = "Usage: rg [OPTIONS] PATTERN [PATH...]\n\
       rg [OPTIONS] --files [PATH...]\n\
\n\
Options:\n\
  -e, --regexp PATTERN      pattern to search for (repeatable)\n\
  -f, --file FILE           read patterns from FILE\n\
  -i, --ignore-case         case-insensitive search\n\
  -S, --smart-case          case-insensitive unless PATTERN has capitals\n\
  -F, --fixed-strings       PATTERN is a literal string\n\
  -w, --word-regexp         only match whole words\n\
  -x, --line-regexp         only match whole lines\n\
  -v, --invert-match        select non-matching lines\n\
  -c, --count               print only a count of matching lines\n\
  -l, --files-with-matches  print only names of files with matches\n\
      --files-without-match print only names of files without matches\n\
  -o, --only-matching       print only the matching parts\n\
  -n, --line-number         print line numbers\n\
  -N, --no-line-number      do not print line numbers\n\
  -H, --with-filename       print file names\n\
  -I, --no-filename         do not print file names\n\
  -q, --quiet               suppress output; status says if matched\n\
  -m, --max-count NUM       stop after NUM matching lines per file\n\
  -A, --after-context NUM   print NUM lines after each match\n\
  -B, --before-context NUM  print NUM lines before each match\n\
  -C, --context NUM         print NUM lines around each match\n\
  -g, --glob GLOB           only search files matching GLOB\n\
  -t, --type TYPE           only search files of TYPE\n\
      --hidden              search hidden files and directories\n\
      --no-ignore           do not respect ignore files\n\
  -a, --text                search binary files as text\n\
  -d, --max-depth NUM       descend at most NUM levels\n\
      --files               list files that would be searched\n\
      --type-list           list file types\n\
  -V, --version             display version information and exit\n\
  -h, --help                display this help text and exit\n";

/// Searches as `o` says; returns the status.
/// @param context: execution context; @param o: the options and operands.
fn run<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, o: Options) -> u8 {
    let complain = |message: &str| {
        let _ = writeln!(context.stderr(), "rg: {message}");
    };
    match o.action {
        Some(Action::Version) => {
            let _ = writeln!(context.stdout(), "rg (lajush) {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        Some(Action::Help) => {
            let _ = write!(context.stdout(), "{HELP}");
            return 0;
        }
        Some(Action::TypeList) | None => {}
    }
    for (t, _) in &o.types {
        if !TYPES.iter().any(|(n, _)| n == t) {
            complain(&format!("unrecognized file type: {t}"));
            return 2;
        }
    }
    if o.action == Some(Action::TypeList) {
        let mut out = context.stdout();
        for (name, globs) in TYPES {
            let _ = writeln!(out, "{name}: {}", globs.join(", "));
        }
        return 0;
    }
    let mut patterns = o.patterns.clone();
    for file in &o.pattern_files {
        match std::fs::read_to_string(context.shell.absolute_path(file)) {
            Ok(text) => patterns.extend(text.lines().map(String::from)),
            Err(e) => {
                complain(&format!("{file}: {}", error_text(&e)));
                return 2;
            }
        }
    }
    let re = if o.mode == Mode::ListFiles {
        None
    } else {
        match matcher(&o, &patterns) {
            Ok(re) => Some(re),
            Err(message) => {
                complain(&message);
                return 2;
            }
        }
    };
    // What to search: (path, shown name), or standard input.
    let stdin_readable = matches!(context.try_fd(OpenFiles::STDIN_FD), Some(OpenFile::PipeReader(_)))
        || matches!(context.try_fd(OpenFiles::STDIN_FD), Some(OpenFile::File(f)) if f.metadata().is_ok_and(|m| m.is_file()));
    let use_stdin = o.paths.is_empty() && stdin_readable && o.mode != Mode::ListFiles;
    let mut errored = false;
    let mut files: Vec<(PathBuf, String, bool)> = Vec::new();
    let mut walked = false;
    if !use_stdin {
        let roots: Vec<String> = if o.paths.is_empty() { vec![String::new()] } else { o.paths.clone() };
        for root in &roots {
            let path = context.shell.absolute_path(if root.is_empty() { "." } else { root });
            if root == "-" {
                files.push((PathBuf::from("-"), "<stdin>".to_owned(), true));
                continue;
            }
            match std::fs::metadata(&path) {
                Ok(m) if m.is_dir() => {
                    walked = true;
                    let git = in_git_tree(&path);
                    let mut stack = Vec::new();
                    walk(&o, &path, root, "", &mut stack, git, &mut files);
                }
                Ok(_) => files.push((path, root.clone(), true)),
                Err(e) => {
                    complain(&format!("{root}: {}", error_text(&e)));
                    errored = true;
                }
            }
        }
    }
    let mut out = BufWriter::with_capacity(64 * 1024, context.stdout());
    if o.mode == Mode::ListFiles {
        if o.quiet {
            return if errored { 2 } else { u8::from(files.is_empty()) };
        }
        for (_, shown, _) in &files {
            if let Err(e) = writeln!(out, "{shown}") {
                return failed(&e);
            }
        }
        return match out.flush() {
            Err(e) => failed(&e),
            Ok(()) if errored => 2,
            Ok(()) => u8::from(files.is_empty()),
        };
    }
    let Some(re) = re else { return 2 };
    let with_filename = o.with_filename.unwrap_or(walked || files.len() > 1);
    let mut printer = Printer { o: &o, re: &re, out, with_filename, line_number: o.line_number.unwrap_or(false), printed_group: false };
    let (mut matched, mut succeeded) = (false, false);
    if use_stdin {
        let mut data = Vec::new();
        if let Err(e) = Watched(context.stdin()).read_to_end(&mut data) {
            complain(&format!("<stdin>: {}", error_text(&e)));
            return 2;
        }
        match printer.search("<stdin>", &data, true) {
            Ok(m) => {
                matched |= m;
                succeeded |= if o.mode == Mode::FilesWithout { !m } else { m };
            }
            Err(e) => return failed(&e),
        }
    }
    for (path, shown, explicit) in &files {
        let data = if shown == "<stdin>" && path.as_os_str() == "-" {
            let mut data = Vec::new();
            match Watched(context.stdin()).read_to_end(&mut data) {
                Ok(_) => data,
                Err(e) => {
                    complain(&format!("<stdin>: {}", error_text(&e)));
                    errored = true;
                    continue;
                }
            }
        } else {
            match crate::stop::read(path) {
                Ok(d) => d,
                Err(e) => {
                    complain(&format!("{shown}: {}", error_text(&e)));
                    errored = true;
                    continue;
                }
            }
        };
        match printer.search(shown, &data, *explicit) {
            Ok(m) => {
                matched |= m;
                succeeded |= if o.mode == Mode::FilesWithout { !m } else { m };
            }
            Err(e) => return failed(&e),
        }
        if matched && o.mode == Mode::Quiet {
            break;
        }
    }
    if let Err(e) = printer.out.flush() {
        return failed(&e);
    }
    if o.quiet && o.mode != Mode::ListFiles {
        return if matched {
            0
        } else if errored {
            2
        } else {
            1
        };
    }
    if errored {
        2
    } else if succeeded {
        0
    } else {
        1
    }
}

/// The status for a failed write: a closed pipe ends quietly.
fn failed(e: &io::Error) -> u8 {
    if e.kind() == io::ErrorKind::BrokenPipe { BROKEN_PIPE_STATUS } else { 2 }
}

#[cfg(test)]
mod tests {
    use super::{glob, parse};

    #[test]
    fn options_bundle_and_take_values() {
        let args = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let o = parse(&args(&["-in", "-m1", "two", "a.txt"])).unwrap();
        assert_eq!((o.patterns, o.paths), (vec!["two".to_owned()], vec!["a.txt".to_owned()]));
        assert_eq!((o.max_count, o.line_number), (Some(1), Some(true)));
        let o = parse(&args(&["-e", "a", "-e", "b", "-g", "*.txt"])).unwrap();
        assert_eq!((o.patterns.len(), o.globs.len(), o.paths.len()), (2, 1, 0));
        assert!(parse(&args(&[])).is_err());
        assert_eq!(parse(&args(&["--version"])).unwrap().action, Some(super::Action::Version));
        assert_eq!(parse(&args(&["-hV"])).unwrap().action, Some(super::Action::Version));
        assert_eq!(parse(&args(&["-Vh"])).unwrap().action, Some(super::Action::Help));
        assert_eq!(parse(&args(&["--help", "--version"])).unwrap().action, Some(super::Action::Version));
        assert!(parse(&args(&["--version=x"])).is_err());
        assert!(parse(&args(&["--version", "--bogus"])).is_err());
        assert_eq!(parse(&args(&["--max-depth", "2", "x"])).unwrap().max_depth, Some(2));
        assert_eq!(parse(&args(&["--max-depth=1", "x"])).unwrap().max_depth, Some(1));
        assert_eq!(parse(&args(&["-d", "1", "x"])).unwrap().max_depth, Some(1));
        assert_eq!(parse(&args(&["-d0", "x"])).unwrap().max_depth, Some(0));
        assert!(parse(&args(&["--max-depth", "abc", "x"])).is_err());
        assert_eq!(parse(&args(&["-d=1", "x"])).unwrap().max_depth, Some(1));
        assert_eq!(parse(&args(&["--type-list", "--version"])).unwrap().action, Some(super::Action::Version));
        assert_eq!(parse(&args(&["-e", "--type-list", "f"])).unwrap().patterns, vec!["--type-list".to_owned()]);
        assert!(parse(&args(&["--hidden=x", "-V"])).is_err());
        assert!(parse(&args(&["-a", "x"])).unwrap().text);
        assert!(parse(&args(&["--text", "x"])).unwrap().text);
        assert!(!parse(&args(&["-a", "--no-text", "x"])).unwrap().text);
        assert_eq!(parse(&args(&["-e=", "f"])).unwrap().patterns, vec![String::new()]);
        assert!(parse(&args(&["-d=", "hello", "tree"])).is_err());
        assert_eq!(parse(&args(&["--help", "--type-list"])).unwrap().action, Some(super::Action::Help));
        assert_eq!(parse(&args(&["--type-list", "--files"])).unwrap().action, None);
        assert!(parse(&args(&["--bogus=x", "hello"])).is_err());
        assert!(parse(&args(&["--text=false", "x"])).is_err());
    }

    #[test]
    fn gitignore_globs_keep_stars_inside_a_folder() {
        let c = |s: &str| s.chars().collect::<Vec<_>>();
        assert!(glob(&c("*.log"), &c("x.log")));
        assert!(glob(&c("build/*.o"), &c("build/a.o")));
        assert!(!glob(&c("build/*.o"), &c("build/sub/a.o")));
    }
}
