//! Hands Python commands to processes of the same python.exe that are already running and wait, each for one command.
//! `LAJUSH_PYTHON_READY` names the program; without it, nothing here is used. A command handed over is never run again.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::processes::{ChildProcess, LaunchRequest};
use brush_core::rawbytes;
use brush_core::results::ExecutionResult;
use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_TYPE_CHAR, FindClose, FindFirstFileW, GetFileType, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::Console::GetConsoleMode;
use windows_sys::Win32::System::Pipes::PeekNamedPipe;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

/// What the waiting process runs before anything else, as its `sitecustomize`.
const BOOTSTRAP: &str = include_str!("python_ready.py");

/// With less memory free than this, nothing waits.
const LEAST_FREE: u64 = 2 << 30;

/// Starts that may fail one after the other before no more are tried.
const FAILURES: u32 = 3;

/// How often a process is started again because the packages were changing.
const CHANGING: u32 = 20;

/// A longer script, or longer arguments and variables, start Python as usual.
const LARGEST_SCRIPT: u64 = 8 << 20;
const LONGEST: usize = 30_000;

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

/// How a program that Python would import by itself is searched for: the user's own code at the start.
const OWN_CODE: [&str; 2] = ["sitecustomize*", "usercustomize*"];

/// The log line when all processes are in use.
const NONE_READY: &str = "none ready";

/// Modules that start Python as usual for now.
const NOT_YET: [&str; 3] = ["pytest", "py.test", "pip"];

/// The processes that wait, and how to start more.
struct Ready {
    program: PathBuf,
    count: usize,
    /// Whether lajush's own variables rule out that a process waits.
    unfit: bool,
    idle: Mutex<Idle>,
}

#[derive(Default)]
struct Idle {
    waiting: Vec<Waiter>,
    /// How many more are being started.
    starting: usize,
    /// How many starts have failed since one succeeded.
    failed: u32,
    /// Why none waits, if that is known.
    why: Option<&'static str>,
}

/// A process that waits.
struct Waiter {
    child: Child,
    stdin: ChildStdin,
    site: Site,
}

/// What stands at a path: whether it is a folder, and when it last changed.
type Place = Option<(bool, Option<SystemTime>)>;

/// What Python has read of the installed packages while it started.
struct Site {
    /// The folders of packages, and when each last changed: a new file there changes it.
    packages: Vec<(PathBuf, Option<SystemTime>)>,
    /// The `.pth` files, and what each holds.
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
    /// The rest of `sys.path`, and the folders a `.pth` file names that are not there.
    places: Vec<(PathBuf, Place)>,
    /// The words in the code of the `.pth` files, in capitals: each may be a variable it reads.
    words: Vec<String>,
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
        let unfit = !can_wait(|name| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned()));
        program.is_file().then(|| Ready { program, count, unfit, idle: Mutex::default() })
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
    use std::io::Read;
    use std::os::windows::fs::MetadataExt;
    let mut file = std::fs::File::open(path).ok()?;
    let mut text = Vec::new();
    (file.metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_HIDDEN == 0 && file.read_to_end(&mut text).is_ok()).then_some(text)
}

/// Whether a folder holds something named like the user's own code at the start. @param folder: the folder.
fn has_own_code(folder: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    OWN_CODE.iter().any(|name| {
        let pattern: Vec<u16> = folder.join(name).as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: the structure is plain data, for which zeros are valid.
        let mut found: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        // SAFETY: the pattern ends with a zero and the structure is writable.
        let search = unsafe { FindFirstFileW(pattern.as_ptr(), &raw mut found) };
        // SAFETY: the handle is the search's own and is closed once.
        search != INVALID_HANDLE_VALUE && unsafe { FindClose(search) } != 0
    })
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

impl Site {
    /// Reads what Python has just read; none if code of the user's own runs there. @param packages: the folders of packages.
    /// @param path: `sys.path`.
    fn read(packages: Vec<PathBuf>, path: Vec<PathBuf>) -> Option<Self> {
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
        let mut places: Vec<_> = rest.map(|path| (place(&path), path)).map(|(at, path)| (path, at)).collect();
        let mut words = Vec::new();
        for (file, text) in &files {
            let (folders, more) = read_pth(text.as_deref().unwrap_or_default())?;
            words.extend(more);
            let named = folders.into_iter().map(|folder| file.with_file_name("").join(folder));
            places.extend(named.filter(|folder| !folder.exists()).map(|folder| (folder, None)));
        }
        Some(Self { packages, files, places, words })
    }

    /// Whether Python would read the same now. Only a folder that has changed can have got code of the user's own.
    fn is_current(&self) -> bool {
        self.packages.iter().all(|(folder, at)| changed(folder) == *at)
            && self.files.iter().all(|(file, text)| pth(file) == *text)
            && self.places.iter().all(|(path, before)| match (before, place(path)) {
                (Some((true, before)), Some((true, now))) => *before == now || !has_own_code(path),
                (before, now) => *before == now,
            })
    }

    /// Whether something changed since a time, or so shortly before it that the clock of files may be behind. @param time: the time.
    fn changed_since(&self, time: SystemTime) -> bool {
        // @param at: when something changed.
        let late = |at: Option<SystemTime>| at.is_some_and(|at| at + Duration::from_millis(100) > time);
        self.packages.iter().any(|(_, at)| late(*at))
            || self.files.iter().any(|(file, _)| late(changed(file)))
            || self.places.iter().any(|(path, _)| late(std::fs::metadata(path).and_then(|about| about.created()).ok()))
    }
}

/// Whether a process wrote something to a pipe. @param pipe: the pipe.
fn holds_text(pipe: &impl AsRawHandle) -> bool {
    let mut length = 0;
    let none = std::ptr::null_mut();
    // SAFETY: the handle is open and the length writable; the other results are not asked for.
    unsafe { PeekNamedPipe(pipe.as_raw_handle(), none, 0, std::ptr::null_mut(), &raw mut length, std::ptr::null_mut()) != 0 && length > 0 }
}

/// Why a process does not wait.
enum Refusal {
    /// It may, a moment later.
    Changing,
    /// The user's own code runs while Python starts.
    OwnCode,
    Failed(std::io::Error),
}

impl From<std::io::Error> for Refusal {
    /// @param error: what failed.
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error)
    }
}

/// The folder that holds the bootstrap under the name Python looks for.
fn bootstrap() -> std::io::Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut hasher = std::hash::DefaultHasher::new();
    BOOTSTRAP.hash(&mut hasher);
    let folder = std::env::temp_dir().join(format!("lajush-python-ready-{:016x}", hasher.finish()));
    let file = folder.join("sitecustomize.py");
    if !std::fs::read(&file).is_ok_and(|held| held == BOOTSTRAP.as_bytes()) {
        std::fs::create_dir_all(&folder)?;
        let new = folder.join(format!("{}.new", std::process::id()));
        std::fs::write(&new, BOOTSTRAP)?;
        std::fs::rename(&new, &file)?;
    }
    Ok(folder)
}

impl Waiter {
    /// Starts one, in the temporary folder so that it keeps none of the user's, and returns it once it waits. One that starts
    /// another program in its place, as in a virtual environment, gives another ID and is refused. @param program: the python.exe.
    fn start(program: &Path) -> Result<Self, Refusal> {
        crate::job::share_hidden_console();
        let begun = SystemTime::now();
        let mut path = bootstrap()?.into_os_string();
        if let Some(own) = std::env::var_os("PYTHONPATH").filter(|own| !own.is_empty()) {
            path.push(";");
            path.push(own);
        }
        let mut command = Command::new(program);
        command.args(["-m", "lajush_ready"]).env("PYTHONPATH", path).current_dir(std::env::temp_dir());
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        let mut line = Vec::new();
        let read = stdout.map(|out| BufReader::new(out).read_until(b'\n', &mut line));
        let text = String::from_utf8_lossy(&line);
        let mut fields = text.trim_end_matches('\n').split('\0');
        let itself = fields.next() == Some(child.id().to_string().as_str());
        let (Some(Ok(_)), Some(stdin), true, true) = (read, stdin, itself, line.ends_with(b"\n")) else {
            end(child);
            return Err(if text == "site-code\n" { Refusal::OwnCode } else { std::io::Error::other("python.exe does not wait").into() });
        };
        let count = fields.next().and_then(|count| count.parse().ok()).unwrap_or(0);
        let mut packages: Vec<_> = fields.map(PathBuf::from).collect();
        let path = packages.split_off(count.min(packages.len()));
        packages.retain(|folder| !folder.as_os_str().is_empty());
        let site = Site::read(packages, path);
        let printed = child.stderr.take().is_none_or(|err| holds_text(&err));
        match site {
            Some(site) if !printed && !site.changed_since(begun) => Ok(Self { child, stdin, site }),
            site => {
                end(child);
                Err(if site.is_some() && !printed { Refusal::Changing } else { Refusal::OwnCode })
            }
        }
    }

    /// Whether a command would find Python in it as a new start gives it.
    fn is_current(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None)) && self.site.is_current()
    }
}

/// Ends a process that has not been given a command. @param child: the process.
fn end(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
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

    /// Starts as many as are missing, side by side; ends those that wait if memory is short.
    fn fill(&'static self) {
        if self.unfit {
            return;
        }
        let count = allowed(self.count, free_memory());
        let mut idle = self.lock();
        if idle.failed < FAILURES {
            idle.why = (count == 0 && self.count > 0).then_some("memory");
        }
        if count == 0 {
            idle.waiting.drain(..).for_each(|waiter| end(waiter.child));
        }
        while idle.failed < FAILURES && idle.waiting.len() + idle.starting < count {
            idle.starting += 1;
            std::thread::spawn(|| {
                let mut started = Waiter::start(&self.program);
                for _ in 0..CHANGING {
                    if matches!(started, Err(Refusal::Changing)) {
                        std::thread::sleep(Duration::from_millis(100));
                        started = Waiter::start(&self.program);
                    }
                }
                let mut idle = self.lock();
                idle.starting -= 1;
                match started {
                    Ok(waiter) => {
                        idle.failed = 0;
                        idle.waiting.push(waiter);
                        drop(idle);
                        note("waiting");
                    }
                    Err(Refusal::Changing) => {}
                    Err(Refusal::OwnCode) => {
                        idle.failed = FAILURES;
                        idle.why = Some("site-code");
                        drop(idle);
                        note("not started: site-code");
                    }
                    Err(Refusal::Failed(e)) => {
                        idle.failed += 1;
                        if idle.failed >= FAILURES {
                            idle.why = idle.why.or(Some("failed"));
                        }
                        drop(idle);
                        note(&format!("not started: {e}"));
                    }
                }
            });
        }
    }

    /// One that waits, the longest first, or why there is none. @param differing: the variables, in capitals, that the command
    /// does not share with it.
    fn take(&self, differing: &[String]) -> Result<Waiter, &'static str> {
        loop {
            let mut idle = self.lock();
            if idle.waiting.is_empty() {
                return Err(idle.why.unwrap_or(NONE_READY));
            }
            let mut waiter = idle.waiting.remove(0);
            drop(idle);
            if !waiter.is_current() {
                end(waiter.child);
                note("stale");
            } else if waiter.site.words.iter().any(|word| differing.contains(word)) {
                self.lock().waiting.insert(0, waiter);
                return Err("site-variable");
            } else {
                return Ok(waiter);
            }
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
        ready.fill();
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

/// Whether a waiting process can still be given these variables: those read at the start are the same, and none is newly
/// empty, which the C runtime cannot set. @param own: those it started with. @param env: the command's.
fn fits(own: &[(String, String)], env: &[(String, String)]) -> bool {
    // @param name: a variable. @param value: what it holds.
    let is_settable = |(name, value): &(String, String)| {
        !name.is_empty() && !name.contains('=') && (!value.is_empty() || own.iter().any(|(n, v)| n == name && v.is_empty()))
    };
    let mut names: Vec<_> = env.iter().map(|(name, _)| name.to_uppercase()).collect();
    names.sort();
    !differing(own, env).iter().any(|name| is_read_at_start(name))
        && env.iter().all(is_settable)
        && names.windows(2).all(|pair| pair[0] != pair[1])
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

/// The bytes that ask for a command; none if some text cannot be passed on as it is. @param request: the command.
/// @param kind: its kind. @param handles: its streams in the waiting process.
fn encode(request: &LaunchRequest, kind: Kind, handles: [usize; 3]) -> Option<Vec<u8>> {
    let letter = match kind {
        Kind::Code => "c",
        Kind::Module => "m",
        Kind::File => "f",
        Kind::Stdin => "s",
    };
    let mut env: Vec<_> = request.env.iter().collect();
    env.sort_by_key(|(name, _)| name.to_uppercase());
    let head = [letter.to_owned(), handles[0].to_string(), handles[1].to_string(), handles[2].to_string()];
    let place = [request.program.to_str()?.to_owned(), request.working_dir.to_str()?.to_owned(), request.args.len().to_string()];
    let variables = env.into_iter().map(|(name, value)| format!("{name}={value}"));
    let fields: Vec<String> = head.into_iter().chain(place).chain(request.args.iter().cloned()).chain(variables).collect();
    if fields.iter().any(|f| f.contains('\0') || f.len() > LONGEST || rawbytes::lossy(f) != *f) {
        return None;
    }
    let body = fields.join("\0");
    Some([&u32::try_from(body.len()).ok()?.to_le_bytes(), body.as_bytes()].concat())
}

/// Hands a command to a waiting process: it and its ID, or why it failed once handed over; none if Python must be started.
/// @param request: the command. @param contain: takes the process, by its ID, to where the shell's programs are ended together.
pub(crate) fn run(request: &LaunchRequest, contain: impl FnOnce(u32)) -> Option<std::io::Result<(ChildProcess, u32)>> {
    let ready = pool()?;
    if request.program.to_str()?.replace('/', "\\") != ready.program.to_str()?.replace('/', "\\") {
        return None;
    }
    match hand_over(ready, request, contain) {
        Ok(handed_over) => Some(handed_over),
        Err(why) => {
            note(&if why == NONE_READY { why.to_owned() } else { format!("usual {why}") });
            None
        }
    }
}

/// Does what [`run`] says, or gives in a word why Python must be started. @param ready: those that wait.
/// @param request: the command. @param contain: as for `run`.
fn hand_over(
    ready: &'static Ready,
    request: &LaunchRequest,
    contain: impl FnOnce(u32),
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
    if !fits(&own, &request.env) {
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
    let waiter = ready.take(&differing).inspect_err(|_| ready.fill())?;
    let given = streams.map(|stream| give(&waiter.child, stream));
    let body = if let [Some(stdin), Some(stdout), Some(stderr)] = given { encode(request, kind, [stdin, stdout, stderr]) } else { None };
    let stop = if request.kill_on_drop { waiter.child.as_handle().try_clone_to_owned().ok().map(Stop) } else { None };
    let (Some(body), true) = (body, stop.is_some() || !request.kill_on_drop) else {
        end(waiter.child);
        ready.fill();
        return Err("text");
    };
    let Waiter { mut child, mut stdin, .. } = waiter;
    let pid = child.id();
    contain(pid);
    note("handed over");
    let sent = stdin.write_all(&body);
    drop(stdin);
    std::thread::spawn(|| ready.fill());
    if let Err(e) = sent {
        end(child);
        return Ok(Err(std::io::Error::new(e.kind(), format!("the waiting python.exe ended before its command: {e}"))));
    }
    let (tell, told) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let status = child.wait();
        if let Ok(status) = &status {
            note(&format!("ended {}", status.code().unwrap_or_default().cast_unsigned()));
        }
        let _ = tell.send(status);
    });
    let ended = async move {
        let _stop = stop;
        let status = told.await.map_err(std::io::Error::other)??;
        Ok(ExecutionResult::from(Output { status, stdout: Vec::new(), stderr: Vec::new() }))
    };
    Ok(Ok((ChildProcess::from_future(ended), pid)))
}

#[cfg(test)]
mod tests {
    use super::{Kind, LEAST_FREE, allowed, can_wait, fits, is_plain, kind, read_pth};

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

    #[test]
    fn nothing_waits_when_memory_is_short() {
        assert_eq!((allowed(2, LEAST_FREE), allowed(2, LEAST_FREE - 1)), (2, 0));
    }
}
