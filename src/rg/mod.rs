//! `rg`: ripgrep's search, on ripgrep's own libraries (MIT, see `docs/licenses/ripgrep.txt`), with its options, its rules for the files left out and
//! its words. Unlike ripgrep it names files with `/` on Windows too, and always writes results in path order.

mod desk;
mod flags;
mod perl;
mod search;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use brush_core::ExecutionResult;
use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::commands::{CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::{OpenFile, OpenFiles};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::types::{Types, TypesBuilder};
use ignore::{DirEntry, Error, WalkBuilder};

use self::flags::{Asked, By, Input, Mode, Options, Source, Type};
use crate::builtin_io::{device, regular_file};
use crate::stop::Watched;
use crate::walk::{Plan, Root, Want, error_text};

/// The `rg` builtin.
pub struct Rg {
    args: Vec<CommandArg>,
}

impl ParseArgs for Rg {
    /// @param name: the command. @param content_type: what is asked for. @param _options: how.
    fn content(name: &str, content_type: ContentType, _options: &ContentOptions) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortDescription => format!("{name} - search files for a pattern, as ripgrep does\n"),
            _ => String::new(),
        })
    }

    /// @param invocation: the command line.
    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self { args: invocation.into_args() })
    }
}

impl<SE: ShellExtensions> Builtin<SE> for Rg {
    type Error = brush_core::Error;

    /// Runs `rg`.
    /// @param context: the running command.
    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Self::Error> {
        let args = crate::builtin_io::arg_texts(&self.args);
        let status = match flags::parse(&args, || config(&context)) {
            Ok(Asked::Text(text)) => {
                let _ = context.stdout().write_all(text.as_bytes());
                Ok(0)
            }
            Ok(Asked::Search(o)) if o.pre.is_some() => {
                Err(Wrong::Unknown("lajush does not run a program for each file (--pre)".to_owned()))
            }
            Ok(Asked::Search(o)) => run(&context, *o),
            Err(message) => Err(Wrong::Unknown(message)),
        };
        let message = match status {
            Ok(status) => return Ok(ExecutionResult::new(status)),
            Err(Wrong::Unknown(message)) => match crate::system::program(&context) {
                Some(program) => return crate::system::run(context, program, self.args).await,
                None => message,
            },
            Err(Wrong::Said(message)) => message,
        };
        writeln!(context.stderr(), "rg: {message}")?;
        Ok(ExecutionResult::new(2))
    }
}

/// Why a command line cannot be done.
enum Wrong {
    /// For a reason that ripgrep has too.
    Said(String),
    /// Because lajush does not know it; the system's program may.
    Unknown(String),
}

impl From<String> for Wrong {
    /// @param message: the reason.
    fn from(message: String) -> Self {
        Self::Said(message)
    }
}

/// The options of the file `RIPGREP_CONFIG_PATH` names, one on each line. @param context: the running command.
fn config<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>) -> Vec<String> {
    let mut exported = context.shell.env().iter_exported();
    let Some((_, path)) = exported.find(|(name, _)| *name == "RIPGREP_CONFIG_PATH") else { return Vec::new() };
    let path = path.value().to_cow_str(context.shell).into_owned();
    if path.is_empty() {
        return Vec::new();
    }
    match std::fs::read(context.shell.absolute_path(&path)) {
        Ok(text) => {
            let text = String::from_utf8_lossy(&text).into_owned();
            text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).map(str::to_owned).collect()
        }
        Err(e) => {
            let _ = writeln!(context.stderr(), "rg: failed to read the file specified in RIPGREP_CONFIG_PATH: {path}: {}", error_text(&e));
            Vec::new()
        }
    }
}

/// Something to search.
enum Item {
    /// An open file: standard input, or one of the shell's descriptors.
    Open(String, Mutex<Option<OpenFile>>),
    /// A file the command line names.
    Named(String, PathBuf),
    /// One below a folder, by the number of that.
    Below(usize, PathBuf),
}

/// What a command line comes to: what to search, and what to say.
#[derive(Default)]
struct Found {
    roots: Vec<Root>,
    items: Vec<Item>,
    /// Whether nothing named what to search, and whether it is one file.
    unnamed: bool,
    single: bool,
    errored: bool,
}

/// What a command reads and where it stands.
struct Place<'a, 'b, SE: ShellExtensions> {
    context: &'a ExecutionContext<'b, SE>,
    /// Whether standard input was read already, for the patterns or the paths.
    consumed: bool,
}

impl<SE: ShellExtensions> Place<'_, '_, SE> {
    /// Reads what an option names. @param name: a file, or `-`. @param option: that option.
    fn read(&mut self, name: &str, option: &str) -> Result<Vec<u8>, String> {
        if name != "-" {
            return crate::stop::read(&self.context.shell.absolute_path(name)).map_err(|e| format!("{name}: {}", error_text(&e)));
        }
        if std::mem::replace(&mut self.consumed, true) {
            return Err(format!("error reading {option} from stdin: stdin has already been consumed"));
        }
        let mut bytes = Vec::new();
        Watched(self.context.stdin()).read_to_end(&mut bytes).map_err(|e| format!("<stdin>: {}", error_text(&e)))?;
        Ok(bytes)
    }

    /// Whether standard input is one that has something to say: a file or a pipe.
    fn has_input(&self) -> bool {
        self.context.try_fd(OpenFiles::STDIN_FD).is_some_and(|file| is_readable(&file))
    }
}

/// Whether standard input is to be searched where nothing is named: a file or a pipe is, as in ripgrep. A socket is only once it has something to say, for
/// Node gives one to every program it starts, and most never write to it or close it, so that ripgrep would wait for good. @param file: standard input.
fn is_readable(file: &OpenFile) -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::{AsFd, AsRawFd};
        use std::os::unix::fs::FileTypeExt;
        let file = match file {
            OpenFile::PipeReader(_) | OpenFile::Stream(_) => return true,
            OpenFile::File(file) => file.as_fd().try_clone_to_owned(),
            OpenFile::Stdin(file) => file.as_fd().try_clone_to_owned(),
            _ => return false,
        };
        let Ok(file) = file.map(std::fs::File::from) else { return false };
        let Ok(kind) = file.metadata().map(|data| data.file_type()) else { return false };
        let mut byte = 0u8;
        // SAFETY: the socket is open and there is room for the one byte asked for.
        let mut has_more = || unsafe { libc::recv(file.as_raw_fd(), (&raw mut byte).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) > 0 };
        kind.is_file() || kind.is_fifo() || (kind.is_socket() && has_more())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType};
        let file: &dyn AsRawHandle = match file {
            OpenFile::PipeReader(_) | OpenFile::Stream(_) => return true,
            OpenFile::File(file) => &**file,
            OpenFile::Stdin(file) => file,
            _ => return false,
        };
        // SAFETY: the handle is open for as long as `file` is borrowed.
        match unsafe { GetFileType(file.as_raw_handle()) } {
            FILE_TYPE_DISK => true,
            FILE_TYPE_PIPE => !is_node_pipe(file.as_raw_handle()) || crate::pipe_reader::available(file) > 0,
            _ => false,
        }
    }
}

/// Whether a pipe is one that Node's libuv makes for the programs it starts. @param pipe: the pipe.
#[cfg(windows)]
fn is_node_pipe(pipe: std::os::windows::io::RawHandle) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{FileNameInfo, GetFileInformationByHandleEx};
    let mut name = [0u32; 128];
    // SAFETY: the buffer is as large as said, and aligned for the length that comes first.
    if unsafe { GetFileInformationByHandleEx(pipe, FileNameInfo, name.as_mut_ptr().cast(), size_of_val(&name) as u32) } == 0 {
        return false;
    }
    let start: Vec<u16> = name[1..3].iter().flat_map(|two| [*two as u16, (*two >> 16) as u16]).collect();
    name[0] >= 8 && start == "\\uv\\".encode_utf16().collect::<Vec<_>>()
}

/// The patterns to search for, each once. @param o: what is asked for; the first path is the pattern where no option gives one. @param place: where.
fn patterns<SE: ShellExtensions>(o: &mut Options, place: &mut Place<'_, '_, SE>) -> Result<Vec<String>, String> {
    if o.patterns.is_empty() {
        let first = o.inputs.iter().position(|input| matches!(input, Input::Path(_)));
        return match first.map(|first| o.inputs.remove(first)) {
            Some(Input::Path(pattern)) => Ok(vec![pattern]),
            _ => Err("ripgrep requires at least one pattern to execute a search".to_owned()),
        };
    }
    let mut seen = std::collections::HashSet::new();
    let mut patterns = Vec::new();
    for source in std::mem::take(&mut o.patterns) {
        let more = match source {
            Source::Text(text) => vec![text],
            Source::File(name) => {
                let bytes = place.read(&name, "-f/--file")?;
                let shown = if name == "-" { "<stdin>" } else { &name };
                grep_cli::patterns_from_reader(&*bytes).map_err(|e| format!("{shown}:{e}"))?
            }
        };
        patterns.extend(more.into_iter().filter(|pattern| seen.insert(pattern.clone())));
    }
    Ok(patterns)
}

/// The paths to search, and whether any option gave some. @param o: what is asked for. @param place: where.
fn paths<SE: ShellExtensions>(o: &mut Options, place: &mut Place<'_, '_, SE>) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    let inputs = std::mem::take(&mut o.inputs);
    let only_lists = !inputs.is_empty() && !inputs.iter().any(|input| matches!(input, Input::Path(_)));
    for input in inputs {
        let (name, end, option) = match input {
            Input::Path(path) => {
                paths.push(path);
                continue;
            }
            Input::Lines(name) => (name, b'\n', "--in"),
            Input::Nul(name) => (name, 0, "--in0"),
        };
        let bytes = place.read(&name, option)?;
        if end == b'\n' && bytes.contains(&0) {
            return Err(format!("{option}={name}: file contains a NUL byte, did you intend to use --in0 instead of --in?"));
        }
        let bytes = bytes.strip_suffix(&[end]).unwrap_or(&bytes);
        let lines = bytes.split(|byte| *byte == end).map(|line| if end == 0 { line } else { line.strip_suffix(b"\r").unwrap_or(line) });
        paths.extend(lines.filter(|_| !bytes.is_empty()).map(|line| String::from_utf8_lossy(line).into_owned()));
    }
    if only_lists && paths.is_empty() {
        return Err("when --in or --in0 are used, ripgrep requires at least one path".to_owned());
    }
    if place.consumed && paths.iter().any(|path| path == "-") {
        return Err("error: attempted to read patterns or input file paths from stdin while also searching stdin".to_owned());
    }
    Ok(paths)
}

/// The file types, with the changes the command line makes to ripgrep's own. @param o: what is asked for.
fn types(o: &Options) -> Result<Types, String> {
    let mut types = TypesBuilder::new();
    types.add_defaults();
    for change in &o.types {
        match change {
            Type::Select(name) => types.select(name),
            Type::Negate(name) => types.negate(name),
            Type::Clear(name) => types.clear(name),
            Type::Add(definition) => {
                types.add_def(definition).map_err(|e| e.to_string())?;
                &mut types
            }
        };
    }
    types.build().map_err(|e| e.to_string())
}

/// What `-g` and `--iglob` choose. @param o: what is asked for. @param cwd: the shell's folder, which they are relative to.
fn globs(o: &Options, cwd: &Path) -> Result<Override, Error> {
    let mut globs = OverrideBuilder::new(cwd);
    globs.case_insensitive(o.globs_ignore_case)?;
    for glob in &o.globs {
        globs.add(glob)?;
    }
    globs.case_insensitive(true)?;
    for glob in &o.iglobs {
        globs.add(glob)?;
    }
    globs.build()
}

/// How to walk a folder. @param o: what is asked for. @param root: the folder. @param cwd: the shell's. @param filters: the file types, and what `-g` chooses.
fn walk(o: &Options, root: &Path, cwd: &Path, filters: &(Types, Override)) -> WalkBuilder {
    let mut walk = WalkBuilder::new(root);
    walk.max_depth(o.max_depth)
        .follow_links(o.follow)
        .max_filesize(o.max_filesize)
        .same_file_system(o.one_file_system)
        .overrides(filters.1.clone())
        .types(filters.0.clone())
        .hidden(!o.hidden)
        .parents(!o.unheeded.parent)
        .ignore(!o.unheeded.dot)
        .git_global(!o.unheeded.vcs && !o.unheeded.global)
        .git_ignore(!o.unheeded.vcs)
        .git_exclude(!o.unheeded.vcs && !o.unheeded.exclude)
        .require_git(!o.no_require_git)
        .ignore_case_insensitive(o.ignore_files_ignore_case)
        .current_dir(cwd);
    if !o.unheeded.dot {
        walk.add_custom_ignore_filename(".rgignore");
    }
    walk
}

/// Whether an entry is the file that standard output goes to, which is not searched. @param entry: the entry. @param output: that file.
fn is_output(entry: &DirEntry, output: &same_file::Handle) -> bool {
    #[cfg(unix)]
    if entry.ino() != Some(output.ino()) {
        return false;
    }
    same_file::Handle::from_path(entry.path()).is_ok_and(|file| file == *output)
}

/// Finds what to search. @param o: what is asked for. @param place: where. @param threads: how many may look. @param say: prints a message.
/// @param filters: the file types, and what `-g` chooses.
fn find<SE: ShellExtensions>(
    o: &mut Options,
    place: &mut Place<'_, '_, SE>,
    filters: &(Types, Override),
    threads: usize,
    say: impl Fn(&str),
) -> Result<Found, String> {
    let shell = &place.context.shell;
    let cwd = shell.working_dir().to_owned();
    let paths = paths(o, place)?;
    let mut found = Found { unnamed: paths.is_empty(), ..Found::default() };
    let mut paths: Vec<Option<String>> = paths.into_iter().map(Some).collect();
    if found.unnamed {
        let input = o.mode != Mode::Files && !place.consumed && place.has_input();
        paths.push(input.then(|| "-".to_owned()));
    }
    let output = regular_file(place.context.try_fd(OpenFiles::STDOUT_FD)).and_then(|file| same_file::Handle::from_file(file).ok());
    let mut extra = Vec::new();
    for name in o.ignore_files.iter().filter(|_| !o.unheeded.files) {
        extra.push(Root { shown: Some(name.clone()), path: shell.absolute_path(name) });
    }
    found.single = paths.len() == 1;
    for (number, shown) in paths.into_iter().enumerate() {
        let given = shown.as_deref().unwrap_or(".");
        if given == "-" {
            found.items.push(Item::Open("<stdin>".to_owned(), Mutex::new(place.context.try_fd(OpenFiles::STDIN_FD))));
            continue;
        }
        if let Some(file) = device(place.context, given) {
            found.items.push(Item::Open(given.to_owned(), Mutex::new(Some(file))));
            continue;
        }
        let root = Root { path: shell.absolute_path(given).components().collect(), shown };
        match std::fs::metadata(&root.path) {
            Ok(data) if data.is_dir() => {}
            Ok(_) => {
                found.items.push(Item::Named(root.shown.unwrap_or_default(), root.path));
                continue;
            }
            Err(e) => {
                found.errored = true;
                if !o.no_messages {
                    say(&format!("{}: {}", root.shown.as_deref().unwrap_or("./"), error_text(&e)));
                }
                continue;
            }
        }
        found.single = false;
        let mut walk = walk(o, &root.path, &cwd, filters);
        for file in &extra {
            if let Some(e) = walk.add_ignore(&file.path)
                && number == 0
                && !o.no_messages
                && !o.no_ignore_messages
            {
                say(&file.error(&e));
            }
        }
        // @param entry: one below the folder.
        let wanted = |entry: &DirEntry| {
            entry.file_type().is_some_and(|kind| kind.is_file()) && !output.as_ref().is_some_and(|output| is_output(entry, output))
        };
        let below = crate::walk::below(&root.path, &walk, Plan { threads, want: Want::All, prune: false }, wanted);
        for (minor, e) in &below.errors {
            found.errored |= !minor;
            if !o.no_messages && !(*minor && o.no_ignore_messages) {
                say(&root.error(e));
            }
        }
        let number = found.roots.len();
        found.items.extend(below.entries.into_iter().map(|entry| Item::Below(number, entry.into_path())));
        found.roots.push(root);
    }
    Ok(found)
}

impl Found {
    /// @param item: something to search. @returns how it is shown.
    fn shown(&self, item: &Item) -> PathBuf {
        match item {
            Item::Open(shown, _) | Item::Named(shown, _) => PathBuf::from(shown),
            Item::Below(root, path) => self.roots[*root].shown(path),
        }
    }

    /// Puts the items in the order `--sort` asks for; they are in that of their paths. @param by: what counts. @param backwards: whether the last comes first.
    fn sort(&mut self, by: By, backwards: bool) {
        if by == By::Path {
            if backwards {
                let mut items: Vec<_> = std::mem::take(&mut self.items).into_iter().map(|item| (self.shown(&item), item)).collect();
                items.sort_by(|(a, _), (b, _)| b.cmp(a));
                self.items = items.into_iter().map(|(_, item)| item).collect();
            }
            return;
        }
        // @param item: something to search. @returns when it was used so, or nothing where that is not known.
        let time = |item: &Item| -> Option<SystemTime> {
            let (Item::Named(_, path) | Item::Below(_, path)) = item else { return None };
            let data = path.metadata().ok()?;
            match by {
                By::Modified => data.modified(),
                By::Accessed => data.accessed(),
                _ => data.created(),
            }
            .ok()
        };
        let mut items: Vec<_> = std::mem::take(&mut self.items).into_iter().map(|item| (time(&item), item)).collect();
        items.sort_by(|(a, _), (b, _)| {
            let order = a.is_none().cmp(&b.is_none()).then(a.cmp(b));
            if backwards { order.reverse() } else { order }
        });
        self.items = items.into_iter().map(|(_, item)| item).collect();
    }
}

/// Does what a command line asks for. @param context: the running command. @param o: what it asks for. @returns the status, or what is wrong.
fn run<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, mut o: Options) -> Result<u8, Wrong> {
    // @param message: what is wrong.
    let say = |message: &str| {
        let _ = writeln!(context.stderr(), "rg: {message}");
    };
    if o.mode == Mode::Types {
        let mut text = String::new();
        for definition in types(&o)?.definitions() {
            text.push_str(&format!("{}: {}\n", definition.name(), definition.globs().join(", ")));
        }
        let _ = context.stdout().write_all(text.as_bytes());
        return Ok(u8::from(text.is_empty()));
    }
    let threads = o.threads.unwrap_or_else(crate::walk::threads);
    let mut place = Place { context, consumed: false };
    let patterns = if o.mode == Mode::Files { Vec::new() } else { patterns(&mut o, &mut place)? };
    let filters = (types(&o)?, globs(&o, context.shell.working_dir()).map_err(|e| e.to_string())?);
    if o.mode != Mode::Files && ((patterns.is_empty() && !o.invert) || o.max_count == Some(0)) {
        return Ok(1);
    }
    let finder = (o.mode != Mode::Files).then(|| search::Finder::new(&o, &patterns)).transpose().map_err(|message| {
        let unknown = message.contains(perl::UNKNOWN) && !place.consumed;
        if unknown { Wrong::Unknown(message) } else { Wrong::Said(message) }
    })?;
    let mut found = find(&mut o, &mut place, &filters, threads, say)?;
    if let Some((by, backwards)) = o.sort {
        found.sort(by, backwards);
    }
    let matched = match &finder {
        None => search::list(&o, &found, context.stdout()).map_err(|e| error_text(&e))?,
        Some(finder) => search::search(&o, finder, &mut found, threads, Watched(context.stdout()), context.stderr())?,
    };
    if found.unnamed && found.items.is_empty() && o.mode != Mode::Files && !o.no_messages {
        found.errored = true;
        say(
            "No files were searched, which means ripgrep probably applied a filter you didn't expect.\nIgnore files and hidden names are left out unless -uu is given; -g, -t and sizes count too.",
        );
    }
    Ok(match (matched, found.errored) {
        (true, errored) if o.quiet || !errored => 0,
        (_, true) => 2,
        (matched, false) => u8::from(!matched),
    })
}
