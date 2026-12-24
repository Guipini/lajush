//! Hands Python commands to processes of the same python.exe that are already running and wait, each for one command.
//! `LAJUSH_PYTHON_READY` names the program; without it, nothing here is used. A command handed over is never run again.

use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::SystemTime;

use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::processes::{ChildProcess, LaunchRequest};
use brush_core::rawbytes;
use brush_core::results::ExecutionResult;
use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_CHAR, GetFileType};
use windows_sys::Win32::System::Console::GetConsoleMode;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

/// What the waiting process runs before anything else, as its `sitecustomize`.
const BOOTSTRAP: &str = include_str!("python_ready.py");

/// With less memory free than this, nothing waits.
const LEAST_FREE: u64 = 2 << 30;

/// Starts that may fail one after the other before no more are tried.
const FAILURES: u32 = 3;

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

/// Modules that start Python as usual for now.
const NOT_YET: [&str; 3] = ["pytest", "py.test", "pip"];

/// The processes that wait, and how to start more.
struct Ready {
    program: PathBuf,
    count: usize,
    idle: Mutex<Idle>,
}

#[derive(Default)]
struct Idle {
    waiting: Vec<Waiter>,
    /// How many more are being started.
    starting: usize,
    /// How many starts have failed since one succeeded.
    failed: u32,
}

/// A process that waits.
struct Waiter {
    child: Child,
    stdin: ChildStdin,
    /// The folders of installed packages, and when each last changed: what is installed later may add to `sys.path`.
    folders: Vec<(PathBuf, Option<SystemTime>)>,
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
        program.is_file().then(|| Ready { program, count, idle: Mutex::default() })
    };
    POOL.get_or_init(from_environment).as_ref()
}

/// When a folder last changed. @param folder: the folder.
fn changed(folder: &Path) -> Option<SystemTime> {
    std::fs::metadata(folder).and_then(|m| m.modified()).ok()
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
    fn start(program: &Path) -> std::io::Result<Self> {
        crate::job::share_hidden_console();
        let mut path = bootstrap()?.into_os_string();
        if let Some(own) = std::env::var_os("PYTHONPATH").filter(|own| !own.is_empty()) {
            path.push(";");
            path.push(own);
        }
        let mut command = Command::new(program);
        command.args(["-m", "lajush_ready"]).env("PYTHONPATH", path).current_dir(std::env::temp_dir());
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        let mut line = Vec::new();
        let read = stdout.map(|out| BufReader::new(out).read_until(b'\n', &mut line));
        let text = String::from_utf8_lossy(&line);
        let mut fields = text.trim_end_matches('\n').split('\0');
        let itself = fields.next() == Some(child.id().to_string().as_str());
        match (read, stdin) {
            (Some(Ok(_)), Some(stdin)) if itself && line.ends_with(b"\n") => {
                let folders = fields.filter(|f| !f.is_empty()).map(|f| (PathBuf::from(f), changed(Path::new(f)))).collect();
                Ok(Self { child, stdin, folders })
            }
            _ => {
                end(child);
                Err(std::io::Error::other("python.exe does not wait"))
            }
        }
    }

    /// Whether a command would find Python in it as a new start gives it.
    fn is_current(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None)) && self.folders.iter().all(|(folder, at)| changed(folder) == *at)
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
        let count = allowed(self.count, free_memory());
        let mut idle = self.lock();
        if count == 0 {
            idle.waiting.drain(..).for_each(|waiter| end(waiter.child));
        }
        while idle.failed < FAILURES && idle.waiting.len() + idle.starting < count {
            idle.starting += 1;
            std::thread::spawn(|| {
                let started = Waiter::start(&self.program);
                let mut idle = self.lock();
                idle.starting -= 1;
                match started {
                    Ok(waiter) => {
                        idle.failed = 0;
                        idle.waiting.push(waiter);
                        drop(idle);
                        note("waiting");
                    }
                    Err(e) => {
                        idle.failed += 1;
                        drop(idle);
                        note(&format!("not started: {e}"));
                    }
                }
            });
        }
    }

    /// One that waits, the longest first.
    fn take(&self) -> Option<Waiter> {
        loop {
            let mut idle = self.lock();
            if idle.waiting.is_empty() {
                return None;
            }
            let mut waiter = idle.waiting.remove(0);
            drop(idle);
            if waiter.is_current() {
                return Some(waiter);
            }
            end(waiter.child);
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

/// Whether a file is a script whose text Python reads the same from memory as from the file. @param text: what it holds.
fn is_plain(text: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(text) else { return false };
    // @param line: a line.
    let is_utf8 = |line: &str| !line.contains("coding") || line.contains("utf-8");
    !text.contains('\0') && text.split(['\n', '\r']).take(3).all(is_utf8)
}

/// Whether what the arguments name is a folder, an archive or a plain script. @param path: the file.
fn is_script(path: &Path) -> bool {
    let Ok(about) = std::fs::metadata(path) else { return false };
    if about.is_dir() {
        return true;
    }
    if !about.is_file() || about.len() > LARGEST_SCRIPT || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pyc")) {
        return false;
    }
    std::fs::read(path).is_ok_and(|text| text.starts_with(b"PK\x03\x04") || is_plain(&text))
}

/// Whether a variable is read while Python starts. @param name: the variable.
fn is_read_at_start(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.starts_with("PYTHON") || AT_START.contains(&name.as_str())
}

/// Whether a waiting process can still be given these variables: those read at the start are the same, and none is newly
/// empty, which the C runtime cannot set. @param own: those it started with. @param env: the command's.
fn fits(own: &[(String, String)], env: &[(String, String)]) -> bool {
    // @param all: variables.
    let at_start = |all: &[(String, String)]| {
        let mut all: Vec<_> = all.iter().filter(|(n, _)| is_read_at_start(n)).map(|(n, v)| (n.to_ascii_uppercase(), v.clone())).collect();
        all.sort();
        all
    };
    // @param name: a variable. @param value: what it holds.
    let is_settable = |(name, value): &(String, String)| {
        !name.is_empty() && !name.contains('=') && (!value.is_empty() || own.iter().any(|(n, v)| n == name && v.is_empty()))
    };
    let mut names: Vec<_> = env.iter().map(|(name, _)| name.to_uppercase()).collect();
    names.sort();
    at_start(own) == at_start(env) && env.iter().all(is_settable) && names.windows(2).all(|pair| pair[0] != pair[1])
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
    let kind = kind(&request.args)?;
    let own: Vec<_> = std::env::vars_os().map(|(n, v)| (n.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())).collect();
    let length: usize = request.args.iter().map(|arg| arg.len() + 3).sum();
    if length > LONGEST
        || !request.working_dir.is_dir()
        || (kind == Kind::File && !is_script(&request.working_dir.join(&request.args[0])))
        || !fits(own.iter().filter(|(n, _)| !n.starts_with('=')).cloned().collect::<Vec<_>>().as_slice(), &request.env)
    {
        return None;
    }
    let nothing = OpenFile::from(std::fs::OpenOptions::new().read(true).write(true).open("NUL").ok()?);
    // @param fd: a stream's number.
    let stream = |fd| handle(request.open_files.try_fd(fd).unwrap_or(&nothing));
    let streams = [stream(OpenFiles::STDIN_FD)?, stream(OpenFiles::STDOUT_FD)?, stream(OpenFiles::STDERR_FD)?];
    // SAFETY: the handle is open. Python takes the null device for a terminal, and would start its prompt.
    if kind == Kind::Stdin && unsafe { GetFileType(streams[0]) } == FILE_TYPE_CHAR {
        return None;
    }
    let Some(waiter) = ready.take() else {
        note("none ready");
        ready.fill();
        return None;
    };
    let given = streams.map(|stream| give(&waiter.child, stream));
    let body = if let [Some(stdin), Some(stdout), Some(stderr)] = given { encode(request, kind, [stdin, stdout, stderr]) } else { None };
    let stop = if request.kill_on_drop { waiter.child.as_handle().try_clone_to_owned().ok().map(Stop) } else { None };
    let (Some(body), true) = (body, stop.is_some() || !request.kill_on_drop) else {
        end(waiter.child);
        ready.fill();
        return None;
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
        return Some(Err(std::io::Error::new(e.kind(), format!("the waiting python.exe ended before its command: {e}"))));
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
    Some(Ok((ChildProcess::from_future(ended), pid)))
}

#[cfg(test)]
mod tests {
    use super::{Kind, LEAST_FREE, allowed, fits, is_plain, kind};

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
    fn nothing_waits_when_memory_is_short() {
        assert_eq!((allowed(2, LEAST_FREE), allowed(2, LEAST_FREE - 1)), (2, 0));
    }
}
