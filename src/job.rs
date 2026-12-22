//! Windows Job Objects: a process tree that is stopped as one.
//!
//! All of lajush's unsafe Windows calls live here. A [`Job`] kills every
//! process in it when it is terminated or dropped, so a command's children
//! never outlive the worker that ran it, and a worker never outlives the
//! server that owns its job.

use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle};

use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED, ERROR_MORE_DATA, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType, WriteFile};
use windows_sys::Win32::System::Console::{
    GetConsoleCP, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, OpenJobObjectW, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetProcessTimes, INFINITE, OpenProcess, OpenThread, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW,
    SetThreadPriority, THREAD_PRIORITY_IDLE, THREAD_SET_INFORMATION, TerminateProcess, WaitForSingleObject,
};

/// `AllocConsoleWithOptions` (Windows 11 24H2 and later): the options are a mode and two values about showing a window.
type AllocConsoleWithOptions = unsafe extern "system" fn(*const [i32; 3], *mut i32) -> i32;

/// Gives this process one hidden console if it has none, which the programs it starts then share.
/// Without one, Windows makes a new console for each of them, which takes about half a second.
pub(crate) fn share_hidden_console() {
    static SHARED: std::sync::Once = std::sync::Once::new();
    const NO_WINDOW: i32 = 2;
    SHARED.call_once(|| {
        // SAFETY: it takes nothing; 0 means there is no console.
        if unsafe { GetConsoleCP() } != 0 {
            return;
        }
        let kernel32: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        // SAFETY: both names end in a NUL, and kernel32 is never unloaded.
        let found = unsafe { GetProcAddress(GetModuleHandleW(kernel32.as_ptr()), c"AllocConsoleWithOptions".as_ptr().cast()) };
        let Some(found) = found else { return };
        // SAFETY: this is the function's signature wherever it exists.
        let alloc = unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, AllocConsoleWithOptions>(found) };
        let options = [NO_WINDOW, 0, 0];
        let mut result = 0;
        // SAFETY: both pointers are to live values of the types it takes.
        unsafe { alloc(&raw const options, &raw mut result) };
    });
}

/// A kill-on-close job.
pub struct Job(HANDLE);

// SAFETY: a job handle may be used from any thread.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

impl Job {
    /// Creates a job whose processes are killed when it is dropped.
    pub fn new() -> io::Result<Self> {
        // SAFETY: null attributes and name are allowed; the handle is checked.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Self(handle);
        // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION is valid.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` lives across the call and the size matches its type.
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        check(ok)?;
        Ok(job)
    }

    /// Creates a job named `name`, which a process joins with
    /// [`join_named`]. Unlike [`Job::new`]'s, its processes outlive it.
    pub fn named(name: &str) -> io::Result<Self> {
        let name = wide(name);
        // SAFETY: null attributes are allowed, `name` is NUL-terminated and
        // outlives the call; the handle is checked.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    /// Puts `child` (and the processes it starts from now on) in the job.
    pub fn assign(&self, child: &std::process::Child) -> io::Result<()> {
        // SAFETY: both handles are open for the duration of the call.
        check(unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle() as HANDLE) })
    }

    /// Puts process `pid` (and the processes it starts from now on) in the
    /// job: for a program the MCP core's shell started in this process
    /// (see [`crate::psub::Containment`]), where there is no `Child` to
    /// hand over, only the pid the launcher was given. A process that has
    /// already ended, or that broke away from jobs, cannot be put in:
    /// the caller records it and ends it by pid instead.
    pub fn assign_pid(&self, pid: u32) -> io::Result<()> {
        // SAFETY: plain arguments; the handle is checked, then closed once.
        let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both handles are open for the duration of the call.
        let assigned = check(unsafe { AssignProcessToJobObject(self.0, process) });
        // SAFETY: `process` is open until it is closed here, once.
        unsafe { CloseHandle(process) };
        assigned
    }

    /// Puts this process (and the processes it starts from now on) in the
    /// job: the single-process `lajush run` (#26 C2) contains its command's
    /// whole tree this way, as a worker's job contains the worker's. There
    /// is no leaving a job once joined, and dropping this job while this
    /// process is in it would kill this process too (kill-on-close), so the
    /// caller must leak the handle and end the process itself: the
    /// operating system closes the handle as the process ends, and that
    /// close ends everything the command left. A process already in a
    /// job joins this one nested inside it, where the outer job allows.
    pub fn assign_self(&self) -> io::Result<()> {
        // SAFETY: both handles are open for the duration of the call; the
        // current-process pseudo-handle is always valid.
        check(unsafe { AssignProcessToJobObject(self.0, GetCurrentProcess()) })
    }

    /// Kills every process in the job.
    pub fn terminate(&self, exit_code: u32) -> io::Result<()> {
        // SAFETY: the job handle is open.
        check(unsafe { TerminateJobObject(self.0, exit_code) })
    }

    /// Stops dropping this job from ending its processes: the processes
    /// leave by themselves (their requests end, or their parent ends).
    /// Only for a job whose processes are known to be leaving already
    /// (see `Worker::release` in [`crate::session`]).
    pub fn disarm(&mut self) -> io::Result<()> {
        // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION is valid.
        // No `mut`: nothing writes to `info` here (unlike `Job::new`), and
        // an unused `mut` fails clippy with `-D warnings` on Windows.
        let info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        // LimitFlags 0 clears the kill-on-close limit set in `Job::new`.
        // SAFETY: `info` lives across the call and the size matches its type.
        let ok = unsafe {
            SetInformationJobObject(
                self.0,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        check(ok)
    }

    /// The ids of the processes in the job that are still running.
    pub fn process_ids(&self) -> io::Result<Vec<u32>> {
        ids_in(self.0)
    }

    /// The number of processes in the job that are still running.
    pub fn active_processes(&self) -> io::Result<u32> {
        // SAFETY: an all-zero JOBOBJECT_BASIC_ACCOUNTING_INFORMATION is valid.
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is writable and the size matches its type.
        let ok = unsafe {
            QueryInformationJobObject(
                self.0,
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        check(ok)?;
        Ok(info.ActiveProcesses)
    }
}

/// Puts this process, and the processes it starts from now on, in the job
/// named `name` (made by [`Job::named`]).
pub fn join_named(name: &str) -> io::Result<()> {
    // winnt.h's JOB_OBJECT_ASSIGN_PROCESS, not in windows-sys's JobObjects.
    const JOB_OBJECT_ASSIGN_PROCESS: u32 = 1;
    let name = wide(name);
    // SAFETY: `name` is NUL-terminated and outlives the call; the handle is
    // checked, then owned (and closed) by `job`.
    let job = Job(unsafe { OpenJobObjectW(JOB_OBJECT_ASSIGN_PROCESS, 0, name.as_ptr()) });
    if job.0.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both handles are open for the duration of the call.
    check(unsafe { AssignProcessToJobObject(job.0, GetCurrentProcess()) })
}

/// Ends a process and waits until it is gone. One that is ending already refuses a second end with "access denied", even to who may end it: that is no failure.
/// @param pid: the process, whose number the caller keeps from being used anew, as who has not yet waited for a child does. @param exit_code: its status.
pub fn terminate_process(pid: u32, exit_code: u32) -> io::Result<()> {
    // SAFETY: plain arguments; the handle is checked.
    let process = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `process` is open until it is closed below, once.
    let ended = check(unsafe { TerminateProcess(process, exit_code) });
    // SAFETY: as above.
    unsafe {
        WaitForSingleObject(process, INFINITE);
        CloseHandle(process);
    }
    ended.or_else(|e| if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) { Ok(()) } else { Err(e) })
}

/// Whether process `pid` still runs, as `kill(pid, 0)` asks: one this
/// process may not open counts as running.
pub fn process_alive(pid: u32) -> bool {
    // SAFETY: plain arguments; the handle is checked.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        return io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
    }
    // SAFETY: `process` is open until it is closed below, once.
    unsafe {
        let ended = WaitForSingleObject(process, 0) == WAIT_OBJECT_0;
        CloseHandle(process);
        !ended
    }
}

/// Process `pid`'s creation time, as a `FILETIME` count: with the pid it
/// names one process for its whole life, so a pid recorded when a command
/// started and found again at teardown is the same process, not a later
/// one that reused the id.
pub fn process_start_time(pid: u32) -> Option<u64> {
    // SAFETY: plain arguments; the handle is checked, then closed once.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    // SAFETY: all-zero FILETIMEs are valid out parameters.
    let (mut created, mut exited, mut kernel, mut user) =
        unsafe { (std::mem::zeroed(), std::mem::zeroed(), std::mem::zeroed(), std::mem::zeroed()) };
    // SAFETY: `process` is open and the four times are writable.
    let ok = unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) };
    // SAFETY: `process` is open until it is closed here, once.
    unsafe { CloseHandle(process) };
    (ok != 0).then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// This thread's id, for naming a thread whose priority may later be
/// lowered (see [`lower_thread_priority`]).
pub fn current_thread_id() -> u64 {
    // SAFETY: no preconditions.
    u64::from(unsafe { GetCurrentThreadId() })
}

/// Lowers a thread to idle priority, best-effort: one the MCP core cannot stop, in a process that must live on, then uses only idle processor time instead of starving the calls beside it. It is never raised again: its engine is retired for good.
/// @param id: the thread.
pub fn lower_thread_priority(id: u64) {
    let Ok(id) = u32::try_from(id) else { return };
    // SAFETY: plain arguments; the handle is checked, then closed once.
    let thread = unsafe { OpenThread(THREAD_SET_INFORMATION, 0, id) };
    if thread.is_null() {
        return;
    }
    // SAFETY: `thread` is open for the duration of the call.
    unsafe { SetThreadPriority(thread, THREAD_PRIORITY_IDLE) };
    // SAFETY: `thread` is open until it is closed here, once.
    unsafe { CloseHandle(thread) };
}

/// `FilePipeLocalInformation` in `FILE_INFORMATION_CLASS`.
const FILE_PIPE_LOCAL_INFORMATION: i32 = 24;
/// The pipe state once the other end has closed its handle.
const FILE_PIPE_CLOSING_STATE: u32 = 4;
/// Where `NamedPipeState` is among the ten `ULONG`s of
/// `FILE_PIPE_LOCAL_INFORMATION`.
const NAMED_PIPE_STATE: usize = 8;

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationFile(file: HANDLE, status: *mut [usize; 2], info: *mut core::ffi::c_void, length: u32, class: i32) -> i32;
}

/// Whether the reading end of the pipe `handle` writes into has been closed,
/// asked of the pipe without writing to it (a zero-byte write would reach a
/// reader as the end of its input). False for anything that is not a pipe,
/// and when the pipe does not say.
pub fn pipe_reader_gone(handle: std::os::windows::io::RawHandle) -> bool {
    let handle: HANDLE = handle;
    // SAFETY: plain arguments; a handle that is not open makes the call fail.
    if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
        return false;
    }
    let mut info = [0u32; 10];
    let mut status = [0usize; 2];
    // SAFETY: `status` and `info` are writable and as large as the call is told.
    let result = unsafe {
        NtQueryInformationFile(handle, &mut status, (&raw mut info).cast(), size_of_val(&info) as u32, FILE_PIPE_LOCAL_INFORMATION)
    };
    result >= 0 && info[NAMED_PIPE_STATE] == FILE_PIPE_CLOSING_STATE
}

/// `text` as a NUL-terminated UTF-16 string.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// The ids of the running processes in this process's own job: the innermost
/// one when jobs are nested. An error when this process is in no job, as the
/// documentation does not say what the query returns then.
pub fn own_job_process_ids() -> io::Result<Vec<u32>> {
    let mut in_job = 0;
    // SAFETY: the pseudo-handle is always valid; a null job asks about any job.
    check(unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) })?;
    if in_job == 0 {
        return Err(io::Error::other("this process is in no job"));
    }
    // A null job handle means the calling process's job.
    ids_in(std::ptr::null_mut())
}

/// The ids of the running processes in `job`.
fn ids_in(job: HANDLE) -> io::Result<Vec<u32>> {
    // The list is two u32 counts, then one usize per process.
    let header = 8usize.div_ceil(size_of::<usize>());
    let mut room = 32usize;
    loop {
        let mut buf = vec![0usize; header + room];
        // SAFETY: `buf` is writable, usize-aligned and as long as stated.
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                buf.as_mut_ptr().cast(),
                (buf.len() * size_of::<usize>()) as u32,
                std::ptr::null_mut(),
            )
        };
        // SAFETY: the buffer starts with the list's header.
        let list = unsafe { &*buf.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
        let (assigned, listed) = (list.NumberOfAssignedProcesses as usize, list.NumberOfProcessIdsInList as usize);
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_MORE_DATA as i32) && assigned > room {
                room = assigned + 8;
                continue;
            }
            return Err(err);
        }
        return Ok(buf[header..header + listed].iter().map(|&id| id as u32).collect());
    }
}

/// Turns a Win32 BOOL result into an `io::Result`.
fn check(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value and closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// Stops `handle` from being inherited by processes started later.
pub fn make_uninheritable(handle: &impl AsRawHandle) -> io::Result<()> {
    // SAFETY: the handle is open for the duration of the call.
    check(unsafe { SetHandleInformation(handle.as_raw_handle() as HANDLE, HANDLE_FLAG_INHERIT, 0) })
}

/// Whether a process other than this one runs the program at `exe` (compared
/// without case). A process whose program cannot be read (another user's, a
/// protected one) does not count.
pub fn others_running(exe: &std::path::Path) -> io::Result<bool> {
    let exe = exe.as_os_str().to_string_lossy().to_lowercase();
    // SAFETY: no preconditions; the snapshot handle is closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: no preconditions.
    let me = unsafe { GetCurrentProcessId() };
    // SAFETY: PROCESSENTRY32W is plain data, valid when zeroed.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut found = false;
    // SAFETY: the snapshot is open and `entry` is a PROCESSENTRY32W with its size set.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more && !found {
        if entry.th32ProcessID != me {
            found = image_of(entry.th32ProcessID).is_some_and(|image| image.to_lowercase() == exe);
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: the snapshot is open and closed once.
    unsafe { CloseHandle(snapshot) };
    Ok(found)
}

/// One running process, as a snapshot lists it.
pub struct ProcessEntry {
    pub pid: u32,
    pub parent: u32,
    /// The program's file name (`cmd.exe`).
    pub name: String,
    /// The program's full path, when this process may read it.
    pub image: Option<String>,
}

/// Every running process, in the order the snapshot lists them.
pub fn processes() -> io::Result<Vec<ProcessEntry>> {
    // SAFETY: no preconditions; the snapshot handle is closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: PROCESSENTRY32W is plain data, valid when zeroed.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut out = Vec::new();
    // SAFETY: the snapshot is open and `entry` is a PROCESSENTRY32W with its size set.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more {
        let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        out.push(ProcessEntry {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            name: String::from_utf16_lossy(&entry.szExeFile[..len]),
            image: image_of(entry.th32ProcessID),
        });
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: the snapshot is open and closed once.
    unsafe { CloseHandle(snapshot) };
    Ok(out)
}

/// The file name of process `pid`'s program (`conhost.exe`), if it can
/// be read: how a job's extra process is told apart from work a command
/// left running (see `Worker::release` in [`crate::session`]).
pub fn image_basename(pid: u32) -> Option<String> {
    let image = image_of(pid)?;
    Some(image.rsplit(['\\', '/']).next().unwrap_or(&image).to_string())
}

/// Windows jobs list their processes directly; no orphan guard is armed.
pub fn arm_orphan_guard() -> bool {
    false
}

/// Windows has no bounded proof and never arms the guard, so the caller lists the job instead.
/// @param _worker: worker pid. @param _baseline: own children to ignore.
pub fn bounded_extras(_worker: u32, _baseline: &[u32]) -> Option<Vec<u32>> {
    None
}

/// Nothing is stopped by a bounded proof on Windows, so nothing resumes.
/// @param _pid: process to resume.
pub fn resume_process(_pid: u32) {}

/// Ends every process in `pids`.
/// @param pids: processes to end.
pub fn kill_processes(pids: &[u32]) {
    for &pid in pids {
        let _ = terminate_process(pid, 1);
    }
}

/// Whether process `pid` is the Windows console host itself: its image
/// is `%SystemRoot%\System32\conhost.exe`, not merely a program with
/// that name. A console worker started `CREATE_NO_WINDOW` has this
/// process in its job, serving its hidden console; it leaves when the
/// worker does. Anything unreadable is not the console host.
pub fn is_console_host(pid: u32) -> bool {
    let Some(image) = image_of(pid) else { return false };
    let Some(root) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("windir")) else { return false };
    let expected = format!("{}\\System32\\conhost.exe", root.to_string_lossy().trim_end_matches('\\'));
    image.eq_ignore_ascii_case(&expected)
}

/// The full path of process `pid`'s program, if it can be read.
fn image_of(pid: u32) -> Option<String> {
    // SAFETY: no preconditions; a null result is checked.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    // SAFETY: the process handle is open; `buf` holds `len` units.
    let ok = unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) };
    // SAFETY: the handle is open and closed once.
    unsafe { CloseHandle(process) };
    (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
}

/// Stops this process's standard input, output and error from being inherited
/// by processes started later, as a forked Unix child holds only the
/// descriptors it is given: a program started with other streams
/// (`sleep 9 >/dev/null 2>&1 &`) no longer keeps this process's own output
/// open after this process ends. A program given one of these streams still gets it: the
/// standard library hands each child an inheritable copy of its own. A handle
/// that cannot change stays inheritable, as before.
pub fn keep_std_handles_private() {
    let _ = make_uninheritable(&io::stdin());
    let _ = make_uninheritable(&io::stdout());
    let _ = make_uninheritable(&io::stderr());
}

/// Writes `bytes` to standard error in one call, without the standard
/// library's stderr lock: diagnostics from a thread of a single-process
/// `lajush run` (#26 C2) must not wait on that lock, which the waiting
/// thread holds for the whole run — a trace mark that waited on it held
/// the shell build until the ready deadline and the run failed with 125
/// (observed on Windows CI, and in all 30 traced f20-2 runs at f25b43c).
/// Best-effort: a partial write or an error drops the rest, as the Unix
/// trace write does.
pub fn write_stderr_direct(bytes: &[u8]) {
    // SAFETY: GetStdHandle has no preconditions.
    let handle = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return;
    }
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    // SAFETY: `handle` is the standard error slot and `bytes` outlives
    // the call; a synchronous handle needs no overlapped structure.
    unsafe { WriteFile(handle, bytes.as_ptr(), len, std::ptr::null_mut(), std::ptr::null_mut()) };
}

/// A copy of this process's standard input that processes started later
/// inherit, and its handle as a number: for a worker to pass on to its
/// commands (see [`crate::worker::STDIN_VAR`]). Closed when the file is
/// dropped.
pub fn inheritable_stdin() -> io::Result<(File, i64)> {
    // SAFETY: GetStdHandle has no preconditions.
    let original = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if original.is_null() || original == INVALID_HANDLE_VALUE {
        return Err(io::Error::new(io::ErrorKind::NotFound, "there is no standard input"));
    }
    let mut copy: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo-handle and `original` are valid; `copy` is writable.
    check(unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(me, original, me, &mut copy, 0, 1, DUPLICATE_SAME_ACCESS)
    })?;
    // SAFETY: `copy` was just made and is owned by the File from here on.
    Ok((unsafe { File::from_raw_handle(copy as _) }, copy as usize as i64))
}

/// Takes this process's standard input and output for private use and
/// points both standard slots at the null device.
///
/// The returned files are not inheritable, so no process started later holds
/// them open: when this process ends, the peer sees the streams end even if
/// a background child lives on. Anything that still writes to standard
/// output (a stray print, a child given this process's stdout) goes to the
/// null device. Standard error is left as it is.
pub fn take_std_streams() -> io::Result<(File, File)> {
    let nul = std::fs::OpenOptions::new().read(true).write(true).open("NUL")?;
    // Kept open for the life of the process: it becomes both standard slots.
    let nul = nul.into_raw_handle() as HANDLE;
    let input = take_std(STD_INPUT_HANDLE, nul)?;
    let output = take_std(STD_OUTPUT_HANDLE, nul)?;
    Ok((input, output))
}

/// Moves standard slot `which` into a private handle, then `nul` into the
/// slot, then closes the original: the slot never holds a closed handle.
fn take_std(which: STD_HANDLE, nul: HANDLE) -> io::Result<File> {
    // SAFETY: GetStdHandle has no preconditions.
    let original = unsafe { GetStdHandle(which) };
    if original.is_null() || original == INVALID_HANDLE_VALUE {
        return Err(io::Error::new(io::ErrorKind::NotFound, "a standard stream is missing"));
    }
    let mut private: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo-handle and `original` are valid; `private` is writable.
    check(unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(me, original, me, &mut private, 0, 0, DUPLICATE_SAME_ACCESS)
    })?;
    // SAFETY: `private` was just created and is owned by the File from here on.
    let file = unsafe { File::from_raw_handle(private as _) };
    // SAFETY: `nul` is an open handle that is never closed.
    check(unsafe { SetStdHandle(which, nul) })?;
    // SAFETY: the slot no longer names `original`, and nothing else owns it.
    unsafe { CloseHandle(original) };
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    #[test]
    fn processes_are_found_by_their_program() {
        let cmd = std::env::var("ComSpec").unwrap();
        let mut child = Command::new(&cmd).args(["/c", "ping -n 30 127.0.0.1 >nul"]).stdout(Stdio::null()).spawn().unwrap();
        // ComSpec's case may differ from the image name Windows reports.
        assert!(others_running(std::path::Path::new(&cmd.to_uppercase())).unwrap());
        let _ = child.kill();
        let _ = child.wait();
        assert!(!others_running(&std::env::temp_dir().join("lajush_no_such_program.exe")).unwrap());
    }

    /// `cmd` that waits at a gate (a line on stdin), then runs a few-second
    /// `ping` and writes `file`: a small process tree that starts nothing
    /// until the test releases it.
    fn gated_tree(file: &std::path::Path) -> std::process::Child {
        Command::new("cmd")
            .args(["/c", &format!("set /p gate= & ping -n 4 127.0.0.1 >nul & echo late> \"{}\"", file.display())])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// Opens the gate by closing the child's stdin.
    fn release(child: &mut std::process::Child) {
        drop(child.stdin.take());
    }

    /// Polls until the job holds at least `n` processes, under a deadline.
    fn wait_for_processes(job: &Job, n: u32) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if job.active_processes().unwrap() >= n {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn temp_file(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("lajush_job_{name}_{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn wait_exit(child: &mut std::process::Child) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn terminate_stops_the_whole_tree() {
        let file = temp_file("terminate");
        let job = Job::new().unwrap();
        let mut child = gated_tree(&file);
        job.assign(&child).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(job.active_processes().unwrap(), 1, "the gate holds: only cmd runs before release");
        release(&mut child);
        assert!(wait_for_processes(&job, 2), "cmd and ping are both in the job");
        job.terminate(1).unwrap();
        assert!(wait_exit(&mut child));
        std::thread::sleep(Duration::from_secs(5));
        assert!(!file.exists(), "nothing in the tree ran on after terminate");
        assert_eq!(job.active_processes().unwrap(), 0);
    }

    #[test]
    fn process_ids_lists_the_tree() {
        let file = temp_file("ids");
        let job = Job::new().unwrap();
        assert_eq!(job.process_ids().unwrap(), Vec::<u32>::new());
        let mut child = gated_tree(&file);
        job.assign(&child).unwrap();
        assert_eq!(job.process_ids().unwrap(), vec![child.id()]);
        release(&mut child);
        assert!(wait_for_processes(&job, 2));
        let ids = job.process_ids().unwrap();
        assert!(ids.len() >= 2 && ids.contains(&child.id()), "{ids:?}");
        job.terminate(1).unwrap();
        assert!(wait_exit(&mut child));
    }

    #[test]
    fn process_ids_grows_past_its_first_guess() {
        let job = Job::new().unwrap();
        let mut children: Vec<_> = (0..40).map(|i| gated_tree(&temp_file(&format!("many{i}")))).collect();
        for c in &children {
            job.assign(c).unwrap();
        }
        let mut ids = job.process_ids().unwrap();
        ids.sort_unstable();
        let mut expected: Vec<u32> = children.iter().map(|c| c.id()).collect();
        expected.sort_unstable();
        assert_eq!(ids, expected);
        job.terminate(1).unwrap();
        for c in &mut children {
            assert!(wait_exit(c));
        }
    }

    #[test]
    fn dropping_the_job_stops_the_tree() {
        let file = temp_file("drop");
        let mut child = gated_tree(&file);
        let job = Job::new().unwrap();
        job.assign(&child).unwrap();
        release(&mut child);
        assert!(wait_for_processes(&job, 2));
        drop(job);
        assert!(wait_exit(&mut child));
        std::thread::sleep(Duration::from_secs(5));
        assert!(!file.exists());
    }

    #[test]
    fn a_handle_can_be_made_uninheritable() {
        use windows_sys::Win32::Foundation::GetHandleInformation;
        let path = temp_file("inherit");
        let f = std::fs::File::create(&path).unwrap();
        let h = f.as_raw_handle() as HANDLE;
        let flags = || {
            let mut v = 0u32;
            // SAFETY: the handle is open and `v` is writable.
            assert_ne!(unsafe { GetHandleInformation(h, &mut v) }, 0);
            v & HANDLE_FLAG_INHERIT
        };
        // SAFETY: the handle is open.
        assert_ne!(unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) }, 0);
        assert_eq!(flags(), HANDLE_FLAG_INHERIT, "made inheritable for the test");
        make_uninheritable(&f).unwrap();
        assert_eq!(flags(), 0);
        drop(f);
        let _ = std::fs::remove_file(path);
    }
}
