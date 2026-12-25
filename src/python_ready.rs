//! Hands Python commands to processes of the same python.exe that are already running and wait, each for one command.
//! `LAJUSH_PYTHON_READY` names the program; without it, nothing here is used. A command handed over is never run again.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{Receiver, SendError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::processes::{ChildProcess, LaunchRequest};
use brush_core::rawbytes;
use brush_core::results::ExecutionResult;
use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_FLAG_OPEN_REPARSE_POINT, FILE_TYPE_CHAR, FindClose, FindFirstFileW, GetFileType, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::Console::GetConsoleMode;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Pipes::PeekNamedPipe;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

use crate::job::Job;

/// What the waiting process runs before anything else, as its `sitecustomize`.
const BOOTSTRAP: &str = include_str!("python_ready.py");

/// With less memory free than this, nothing waits.
const LEAST_FREE: u64 = 2 << 30;

/// Starts that may fail one after the other before no more are tried.
const FAILURES: u32 = 3;

/// How many starts more there are after each command because packages were changing, for all that are to wait together.
const CHANGING: u32 = 3;

/// The longest pause before such a start.
const LONGEST_PAUSE: Duration = Duration::from_secs(2);

/// How long a start may take, in seconds, if `LAJUSH_PYTHON_READY_LIMIT` does not say.
const LIMIT: u64 = 60;

/// The clock of files may be behind by less than this.
const CLOCK: Duration = Duration::from_millis(100);

/// A longer script, or longer arguments and variables, start Python as usual.
const LARGEST_SCRIPT: u64 = 8 << 20;
const LONGEST: usize = 30_000;

/// The start of a longer line that a process writes while it starts is forgotten; its own line may not be longer.
const LONGEST_LINE: usize = 1 << 20;

/// How the line begins that a process writes about itself, as `say` in the bootstrap has it: after a line end of its own, so that
/// it stands alone whatever bytes site code has printed.
const OWN_LINE: &[u8] = b"lajush-python-ready\0";

/// Variables besides `PYTHON*` that Python, the C runtime or a `.pth` file reads while Python starts.
const AT_START: [&str; 9] = [
    "TZ",
    "APPDATA",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "SYSTEMROOT",
    "SETUPTOOLS_USE_DISTUTILS",
    "COVERAGE_PROCESS_START",
    "__PYVENV_LAUNCHER__",
];

/// Variables read at the start that hold paths; `true` for a list. A relative one means another folder to a waiting process.
const PATHS: [(&str, bool); 8] = [
    ("PYTHONPATH", true),
    ("PYTHONHOME", true),
    ("PYTHONUSERBASE", false),
    ("PYTHONPYCACHEPREFIX", false),
    ("APPDATA", false),
    ("USERPROFILE", false),
    ("SYSTEMROOT", false),
    ("__PYVENV_LAUNCHER__", false),
];

/// Variables that make Python print, or a known `.pth` line act, while Python starts.
const ACT_AT_START: [&str; 6] = [
    "PYTHONVERBOSE",
    "PYTHONMALLOCSTATS",
    "PYTHONPROFILEIMPORTTIME",
    "COLOREDLOGS_AUTO_INSTALL",
    "COV_CORE_SOURCE",
    "COVERAGE_PROCESS_START",
];

/// The code lines of `.pth` files known to use nothing of the command but the variables they name: of coloredlogs, setuptools,
/// pytest-cov and pywin32.
const KNOWN_CODE: [&str; 4] = [
    r#"import os; exec('try: __import__("coloredlogs").auto_install() if os.environ.get("COLOREDLOGS_AUTO_INSTALL") else None\nexcept ImportError: pass')"#,
    r#"import os; var = 'SETUPTOOLS_USE_DISTUTILS'; enabled = os.environ.get(var, 'local') == 'local'; enabled and __import__('_distutils_hack').add_shim();"#,
    r#"import os, sys;exec('if \'COV_CORE_SOURCE\' in os.environ:\n try:\n  from pytest_cov.embed import init\n  init()\n except Exception as exc:\n  sys.stderr.write(\n   "pytest-cov: Failed to setup subprocess coverage. "\n   "Environ: {0!r} "\n   "Exception: {1!r}\\n".format(\n    dict((k, v) for k, v in os.environ.items() if k.startswith(\'COV_CORE\')),\n    exc\n   )\n  )\n')"#,
    "import pywin32_bootstrap",
];

/// How the modules are searched for that Python imports by itself while it starts: the user's own code, and what the known lines name.
const AT_START_IMPORTED: [&str; 6] =
    ["sitecustomize*", "usercustomize*", "coloredlogs*", "_distutils_hack*", "pytest_cov*", "pywin32_bootstrap*"];

/// The bits of the user's own code among them.
const OWN_CODE: u32 = 0b11;

/// The log line when all processes are in use.
const NONE_READY: &str = "none ready";

/// Why none waits while code of the user's own runs at the start.
const SITE_CODE: &str = "site-code";

/// Why none waits while packages change.
const CHANGES: &str = "changing";

/// Why none waits after a start that took too long.
const SLOW: &str = "slow";

/// Why none waits while something else is in the bootstrap's folder.
const BESIDE: &str = "bootstrap";

const MEMORY: &str = "memory";
const FAILED: &str = "failed";

/// Why none waits at all: said once, not for every command.
const OFF: [&str; 6] = [SITE_CODE, CHANGES, SLOW, BESIDE, MEMORY, FAILED];

/// Modules that start Python as usual for now.
const NOT_YET: [&str; 3] = ["pytest", "py.test", "pip"];

/// The processes that wait, and how to start more.
struct Ready {
    program: PathBuf,
    count: usize,
    /// How long a start may take.
    limit: Duration,
    /// Whether lajush's own variables rule out that a process waits.
    unfit: bool,
    idle: Mutex<Idle>,
    /// Asks the thread that starts more; see [`Ready::ask_to_fill`].
    filler: OnceLock<Sender<()>>,
}

/// A process that has its command, and whom to tell how it ended.
type HandedOver = (Child, tokio::sync::oneshot::Sender<std::io::Result<ExitStatus>>);

#[derive(Default)]
struct Idle {
    waiting: Vec<Waiter>,
    /// How many more are being started.
    starting: usize,
    /// How many starts have failed since one succeeded.
    failed: u32,
    /// Why none waits, if that is known.
    why: Option<&'static str>,
    /// How many starts more there may be because packages were changing, until the next command.
    again: u32,
    /// What the last process has read, and since when that is so.
    seen: Option<(Arc<Site>, Instant)>,
    /// What was read by the last process that code of the user's own kept from waiting: none is started until that changes.
    off: Option<Arc<Site>>,
    /// The log line that said so, until one waits again.
    said: Option<String>,
    /// Whether a command has started as usual since then, so that the log need not say it again.
    told: bool,
}

impl Idle {
    /// Notes why none waits; another reason than before is to be logged. @param why: the reason, if there is one.
    fn explain(&mut self, why: Option<&'static str>) {
        if self.why != why {
            (self.why, self.told) = (why, false);
        }
    }

    /// The log line of a refusal that lasts, unless it was the last such line. @param line: the line.
    fn once(&mut self, line: String) -> Option<String> {
        if self.said.as_ref() == Some(&line) {
            return None;
        }
        (self.said, self.told) = (Some(line.clone()), false);
        Some(line)
    }
}

/// A process that waits.
struct Waiter {
    child: Child,
    stdin: ChildStdin,
    site: Arc<Site>,
    /// What the program's path held when the process was started, if it is a shortcut.
    shortcut: Option<Vec<u8>>,
    /// Holds the process and what it starts from its start on, and ends them when it is dropped or lajush ends.
    job: Job,
    /// To the thread that started the process and will wait for its end: see [`tell_end`].
    ended: Sender<HandedOver>,
}

/// What stands at a path: whether it is a folder, and when it last changed.
type Place = Option<(bool, Option<SystemTime>)>;

/// The size of a file and when it last changed.
type Stamp = Option<(u64, SystemTime)>;

/// The file of a module that site code has imported.
struct Module {
    file: PathBuf,
    /// As it was when its content was last compared.
    stamp: Mutex<Stamp>,
    text: Option<Vec<u8>>,
}

/// What Python has read of the installed packages while it started.
struct Site {
    /// The folders of packages, and when each last changed: a new file there changes it.
    packages: Vec<(PathBuf, Option<SystemTime>)>,
    /// The `.pth` files, and what each holds.
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
    /// What those files have imported, and what that has imported.
    modules: Vec<Module>,
    /// The rest of `sys.path`, and the folders a `.pth` file names that are not there; and which of [`AT_START_IMPORTED`] is there.
    places: Vec<(PathBuf, Place, u32)>,
    /// The words in the code of the `.pth` files, in capitals: each may be a variable it reads.
    words: Vec<String>,
    /// The first `.pth` file with code that is not known.
    unknown: Option<PathBuf>,
    /// All of it again, with its times, to tell what changes while the next one starts.
    marks: Vec<Mark>,
}

/// A thing that Python has read, when it last changed and, for a file, what it holds.
#[derive(PartialEq, Eq)]
struct Mark {
    path: PathBuf,
    at: Option<SystemTime>,
    text: Option<Vec<u8>>,
}

/// How the program is to be found in the arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Code,
    Module,
    File,
    Stdin,
}

/// The pool the environment asks for, if any.
fn pool() -> Option<&'static Ready> {
    static POOL: OnceLock<Option<Ready>> = OnceLock::new();
    let from_environment = || {
        let program = PathBuf::from(std::env::var_os("LAJUSH_PYTHON_READY")?);
        let count = std::env::var("LAJUSH_PYTHON_READY_COUNT").ok().and_then(|n| n.parse().ok()).unwrap_or(2);
        let limit = std::env::var("LAJUSH_PYTHON_READY_LIMIT").ok().and_then(|n| n.parse().ok()).filter(|n| *n > 0).unwrap_or(LIMIT);
        let unfit = !can_wait(|name| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned()));
        program.is_file().then(|| Ready {
            program,
            count,
            limit: Duration::from_secs(limit),
            unfit,
            idle: Mutex::default(),
            filler: OnceLock::new(),
        })
    };
    POOL.get_or_init(from_environment).as_ref()
}

/// When a folder last changed. @param folder: the folder.
fn changed(folder: &Path) -> Option<SystemTime> {
    std::fs::metadata(folder).and_then(|m| m.modified()).ok()
}

/// What stands at a path. @param path: the path.
fn place(path: &Path) -> Place {
    let about = std::fs::metadata(path).ok()?;
    Some((about.is_dir(), about.modified().ok()))
}

/// What a `.pth` file holds; none if Python does not read it. @param path: the file.
fn pth(path: &Path) -> Option<Vec<u8>> {
    use std::os::windows::fs::MetadataExt;
    let mut file = std::fs::File::open(path).ok()?;
    let mut text = Vec::new();
    (file.metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_HIDDEN == 0 && file.read_to_end(&mut text).is_ok()).then_some(text)
}

/// The size of a file and when it last changed. @param file: the file.
fn stamp(file: &Path) -> Stamp {
    std::fs::metadata(file).and_then(|about| Ok((about.len(), about.modified()?))).ok()
}

/// What a link holds, as the shortcuts of the Microsoft Store are, which cannot be read as files: the program it names, with its
/// version. None for any other file. @param path: the link.
fn shortcut(path: &Path) -> Option<Vec<u8>> {
    use std::os::windows::fs::OpenOptionsExt;
    const GET_REPARSE_POINT: u32 = 0x0009_00A8;
    const LARGEST: u32 = 16 << 10;
    let link = std::fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path).ok()?;
    let (mut held, mut length, none) = (vec![0u8; LARGEST as usize], 0, std::ptr::null_mut());
    // SAFETY: the handle is open, what is filled is as large as the call is told, and nothing is read.
    let ok = unsafe {
        DeviceIoControl(link.as_raw_handle(), GET_REPARSE_POINT, none, 0, held.as_mut_ptr().cast(), LARGEST, &raw mut length, none.cast())
    };
    held.truncate(length as usize);
    (ok != 0).then_some(held)
}

/// Which of [`AT_START_IMPORTED`] a folder holds, a bit for each. @param folder: the folder.
fn imported_from(folder: &Path) -> u32 {
    use std::os::windows::ffi::OsStrExt;
    // @param name: one of them.
    let holds = |name: &str| {
        let pattern: Vec<u16> = folder.join(name).as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: the structure is plain data, for which zeros are valid.
        let mut found: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        // SAFETY: the pattern ends with a zero and the structure is writable.
        let search = unsafe { FindFirstFileW(pattern.as_ptr(), &raw mut found) };
        // SAFETY: the handle is the search's own and is closed once.
        search != INVALID_HANDLE_VALUE && unsafe { FindClose(search) } != 0
    };
    AT_START_IMPORTED.iter().enumerate().map(|(bit, name)| u32::from(holds(name)) << bit).sum()
}

/// Whether a process that waits elsewhere, without the command's streams, can start with lajush's own variables.
/// @param get: gives a variable's value.
fn can_wait(get: impl Fn(&str) -> Option<String>) -> bool {
    // @param name: a variable.
    let value = |name: &str| get(name).filter(|value| !value.is_empty());
    // @param name: a variable. @param is_list: whether it holds more than one path.
    let is_absolute = |(name, is_list): &(&str, bool)| {
        value(name).is_none_or(|v| if *is_list { v.split(';').all(|p| Path::new(p).is_absolute()) } else { Path::new(&v).is_absolute() })
    };
    PATHS.iter().all(is_absolute) && ACT_AT_START.iter().all(|name| value(name).is_none())
}

/// The folders that a `.pth` file names, and the words in its code; none if it runs code that is not known.
/// Its lines end where Python's splitlines ends them. @param text: what it holds.
fn read_pth(text: &[u8]) -> Option<(Vec<&str>, Vec<String>)> {
    let text = std::str::from_utf8(text).ok()?;
    let (mut folders, mut words) = (Vec::new(), Vec::new());
    let ends = ['\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}'];
    for line in text.strip_prefix('\u{feff}').unwrap_or(text).split(ends).filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
        if !line.starts_with("import ") && !line.starts_with("import\t") {
            folders.push(line.trim_end());
        } else if KNOWN_CODE.contains(&line.trim_end()) {
            let line = line.replace("\\n", " ").to_ascii_uppercase();
            words.extend(line.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(|w| !w.is_empty()).map(str::to_owned));
        } else {
            return None;
        }
    }
    Some((folders, words))
}

impl Module {
    /// Reads one. @param file: its file.
    fn read(file: PathBuf) -> Self {
        let stamp = Mutex::new(stamp(&file));
        Self { stamp, text: std::fs::read(&file).ok(), file }
    }

    /// Whether it holds the same now. Its content is read only if its size or time is not as at the last look: an edit that
    /// keeps both is not seen, as Python itself does not see it when it uses its compiled copy.
    fn is_current(&self) -> bool {
        let now = stamp(&self.file);
        let mut before = self.stamp.lock().unwrap_or_else(PoisonError::into_inner);
        let same = *before == now || std::fs::read(&self.file).ok() == self.text;
        if same {
            *before = now;
        }
        same
    }
}

impl Site {
    /// Reads what Python has just read. @param packages: the folders of packages. @param modules: the files of the modules that
    /// site code has imported. @param path: `sys.path`.
    fn read(packages: Vec<PathBuf>, modules: Vec<PathBuf>, path: Vec<PathBuf>) -> Self {
        let packages: Vec<_> = packages.into_iter().map(|folder| (changed(&folder), folder)).map(|(at, folder)| (folder, at)).collect();
        let mut files = Vec::new();
        for entry in packages.iter().filter_map(|(folder, _)| std::fs::read_dir(folder).ok()).flatten().flatten() {
            let file = entry.path();
            if file.extension().is_some_and(|e| e.eq_ignore_ascii_case("pth")) {
                files.push((pth(&file), file));
            }
        }
        let files: Vec<_> = files.into_iter().map(|(text, file)| (file, text)).collect();
        let rest = path.into_iter().filter(|path| !packages.iter().any(|(folder, _)| folder == path));
        let mut places: Vec<_> =
            rest.map(|path| (place(&path), imported_from(&path), path)).map(|(at, held, path)| (path, at, held)).collect();
        let (mut words, mut unknown) = (Vec::new(), None);
        for (file, text) in &files {
            let Some((folders, more)) = read_pth(text.as_deref().unwrap_or_default()) else {
                unknown = unknown.or_else(|| Some(file.clone()));
                continue;
            };
            words.extend(more);
            let named = folders.into_iter().map(|folder| file.with_file_name("").join(folder));
            places.extend(named.filter(|folder| !folder.exists()).map(|folder| (folder, None, 0)));
        }
        let modules: Vec<_> = modules.into_iter().map(Module::read).collect();
        // @param path: a file. @param text: what it holds.
        let of_file = |(path, text): (&PathBuf, &Option<Vec<u8>>)| Mark { at: changed(path), path: path.clone(), text: text.clone() };
        // @param path: a place. @param held: what of the user's own it holds, from whose time on it counts; otherwise from its own.
        let of_place = |(path, _, held): &(PathBuf, Place, u32)| {
            let about = std::fs::metadata(path);
            let at = about.and_then(|about| if held & OWN_CODE == 0 { about.created() } else { about.modified() }).ok();
            Mark { at, path: path.clone(), text: None }
        };
        let mut marks: Vec<_> = packages.iter().map(|(folder, at)| Mark { path: folder.clone(), at: *at, text: None }).collect();
        marks.extend(files.iter().map(|(path, text)| of_file((path, text))));
        marks.extend(modules.iter().map(|module| of_file((&module.file, &module.text))));
        marks.extend(places.iter().map(of_place));
        Self { packages, files, modules, places, words, unknown, marks }
    }

    /// Whether Python would read the same now. @param of_folder: whether a folder on the path that has changed can be let pass,
    /// by what of [`AT_START_IMPORTED`] it held and holds.
    fn holds(&self, of_folder: impl Fn(u32, u32) -> bool) -> bool {
        self.packages.iter().all(|(folder, at)| changed(folder) == *at)
            && self.files.iter().all(|(file, text)| pth(file) == *text)
            && self.modules.iter().all(Module::is_current)
            && self.places.iter().all(|(path, before, held)| match (before, place(path)) {
                (Some((true, before)), Some((true, now))) => *before == now || of_folder(*held, imported_from(path)),
                (before, now) => *before == now,
            })
    }

    /// Whether a process that has read this may be given a command: a folder that has changed holds nothing imported at the start.
    fn is_current(&self) -> bool {
        self.holds(|_, now| now == 0)
    }

    /// Whether code of the user's own that was found is still all there is: no other came or went.
    fn is_still_off(&self) -> bool {
        self.holds(|before, now| before == now)
    }

    /// What changed while the process that has read this started, or just before, as the clock of files may be behind; a date in the
    /// future alone does not count. @param begun: when it was started. @param seen: what was read before; the same now is unchanged.
    fn changed_during(&self, begun: SystemTime, seen: Option<&Self>) -> Option<PathBuf> {
        // @param mark: one of the things read.
        let is_new = |mark: &&Mark| mark.at.is_some_and(|at| at + CLOCK > begun) && !seen.is_some_and(|seen| seen.marks.contains(mark));
        self.marks.iter().find(is_new).map(|mark| mark.path.clone())
    }
}

/// What a process has written to a pipe so far; does not wait for more. @param pipe: the pipe.
fn written(pipe: &mut (impl Read + AsRawHandle)) -> std::io::Result<Vec<u8>> {
    let mut length = 0;
    let none = std::ptr::null_mut();
    // SAFETY: the handle is open and the length writable; the other results are not asked for.
    let ok = unsafe { PeekNamedPipe(pipe.as_raw_handle(), none, 0, std::ptr::null_mut(), &raw mut length, std::ptr::null_mut()) };
    let mut text = vec![0; if ok == 0 { 0 } else { length as usize }];
    if !text.is_empty() {
        let read = pipe.read(&mut text)?;
        text.truncate(read);
    }
    Ok(text)
}

/// Why a process does not wait.
enum Refusal {
    /// It may, a moment later: this changed while it started.
    Changing(Arc<Site>, PathBuf),
    /// This code of the user's own runs while Python starts.
    OwnCode(Arc<Site>, String),
    /// This is in the bootstrap's folder and not ours: Python would look for its modules there first.
    Beside(PathBuf),
    /// It was not ready within this time.
    Slow(Duration),
    Failed(std::io::Error),
}

impl From<std::io::Error> for Refusal {
    /// @param error: what failed.
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error)
    }
}

/// The name under which Python looks for the bootstrap.
const FILE: &str = "sitecustomize.py";

/// Where Python would keep the bootstrap compiled. A file of this name keeps it from that: a compiled copy is used unread.
const COMPILED: &str = "__pycache__";

/// The folder that holds the bootstrap, and nothing else.
fn bootstrap() -> std::io::Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut hasher = std::hash::DefaultHasher::new();
    (BOOTSTRAP, COMPILED).hash(&mut hasher);
    let folder = std::env::temp_dir().join(format!("lajush-python-ready-{:016x}", hasher.finish()));
    let file = folder.join(FILE);
    if !std::fs::read(&file).is_ok_and(|held| held == BOOTSTRAP.as_bytes()) {
        std::fs::create_dir_all(&folder)?;
        let new = folder.with_extension(format!("{}.new", std::process::id()));
        std::fs::write(&new, BOOTSTRAP)?;
        std::fs::rename(&new, &file)?;
    }
    if !folder.join(COMPILED).exists() {
        std::fs::write(folder.join(COMPILED), "")?;
    }
    Ok(folder)
}

/// What is in the bootstrap's folder and not ours. @param folder: the folder.
fn beside(folder: &Path) -> std::io::Result<Option<PathBuf>> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let is_ours = entry.file_type()?.is_file()
            && (entry.file_name() == COMPILED || entry.file_name() == FILE && std::fs::read(entry.path())? == BOOTSTRAP.as_bytes());
        if !is_ours {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

/// Waits for what a process that starts says of itself: the fields of its line, and whether anything else was written.
/// @param child: the process. @param limit: how long it may take.
fn hear(child: &mut Child, limit: Duration) -> Result<(String, bool), Refusal> {
    let begun = Instant::now();
    let own_id = child.id().to_string();
    // @param line: a process's own line, without its beginning. The ID is another's in a virtual environment.
    let is_known = |line: &str| line.split('\0').next().is_some_and(|first| first == own_id || first.starts_with(SITE_CODE));
    let not_waiting = || std::io::Error::other("python.exe does not wait");
    let (Some(mut out), Some(mut err)) = (child.stdout.take(), child.stderr.take()) else { return Err(not_waiting().into()) };
    let (mut held, mut before, mut printed) = (Vec::new(), 0, false);
    loop {
        let is_over = !matches!(child.try_wait(), Ok(None));
        printed |= !written(&mut err)?.is_empty();
        let new = written(&mut out)?;
        held.extend_from_slice(&new);
        while let Some(end) = held.iter().position(|byte| *byte == b'\n') {
            if let Some(own) = held[..end].strip_prefix(OWN_LINE) {
                let line = String::from_utf8_lossy(own).into_owned();
                let line = Some(line).filter(|line| is_known(line)).ok_or_else(not_waiting)?;
                return Ok((line, printed || before > 1 || !written(&mut err)?.is_empty()));
            }
            before += end + 1;
            held.drain(..=end);
        }
        let is_too_long = held.len() > LONGEST_LINE;
        if is_over && new.is_empty() || is_too_long && held.starts_with(OWN_LINE) {
            return Err(not_waiting().into());
        }
        if is_too_long {
            before += held.len();
            held.clear();
        }
        if begun.elapsed() > limit {
            return Err(Refusal::Slow(limit));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

impl Waiter {
    /// Starts one, in the temporary folder so that it keeps none of the user's; one that gives another ID, as in a virtual environment,
    /// is refused. @param program: the python.exe. @param limit: how long it may take. @param seen: what was read last, and since when.
    /// @param ended: to the thread that will wait for its end.
    fn start(program: &Path, limit: Duration, seen: Option<(Arc<Site>, Instant)>, ended: Sender<HandedOver>) -> Result<Self, Refusal> {
        crate::job::share_hidden_console();
        let seen = seen.filter(|(_, since)| since.elapsed() > CLOCK).map(|(site, _)| site);
        let begun = SystemTime::now();
        let shortcut = shortcut(program);
        let folder = bootstrap()?;
        if let Some(other) = beside(&folder)? {
            return Err(Refusal::Beside(other));
        }
        let mut path = folder.clone().into_os_string();
        if let Some(own) = std::env::var_os("PYTHONPATH").filter(|own| !own.is_empty()) {
            path.push(";");
            path.push(own);
        }
        let mut command = Command::new(program);
        command.args(["-m", "lajush_ready"]).env("PYTHONPATH", path).current_dir(std::env::temp_dir());
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let job = Job::new().and_then(|job| job.assign(&child).map(|()| job));
        let stdin = child.stdin.take();
        let (text, printed) = match hear(&mut child, limit) {
            Ok(heard) => heard,
            Err(refusal) => {
                end_with_children(child);
                return Err(refusal);
            }
        };
        let mut fields = text.split('\0');
        let own_code = fields.next().and_then(|first| first.strip_prefix("site-code "));
        let Some(stdin) = stdin else {
            end(child);
            return Err(std::io::Error::other("no stdin").into());
        };
        let mut counts = [0; 2].map(|_: usize| fields.next().and_then(|count| count.parse().ok()).unwrap_or(0)).into_iter();
        let mut paths = fields.map(PathBuf::from);
        let mut next = || paths.by_ref().take(counts.next().unwrap_or(usize::MAX)).filter(|path| !path.as_os_str().is_empty()).collect();
        let site = Arc::new(Site::read(next(), next(), next()));
        let gone = own_code.map(PathBuf::from).filter(|file| file.parent().is_some_and(Path::is_dir) && !file.exists());
        let refusal = if let Some(other) = beside(&folder).unwrap_or(Some(folder)) {
            Refusal::Beside(other)
        } else if let Some(changed) = gone.or_else(|| site.changed_during(begun, seen.as_deref())) {
            Refusal::Changing(site, changed)
        } else if let Some(code) = own_code.map(str::to_owned).or_else(|| site.unknown.as_ref().map(|file| file.display().to_string())) {
            Refusal::OwnCode(site, code)
        } else if printed {
            Refusal::OwnCode(site, "it prints".to_owned())
        } else {
            match job {
                Ok(job) => return Ok(Self { child, stdin, site, shortcut, job, ended }),
                Err(e) => Refusal::Failed(e),
            }
        };
        end(child);
        Err(refusal)
    }

    /// Whether a command would find Python in it as a new start gives it. @param program: the python.exe.
    fn is_current(&mut self, program: &Path) -> bool {
        matches!(self.child.try_wait(), Ok(None)) && shortcut(program) == self.shortcut && self.site.is_current()
    }
}

/// Ends a process that has not been given a command. @param child: the process.
fn end(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Ends a process and all that it started, those that start meanwhile too. @param child: the process.
fn end_with_children(mut child: Child) {
    use crate::job::{kill_processes, process_start_time, processes};
    let Some(begun) = process_start_time(child.id()) else { return end(child) };
    for _ in 0..10 {
        let all = processes().unwrap_or_default();
        let mut tree = vec![(child.id(), begun)];
        let mut next = 0;
        while let Some(&(parent, since)) = tree.get(next) {
            let children = all.iter().filter(|p| p.parent == parent && p.pid != parent);
            tree.extend(children.filter_map(|p| Some((p.pid, process_start_time(p.pid).filter(|at| *at >= since)?))));
            next += 1;
        }
        let below: Vec<_> = tree[1..].iter().rev().map(|(pid, _)| *pid).collect();
        if below.is_empty() && !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        kill_processes(&below);
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// How much memory is free, in bytes.
fn free_memory() -> u64 {
    #[repr(C)]
    #[derive(Default)]
    struct Status {
        length: u32,
        load: u32,
        /// Total and free: memory, page file, address space; then free extended address space.
        sizes: [u64; 7],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        /// @param status: what to fill in.
        fn GlobalMemoryStatusEx(status: *mut Status) -> i32;
    }
    let mut status = Status { length: size_of::<Status>() as u32, ..Status::default() };
    // SAFETY: the structure is writable and says its own length.
    if unsafe { GlobalMemoryStatusEx(&raw mut status) } == 0 { 0 } else { status.sizes[1] }
}

/// How many may wait. @param count: how many are asked for. @param free: the free memory in bytes.
fn allowed(count: usize, free: u64) -> usize {
    if free < LEAST_FREE { 0 } else { count }
}

impl Ready {
    fn lock(&self) -> MutexGuard<'_, Idle> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts as many as are missing, side by side; ends those that wait if memory is short. Others wait for the lock, so it is held
    /// only to count.
    fn fill(&'static self) {
        if self.unfit {
            return;
        }
        let (places, too_many) = self.reserve(allowed(self.count, free_memory()));
        too_many.into_iter().for_each(|waiter| end(waiter.child));
        for _ in 0..places {
            if std::thread::Builder::new().spawn(|| self.start_one()).is_err() {
                self.lock().starting -= 1;
            }
        }
    }

    /// Has as many started as are missing, by a thread that is there already: Windows was seen to take seconds to let a new one begin,
    /// and the caller too waits while it makes one.
    fn ask_to_fill(&'static self) {
        let filler = self.filler.get_or_init(|| {
            let (ask, asked) = channel();
            let _ = std::thread::Builder::new().spawn(move || asked.iter().for_each(|()| self.fill()));
            ask
        });
        if filler.send(()).is_err() {
            self.fill();
        }
    }

    /// Takes the places of all that are missing, and those that wait out if none may. @param count: how many may.
    fn reserve(&self, count: usize) -> (usize, Vec<Waiter>) {
        let mut idle = self.lock();
        if idle.failed < FAILURES && count == 0 && self.count > 0 {
            idle.explain(Some(MEMORY));
        } else if idle.why == Some(MEMORY) {
            idle.explain(None);
        }
        let too_many = if count == 0 { std::mem::take(&mut idle.waiting) } else { Vec::new() };
        idle.again = CHANGING;
        let places = std::iter::from_fn(|| Self::claim(&mut idle, count).then_some(())).count();
        (places, too_many)
    }

    /// Takes the place of one more to start, if one is free. @param idle: those that wait. @param count: how many may.
    fn claim(idle: &mut Idle, count: usize) -> bool {
        let is_free = idle.off.is_none() && idle.failed < FAILURES && idle.waiting.len() + idle.starting < count;
        idle.starting += usize::from(is_free);
        is_free
    }

    /// Starts one, for which a place is taken, and says what became of it. If packages were changing, gives the place up, so that a
    /// command can have one started meanwhile, and tries again a little later if there is a place then. Then waits for the end of the
    /// one it started.
    fn start_one(&self) {
        let mut pause = CLOCK * 2;
        loop {
            let seen = self.lock().seen.clone();
            let (ended, handed_over) = channel();
            let started = Waiter::start(&self.program, self.limit, seen, ended);
            let count = allowed(self.count, free_memory());
            let mut idle = self.lock();
            idle.starting -= 1;
            if let Ok(Waiter { site, .. }) | Err(Refusal::Changing(site, _) | Refusal::OwnCode(site, _)) = &started
                && !idle.seen.as_ref().is_some_and(|(before, _)| before.marks == site.marks)
            {
                idle.seen = Some((Arc::clone(site), Instant::now()));
            }
            let mut is_again = false;
            let line = match started {
                Ok(waiter) if idle.waiting.len() >= count => {
                    idle.explain(Some(MEMORY));
                    drop(idle);
                    return end(waiter.child);
                }
                Ok(waiter) => {
                    (idle.failed, idle.why, idle.off, idle.said, idle.told) = (0, None, None, None, false);
                    idle.waiting.push(waiter);
                    Some("waiting".to_owned())
                }
                Err(Refusal::Changing(_, path)) => {
                    if idle.off.is_none() {
                        idle.explain(Some(CHANGES));
                    }
                    is_again = idle.again > 0;
                    idle.again = idle.again.saturating_sub(1);
                    Some(format!("not started: changing: {}", path.display()))
                }
                Err(Refusal::OwnCode(site, code)) => {
                    idle.off = Some(site);
                    idle.explain(None);
                    idle.once(format!("not started: {SITE_CODE}: {code}"))
                }
                Err(Refusal::Beside(path)) => {
                    idle.explain(Some(BESIDE));
                    idle.once(format!("not started: beside the bootstrap: {}", path.display()))
                }
                Err(Refusal::Slow(limit)) => {
                    idle.explain(Some(SLOW));
                    Some(format!("not started: not ready within {} s", limit.as_secs()))
                }
                Err(Refusal::Failed(e)) => {
                    idle.failed += 1;
                    if idle.failed >= FAILURES {
                        idle.explain(Some(FAILED));
                    }
                    Some(format!("not started: {e}"))
                }
            };
            drop(idle);
            line.iter().for_each(|line| note(line));
            if !is_again {
                return tell_end(&handed_over);
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(LONGEST_PAUSE);
            let count = allowed(self.count, free_memory());
            if !Self::claim(&mut self.lock(), count) {
                return;
            }
        }
    }

    /// Why none waits; if code of the user's own is the cause, looks whether it still is, so that others are started if not.
    /// @param idle: what is known.
    fn why(&self, idle: MutexGuard<'_, Idle>) -> &'static str {
        let (off, why) = (idle.off.clone(), idle.why.unwrap_or(NONE_READY));
        drop(idle);
        match off {
            Some(off) if off.is_still_off() => SITE_CODE,
            Some(_) => {
                self.lock().off = None;
                NONE_READY
            }
            None => why,
        }
    }

    /// One that waits, the longest first, or why there is none. None is given back: by then it could be one too many.
    /// @param differing: the variables, in capitals, that the command does not share with it.
    fn take(&self, differing: &[String]) -> Result<Waiter, &'static str> {
        loop {
            let mut idle = self.lock();
            let Some(first) = idle.waiting.first() else { return Err(self.why(idle)) };
            if first.site.words.iter().any(|word| differing.contains(word)) {
                return Err("site-variable");
            }
            let mut waiter = idle.waiting.remove(0);
            drop(idle);
            if waiter.is_current(&self.program) {
                return Ok(waiter);
            }
            end(waiter.child);
            note("stale");
        }
    }
}

/// Adds a line to the file `LAJUSH_PYTHON_READY_LOG` names. @param what: what became of a command that qualifies.
fn note(what: &str) {
    static LOG: OnceLock<Option<PathBuf>> = OnceLock::new();
    let Some(path) = LOG.get_or_init(|| std::env::var_os("LAJUSH_PYTHON_READY_LOG").map(PathBuf::from)) else { return };
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(format!("{what}\n").as_bytes());
    }
}

/// Starts the waiting processes, so that the first command finds one.
pub(crate) fn warm() {
    if let Some(ready) = pool() {
        ready.ask_to_fill();
    }
}

/// Which program the arguments name, if they are of a kind that a waiting process runs. @param args: Python's arguments.
fn kind(args: &[String]) -> Option<Kind> {
    match args {
        [] => Some(Kind::Stdin),
        [first, ..] if first == "-" => Some(Kind::Stdin),
        [first, _, ..] if first == "-c" => Some(Kind::Code),
        [first, module, ..] if first == "-m" => (!module.is_empty() && !NOT_YET.contains(&module.as_str())).then_some(Kind::Module),
        [first, ..] => (!first.is_empty() && !first.starts_with('-') && first != "/?").then_some(Kind::File),
    }
}

/// The encoding a comment names, as CPython's tokenizer finds it. @param comment: a line.
fn encoding(comment: &str) -> Option<&str> {
    comment.match_indices("coding").find_map(|(at, word)| {
        let name = comment[at + word.len()..].strip_prefix([':', '='])?.trim_start_matches([' ', '\t']);
        let end = name.find(|c: char| !c.is_ascii_alphanumeric() && !"-_.".contains(c)).unwrap_or(name.len());
        (end > 0).then(|| &name[..end])
    })
}

/// Whether a file is a script whose text Python reads the same from memory as from the file. Only a comment names an
/// encoding, in the second line only below another comment or nothing. @param text: what it holds.
fn is_plain(text: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(text) else { return false };
    if text.contains('\0') {
        return false;
    }
    let mut rest = text.strip_prefix('\u{feff}').unwrap_or(text);
    for _ in 0..2 {
        let (line, next) = rest.split_once(['\n', '\r']).unwrap_or((rest, ""));
        let comment = line.trim_start_matches([' ', '\t', '\x0c']);
        if !comment.is_empty() && !comment.starts_with('#') {
            return true;
        }
        if encoding(comment).is_some_and(|name| name.to_ascii_lowercase().replace('_', "-") != "utf-8") {
            return false;
        }
        rest = if rest[line.len()..].starts_with("\r\n") { &next[1..] } else { next };
    }
    true
}

/// Whether what the arguments name is a folder, an archive or a plain script; if not, why. @param path: the file.
fn check_script(path: &Path) -> Result<(), &'static str> {
    let about = std::fs::metadata(path).map_err(|_| "script")?;
    if about.is_dir() {
        return Ok(());
    }
    if !about.is_file() || about.len() > LARGEST_SCRIPT || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pyc")) {
        return Err("script");
    }
    let text = std::fs::read(path).map_err(|_| "script")?;
    if text.starts_with(b"PK\x03\x04") || is_plain(&text) { Ok(()) } else { Err("encoding") }
}

/// Whether a variable is read while Python starts. @param name: the variable.
fn is_read_at_start(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.starts_with("PYTHON") || AT_START.contains(&name.as_str())
}

/// The variables, in capitals, that are not the same in both. @param own: some variables. @param env: others.
fn differing(own: &[(String, String)], env: &[(String, String)]) -> Vec<String> {
    // @param all: variables.
    let sorted = |all: &[(String, String)]| all.iter().map(|(n, v)| (n.to_uppercase(), v.clone())).collect::<BTreeSet<_>>();
    sorted(own).symmetric_difference(&sorted(env)).map(|(name, _)| name.clone()).collect()
}

/// Whether a waiting process can be given these variables: none is newly empty, which the C runtime cannot set, and none is there
/// twice. @param own: those it started with. @param env: the command's.
fn can_be_set(own: &[(String, String)], env: &[(String, String)]) -> bool {
    // @param name: a variable. @param value: what it holds.
    let is_settable = |(name, value): &(String, String)| {
        !name.is_empty() && !name.contains('=') && (!value.is_empty() || own.iter().any(|(n, v)| n == name && v.is_empty()))
    };
    let mut names: Vec<_> = env.iter().map(|(name, _)| name.to_uppercase()).collect();
    names.sort();
    env.iter().all(is_settable) && names.windows(2).all(|pair| pair[0] != pair[1])
}

/// The handle a program would get for a stream; none if it would not be the stream's own. @param file: the stream.
fn handle(file: &OpenFile) -> Option<RawHandle> {
    let handle = match file {
        OpenFile::File(f) => f.as_raw_handle(),
        OpenFile::PipeReader(r) => r.as_raw_handle(),
        OpenFile::PipeWriter(w) => w.as_raw_handle(),
        _ => return None,
    };
    let mut mode = 0;
    // SAFETY: the handle is open and the mode writable; it fails for anything but a console.
    (unsafe { GetConsoleMode(handle, &raw mut mode) } == 0).then_some(handle)
}

/// Gives a process a handle, which the programs it starts inherit. @param child: the process. @param handle: the handle.
/// @returns its value there.
fn give(child: &Child, handle: RawHandle) -> Option<usize> {
    let mut given = std::ptr::null_mut();
    // SAFETY: both processes and the handle are open during the call, and the result is writable.
    let ok = unsafe { DuplicateHandle(GetCurrentProcess(), handle, child.as_raw_handle(), &raw mut given, 0, 1, DUPLICATE_SAME_ACCESS) };
    (ok != 0).then_some(given as usize)
}

/// Ends a process when the shell drops the command.
struct Stop(OwnedHandle);

impl Drop for Stop {
    fn drop(&mut self) {
        // SAFETY: the handle is this value's own; a process that has ended refuses.
        unsafe { TerminateProcess(self.0.as_raw_handle(), 1) };
    }
}

/// What a waiting process needs to know of a command besides its streams; none if some text cannot be passed on as it is.
/// @param request: the command.
fn encode(request: &LaunchRequest) -> Option<String> {
    let mut env: Vec<_> = request.env.iter().collect();
    env.sort_by_key(|(name, _)| name.to_uppercase());
    let place = [request.program.to_str()?.to_owned(), request.working_dir.to_str()?.to_owned(), request.args.len().to_string()];
    let variables = env.into_iter().map(|(name, value)| format!("{name}={value}"));
    let fields: Vec<String> = place.into_iter().chain(request.args.iter().cloned()).chain(variables).collect();
    // @param f: a field.
    let is_plain = |f: &String| !f.contains('\0') && f.len() <= LONGEST && rawbytes::lossy(f) == *f;
    fields.iter().all(is_plain).then(|| fields.join("\0"))
}

/// The bytes that ask for a command; none if they are too many. @param kind: its kind. @param handles: its streams in the waiting
/// process. @param rest: the rest, from [`encode`].
fn ask(kind: Kind, handles: [usize; 3], rest: &str) -> Option<Vec<u8>> {
    let letter = match kind {
        Kind::Code => "c",
        Kind::Module => "m",
        Kind::File => "f",
        Kind::Stdin => "s",
    };
    let body = format!("{letter}\0{}\0{}\0{}\0{rest}", handles[0], handles[1], handles[2]);
    Some([&u32::try_from(body.len()).ok()?.to_le_bytes(), body.as_bytes()].concat())
}

/// Hands a command to a waiting process: it and its ID, or why it failed once handed over; none if Python must be started.
/// @param request: the command. @param contain: takes the process and its job to where the shell's programs are ended together.
pub(crate) fn run(request: &LaunchRequest, contain: impl FnOnce(&Child, Job)) -> Option<std::io::Result<(ChildProcess, u32)>> {
    let ready = pool()?;
    if request.program.to_str()?.replace('/', "\\") != ready.program.to_str()?.replace('/', "\\") {
        return None;
    }
    match hand_over(ready, request, contain) {
        Ok(handed_over) => Some(handed_over),
        Err(why) => {
            if !OFF.contains(&why) || !std::mem::replace(&mut ready.lock().told, true) {
                note(&if why == NONE_READY { why.to_owned() } else { format!("usual {why}") });
            }
            None
        }
    }
}

/// Does what [`run`] says, or gives in a word why Python must be started. @param ready: those that wait.
/// @param request: the command. @param contain: as for `run`.
fn hand_over(
    ready: &'static Ready,
    request: &LaunchRequest,
    contain: impl FnOnce(&Child, Job),
) -> Result<std::io::Result<(ChildProcess, u32)>, &'static str> {
    let kind = kind(&request.args).ok_or(if request.args.first().is_some_and(|a| a == "-m") { "module" } else { "options" })?;
    if ready.unfit {
        return Err("variable");
    }
    let own = std::env::vars_os().map(|(n, v)| (n.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()));
    let own: Vec<_> = own.filter(|(name, _)| !name.starts_with('=')).collect();
    if request.args.iter().map(|arg| arg.len() + 3).sum::<usize>() > LONGEST {
        return Err("long");
    }
    if !request.working_dir.is_dir() {
        return Err("folder");
    }
    let differing = differing(&own, &request.env);
    if differing.iter().any(|name| is_read_at_start(name)) {
        return Err("variable");
    }
    if !can_be_set(&own, &request.env) {
        return Err("odd-variable");
    }
    if kind == Kind::File {
        check_script(&request.working_dir.join(&request.args[0]))?;
    }
    let nothing = OpenFile::from(std::fs::OpenOptions::new().read(true).write(true).open("NUL").map_err(|_| "stream")?);
    // @param fd: a stream's number.
    let stream = |fd| handle(request.open_files.try_fd(fd).unwrap_or(&nothing)).ok_or("stream");
    let streams = [stream(OpenFiles::STDIN_FD)?, stream(OpenFiles::STDOUT_FD)?, stream(OpenFiles::STDERR_FD)?];
    // SAFETY: the handle is open. Python takes the null device for a terminal, and would start its prompt.
    if kind == Kind::Stdin && unsafe { GetFileType(streams[0]) } == FILE_TYPE_CHAR {
        return Err("stdin");
    }
    let text = encode(request).ok_or("text")?;
    let waiter = ready.take(&differing).inspect_err(|_| ready.ask_to_fill())?;
    let given = streams.map(|stream| give(&waiter.child, stream));
    let body = if let [Some(stdin), Some(stdout), Some(stderr)] = given { ask(kind, [stdin, stdout, stderr], &text) } else { None };
    let stop = if request.kill_on_drop { waiter.child.as_handle().try_clone_to_owned().ok().map(Stop) } else { None };
    let (Some(body), true) = (body, stop.is_some() || !request.kill_on_drop) else {
        end(waiter.child);
        ready.ask_to_fill();
        return Err("handles");
    };
    Ok(give_over(ready, waiter, &body, stop, contain))
}

/// Waits for the end of a process that got its command, and tells it. @param handed_over: the process, and whom to tell.
fn wait_for((mut child, tell): HandedOver) {
    let status = child.wait();
    if let Ok(status) = &status {
        note(&format!("ended {}", status.code().unwrap_or_default().cast_unsigned()));
    }
    let _ = tell.send(status);
}

/// Waits until a process that this thread has started gets a command, and then for its end; returns at once if it never will.
/// The thread is there before the command, so that no answer waits for a new one to begin. @param handed_over: brings the process.
fn tell_end(handed_over: &Receiver<HandedOver>) {
    if let Ok(process) = handed_over.recv() {
        wait_for(process);
    }
}

/// Gives a waiting process its command and has its end told; starts no thread on the way. @param ready: those that wait.
/// @param waiter: the process. @param body: the command, from [`ask`]. @param stop: ends the process when the command is dropped. @param contain: as for `run`.
fn give_over(
    ready: &'static Ready,
    waiter: Waiter,
    body: &[u8],
    stop: Option<Stop>,
    contain: impl FnOnce(&Child, Job),
) -> std::io::Result<(ChildProcess, u32)> {
    let Waiter { child, mut stdin, job, ended, .. } = waiter;
    let pid = child.id();
    contain(&child, job);
    note("handed over");
    let sent = stdin.write_all(body);
    drop(stdin);
    ready.ask_to_fill();
    if let Err(e) = sent {
        end(child);
        return Err(std::io::Error::new(e.kind(), format!("the waiting python.exe ended before its command: {e}")));
    }
    let (tell, told) = tokio::sync::oneshot::channel();
    if let Err(SendError(handed_over)) = ended.send((child, tell)) {
        std::thread::spawn(|| wait_for(handed_over));
    }
    let ended = async move {
        let _stop = stop;
        let status = told.await.map_err(std::io::Error::other)??;
        Ok(ExecutionResult::from(Output { status, stdout: Vec::new(), stderr: Vec::new() }))
    };
    Ok((ChildProcess::from_future(ended), pid))
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    use brush_core::processes::ProcessWaitResult;

    use super::{
        Kind, LEAST_FREE, Ready, Site, Waiter, allowed, can_be_set, can_wait, differing, give_over, is_plain, is_read_at_start, kind,
        read_pth, tell_end,
    };
    use crate::job::Job;

    /// What a command's variables have to pass. @param own: those of a waiting process. @param env: the command's.
    fn fits(own: &[(String, String)], env: &[(String, String)]) -> bool {
        !differing(own, env).iter().any(|name| is_read_at_start(name)) && can_be_set(own, env)
    }

    /// @param line: arguments with one space between them.
    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn only_a_program_without_options_before_it_is_handed_over() {
        for (line, expected) in [
            ("", Kind::Stdin),
            ("- a", Kind::Stdin),
            ("x.py -u", Kind::File),
            ("-c code -m", Kind::Code),
            ("-m json.tool -h", Kind::Module),
        ] {
            assert_eq!(kind(&args(line)), Some(expected), "{line}");
        }
        for line in ["-u x.py", "-V", "-c", "-m", "-ccode", "-mjson", "-OO -c x", "--version", "-m pytest", "-m pip list", "/?", "-", "-i"]
        {
            assert!(line == "-" || kind(&args(line)).is_none(), "{line}");
        }
        assert_eq!(kind(&[String::new()]), None);
    }

    #[test]
    fn a_variable_read_at_the_start_must_be_the_same() {
        let own = [("PATH", "a"), ("PYTHONUTF8", "1"), ("EMPTY", "")].map(|(n, v)| (n.to_owned(), v.to_owned()));
        // @param name: a variable. @param value: what it holds.
        let with = |name: &str, value: &str| {
            let mut env: Vec<_> = own.iter().filter(|(n, _)| n != name).cloned().collect();
            env.push((name.to_owned(), value.to_owned()));
            env
        };
        assert!(fits(&own, &own) && fits(&own, &with("PATH", "b")) && fits(&own, &with("NEW", "b")));
        for (name, value) in [("PYTHONUTF8", "0"), ("PythonPath", "x"), ("TZ", "UTC"), ("NEW", ""), ("Path", "b"), ("", "x"), ("=C:", "x")]
        {
            assert!(!fits(&own, &with(name, value)), "{name}={value}");
        }
        assert!(!fits(&own, &own[..1]));
    }

    #[test]
    fn a_script_that_may_be_read_otherwise_from_a_file_is_not_handed_over() {
        assert!(is_plain(b"print(1)") && is_plain(b"# coding: utf-8\nx") && is_plain(b"1\n2\n3\n# coding: latin-1"));
        assert!(!is_plain(b"\xe9") && !is_plain(b"a\0") && !is_plain(b"#!x\n# coding: latin-1\n"));
    }

    #[test]
    fn only_a_comment_in_the_first_two_lines_names_an_encoding() {
        for plain in [
            "import sys; print(sys.stdout.encoding)",
            "x = 1 # coding: latin-1",
            "x = 1\n# coding: latin-1",
            "# coding latin-1",
            "\r\n\r\n# coding: latin-1",
            "\u{feff}# -*- coding: UTF_8 -*-",
        ] {
            assert!(is_plain(plain.as_bytes()), "{plain:?}");
        }
        for other in [
            "\t\x0c# vim: set fileencoding=latin-1 :",
            "# coding, coding:  latin-1",
            "\r\n# coding: latin-1",
            "#\r# coding: latin-1",
            "\u{feff}# coding: latin-1",
            "# coding: utf8x",
        ] {
            assert!(!is_plain(other.as_bytes()), "{other:?}");
        }
    }

    #[test]
    fn a_relative_path_or_a_variable_that_acts_rules_out_waiting() {
        // @param name: the one variable that is set. @param value: what it holds.
        let with = |name: &str, value: &str| can_wait(|asked| (asked == name).then(|| value.to_owned()));
        for (name, value) in
            [("PYTHONPATH", ""), ("PYTHONPATH", "C:\\a;D:/b"), ("PYTHONHOME", "C:\\a"), ("PYTHONVERBOSE", ""), ("HOMEPATH", "\\a")]
        {
            assert!(with(name, value), "{name}={value}");
        }
        for (name, value) in [
            ("PYTHONPATH", "C:\\a;"),
            ("PYTHONPATH", ";C:\\a"),
            ("PYTHONPATH", "C:a"),
            ("PYTHONPATH", "\\a"),
            ("PYTHONHOME", "a"),
            ("PYTHONPYCACHEPREFIX", "a"),
            ("PYTHONVERBOSE", "1"),
        ] {
            assert!(!with(name, value), "{name}={value}");
        }
    }

    #[test]
    fn only_known_code_in_a_pth_file_is_let_through() {
        let (folders, words) = read_pth("\u{feff}# x\r\nwin32 \n\nimport pywin32_bootstrap\nC:\\a".as_bytes()).unwrap();
        assert_eq!((folders, words), (vec!["win32", "C:\\a"], vec!["IMPORT".to_owned(), "PYWIN32_BOOTSTRAP".to_owned()]));
        for line in super::KNOWN_CODE {
            assert!(read_pth(line.as_bytes()).is_some(), "{line}");
        }
        assert!(read_pth(super::KNOWN_CODE[2].as_bytes()).unwrap().1.contains(&"COV_CORE_SOURCE".to_owned()));
        for text in [&b"import os"[..], b"a\x0cimport os", b"import\tos", b"\xe9"] {
            assert!(read_pth(text).is_none(), "{text:?}");
        }
    }

    /// @param count: how many are to wait.
    fn nothing_to_start(count: usize) -> Ready {
        Ready { program: "".into(), count, limit: Duration::ZERO, unfit: false, idle: Default::default(), filler: Default::default() }
    }

    /// Keeps every thread of this process that has not begun yet from beginning, until dropped; Windows was seen to do so for seconds.
    struct NoNewThreads(usize);

    #[link(name = "ntdll")]
    unsafe extern "system" {
        /// @param flags: 0. @param state: may be null. @param cookie: gets what unlocks it.
        fn LdrLockLoaderLock(flags: u32, state: *mut u32, cookie: *mut usize) -> i32;
        /// @param flags: 0. @param cookie: from the lock.
        fn LdrUnlockLoaderLock(flags: u32, cookie: usize) -> i32;
    }

    impl NoNewThreads {
        fn hold() -> Self {
            let mut cookie = 0;
            // SAFETY: the cookie is writable, and the same thread unlocks it.
            assert_eq!(unsafe { LdrLockLoaderLock(0, std::ptr::null_mut(), &raw mut cookie) }, 0);
            Self(cookie)
        }
    }

    impl Drop for NoNewThreads {
        fn drop(&mut self) {
            // SAFETY: the cookie is of the lock that this thread holds.
            unsafe { LdrUnlockLoaderLock(0, self.0) };
        }
    }

    #[test]
    fn a_command_handed_over_is_answered_though_no_new_thread_begins() {
        let ready = nothing_to_start(0);
        let ready: &'static Ready = Box::leak(Box::new(ready));
        let mut command = Command::new("cmd");
        command.args(["/d", "/c", "set /p command= & exit 7"]).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
        let (stdin, job) = (child.stdin.take().unwrap(), Job::new().unwrap());
        job.assign(&child).unwrap();
        let (ended, handed_over) = channel();
        let (sender, receiver) = channel();
        let is_there = sender.clone();
        std::thread::spawn(move || is_there.send(()).map(|()| tell_end(&handed_over)));
        receiver.recv().unwrap();
        let waiter = Waiter { child, stdin, site: Arc::new(Site::read(vec![], vec![], vec![])), shortcut: None, job, ended };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let (held, mut kept) = (NoNewThreads::hold(), None);
        std::thread::spawn(move || sender.send(()));
        let answer = give_over(ready, waiter, b"x\n", None, |_, job| kept = Some(job));
        let answer = runtime.block_on(async { tokio::time::timeout(Duration::from_secs(5), answer.unwrap().0.wait()).await });
        let begun = receiver.try_recv().is_ok();
        drop(held);
        assert!(!begun, "a new thread began, so this shows nothing");
        let Ok(Ok(ProcessWaitResult::Completed(result))) = answer else { panic!("no answer while no new thread begins") };
        assert_eq!(u8::from(result.exit_code), 7);
    }

    #[test]
    fn sixteen_side_by_side_take_no_more_places_than_there_are() {
        let ready = nothing_to_start(3);
        let taken: usize = std::thread::scope(|scope| {
            let all: Vec<_> = (0..16).map(|_| scope.spawn(|| ready.reserve(3).0)).collect();
            all.into_iter().map(|one| one.join().unwrap()).sum()
        });
        let starting = ready.lock().starting;
        assert_eq!((taken, starting, ready.reserve(3).0), (3, 3, 0));
    }

    #[test]
    fn nothing_waits_when_memory_is_short() {
        assert_eq!((allowed(2, LEAST_FREE), allowed(2, LEAST_FREE - 1)), (2, 0));
    }
}
