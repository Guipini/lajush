//! Process trees on Unix, standing in for Windows Job Objects
//! ([`crate::job`] there; this file is that module on Unix).
//!
//! A [`Job`] is a session: its first process calls `setsid` before it runs
//! (see [`prepare`]), so it and everything it starts share that session.
//! A process started from it that begins a session of its own (a nested
//! `timeout` does) stays in the job while its parent is there, as a child
//! in a Windows job does. Ending the job sends `SIGKILL` to every such
//! process, found in `/proc`, and to the session's process group. A daemon
//! (whose parent has ended, so it moved to init) leaves the job, as a process
//! that breaks away from a Windows job does.
//!
//! The kill-on-close half of a Windows job is [`watch_parent`]: a process
//! whose parent ends (the server that owned its job) ends its own session.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::Mutex;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The longest a process waiting for a tree to end waits before it looks
/// again; it looks first after [`FIRST_LOOK`], each wait twice the last.
const POLL: Duration = Duration::from_millis(10);

/// The first wait before looking again: a killed process is gone within
/// about this, and a fixed [`POLL`] cost every `lajush run` 10 ms or more.
const FIRST_LOOK: Duration = Duration::from_micros(200);

/// Waits `*pause`, then doubles it, up to [`POLL`].
fn pause(pause: &mut Duration) {
    std::thread::sleep(*pause);
    *pause = (*pause * 2).min(POLL);
}

/// How long [`Job::terminate`] keeps killing what is left of a tree, so
/// processes forked while it ran are caught.
const TERMINATE_FOR: Duration = Duration::from_secs(2);

/// The sessions of the processes assigned to it, ended as one, and when
/// dropped.
pub struct Job {
    /// Each assigned process's session id: that process's own id.
    sessions: Mutex<Vec<i32>>,
    /// Whether dropping the job ends its processes ([`Job::new`]'s do,
    /// [`Job::named`]'s do not).
    kill_on_drop: bool,
}

impl Job {
    /// Creates a job; a process joins it with [`Job::assign`].
    pub fn new() -> io::Result<Self> {
        Ok(Self { sessions: Mutex::new(Vec::new()), kill_on_drop: true })
    }

    /// Puts `child`, started from a command [`prepare`]d for it, and its
    /// session in the job.
    pub fn assign(&self, child: &std::process::Child) -> io::Result<()> {
        self.assign_pid(child.id())
    }

    /// Puts the process `pid` (a session leader of its own) in the job:
    /// for a worker started without executing it again (see
    /// [`crate::session`]'s fork start), which has no `Child` to hand over.
    pub fn assign_pid(&self, pid: u32) -> io::Result<()> {
        let pid = i32::try_from(pid).map_err(io::Error::other)?;
        // SAFETY: plain argument.
        let session = unsafe { libc::getsid(pid) };
        if session != pid {
            return Err(io::Error::other(format!("process {pid} did not start a session of its own")));
        }
        self.ids().push(pid);
        Ok(())
    }

    fn ids(&self) -> std::sync::MutexGuard<'_, Vec<i32>> {
        self.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Kills every process in the job. `exit_code` is not used: a process
    /// ended by `SIGKILL` reports that signal.
    pub fn terminate(&self, _exit_code: u32) -> io::Result<()> {
        let sessions = self.ids().clone();
        for session in sessions {
            end_session(session);
        }
        Ok(())
    }

    /// Stops dropping this job from ending its processes: the processes
    /// leave by themselves (their requests end, or their parent ends).
    /// Only for a job whose processes are known to be leaving already
    /// (see `Worker::release` in [`crate::session`]).
    pub fn disarm(&mut self) -> io::Result<()> {
        self.kill_on_drop = false;
        Ok(())
    }

    /// The ids of the processes in the job that are still running.
    pub fn process_ids(&self) -> io::Result<Vec<u32>> {
        let mut ids = Vec::new();
        for session in self.ids().clone() {
            ids.extend(in_session(session)?);
        }
        Ok(ids)
    }

    /// The number of processes in the job that are still running.
    pub fn active_processes(&self) -> io::Result<u32> {
        Ok(u32::try_from(self.process_ids()?.len()).unwrap_or(u32::MAX))
    }
}

/// The file name of process `pid`'s program, if it can be read: how a
/// job's extra process is told apart from work a command left running
/// (see `Worker::release` in [`crate::session`]).
pub fn image_basename(pid: u32) -> Option<String> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    Some(exe.file_name()?.to_string_lossy().into_owned())
}

/// Whether process `pid` is the Windows console host: never on Unix,
/// where a worker has no console host beside it.
pub fn is_console_host(_pid: u32) -> bool {
    false
}

impl Drop for Job {
    fn drop(&mut self) {
        if self.kill_on_drop {
            let _ = self.terminate(1);
        }
    }
}

impl Job {
    /// A job for one process that joins it itself with [`join_named`] (as
    /// `timeout`'s command does), added with [`Job::adopt`]. Unlike
    /// [`Job::new`]'s, its processes outlive it. `name` is not used: the
    /// process's own id names its session.
    pub fn named(_name: &str) -> io::Result<Self> {
        Ok(Self { sessions: Mutex::new(Vec::new()), kill_on_drop: false })
    }

    /// Adds process `pid`, which joins the job itself ([`join_named`]): its
    /// session and its process group, whether or not it has joined yet.
    pub fn adopt(&self, pid: u32) -> io::Result<()> {
        self.ids().push(i32::try_from(pid).map_err(io::Error::other)?);
        Ok(())
    }

    /// Sends `signal` to every process in the job, once.
    pub fn signal(&self, signal: u32) {
        let Ok(sig) = i32::try_from(signal) else { return };
        let sessions = self.ids().clone();
        for session in sessions {
            // Looked at first, as in `end_session`.
            let tree = in_session(session).unwrap_or_default();
            // SAFETY: plain arguments; a group that is gone gives an error.
            unsafe { libc::kill(-session, sig) };
            for pid in tree {
                // SAFETY: plain arguments.
                unsafe { libc::kill(pid as i32, sig) };
            }
        }
    }
}

/// Whether this process has only its own thread: forking a worker is only
/// safe then. A forked child of a multi-threaded process can deadlock on
/// a lock another thread holds, so the check fails closed (unknown counts
/// as multi-threaded) and the caller falls back to executing the worker.
/// The check itself cannot close the race — a thread could spawn after
/// it — so it is a guard against misuse, not the guarantee: the guarantee
/// is the caller's construction (the CLI's one-shot run, single-threaded).
pub fn single_threaded() -> bool {
    std::fs::read_dir("/proc/self/task").map(|entries| entries.count() <= 1).unwrap_or(false)
}

/// Closes every open descriptor from `first` up, except `keep`: for a
/// forked worker, which must not hold the parent's pipe ends or files
/// (one it kept would hold the frames open forever). The descriptors
/// are listed before any is closed.
pub fn close_fds_except(first: i32, keep: Option<i32>) -> io::Result<()> {
    let mut fds: Vec<i32> = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd")? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && let Ok(fd) = name.parse::<i32>()
            && fd >= first
            && Some(fd) != keep
        {
            fds.push(fd);
        }
    }
    for fd in fds {
        // SAFETY: plain argument; a descriptor already closed gives an error.
        unsafe { libc::close(fd) };
    }
    Ok(())
}

/// Makes this process the first of a session of its own, the job that
/// [`Job::adopt`] names by this process's id. A process that already leads
/// its process group (the shell may start a program so) cannot start a
/// session; the job reaches it and its children through that group.
pub fn join_named(_name: &str) -> io::Result<()> {
    // SAFETY: no preconditions.
    if unsafe { libc::setsid() } == -1 {
        let e = io::Error::last_os_error();
        // SAFETY: no preconditions.
        if e.raw_os_error() != Some(libc::EPERM) || unsafe { libc::getpgid(0) != libc::getpid() } {
            return Err(e);
        }
    }
    Ok(())
}

/// Makes this process the leader of a session of its own, so everything
/// it starts is in that session and can be found by
/// [`own_job_process_ids`] even if it is reparented out of the
/// descendant chain. False when this process already leads its process
/// group and cannot start a session; the caller then falls back to the
/// descendant scan. For the single-process run's containment off
/// Windows (#26 C2), where there is no job to join: the worker gets
/// this isolation from [`prepare`] instead.
pub fn start_own_session() -> bool {
    // SAFETY: no preconditions.
    unsafe { libc::setsid() != -1 }
}

/// Sends `signal` to process `pid`.
pub fn send_signal(pid: u32, signal: u32) -> io::Result<()> {
    let (Ok(pid), Ok(sig)) = (i32::try_from(pid), i32::try_from(signal)) else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    // SAFETY: plain arguments.
    if unsafe { libc::kill(pid, sig) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Makes the process `command` starts the first of a new session, so it
/// can be [`Job::assign`]ed to a job.
pub fn prepare(command: &mut Command) {
    // SAFETY: `setsid` is async-signal-safe, as a `pre_exec` closure must be.
    unsafe {
        command.pre_exec(|| if libc::setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
}

/// Ends this process's whole session once its parent has ended: the
/// server that owned this process's job is gone, and on Windows closing the
/// job would have ended everything in it. Checked every `every`.
pub fn watch_parent(every: Duration) {
    // SAFETY: no preconditions.
    let parent = unsafe { libc::getppid() };
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(every);
            // SAFETY: no preconditions.
            if unsafe { libc::getppid() } != parent {
                // SAFETY: no preconditions.
                end_session(unsafe { libc::getsid(0) });
                std::process::exit(1);
            }
        }
    });
}

/// Kills every process of `session` but this one, again until none is left
/// or [`TERMINATE_FOR`] has passed.
fn end_session(session: i32) {
    // SAFETY: no preconditions.
    let (me, my_group) = unsafe { (libc::getpid(), libc::getpgid(0)) };
    let until = Instant::now() + TERMINATE_FOR;
    // Looked at before anything is killed: a process whose parent dies
    // first moves to init and could no longer be found below the session.
    // Ending the leader first broke this — its nested-session descendants
    // were reparented out of reach before the scan ran — so the scan
    // comes first, and only processes it saw are ended by name (the group
    // kill may also end a process that joined the group after the scan —
    // see `kill_session`).
    let mut left: Vec<u32> = in_session(session).unwrap_or_default().into_iter().filter(|&p| p as i32 != me).collect();
    if left.is_empty() {
        return;
    }
    kill_session(session, my_group, &left);
    // The kills end what the scan saw. Confirm by those pids alone: a
    // signalled process dies within microseconds, so a brief spin
    // usually confirms it, and the clean case costs one scan and a few
    // stat reads — no second scan, no sleep.
    let spin_until = Instant::now() + Duration::from_micros(100);
    loop {
        if left.iter().all(|&pid| pid_gone(pid)) {
            return;
        }
        if Instant::now() >= spin_until {
            break;
        }
        std::hint::spin_loop();
    }
    // One of them may still be alive: sleep, then one bounded rescan, to
    // catch anything created after the first scan or reparented since.
    // What it finds is ended the same way; afterwards the known pids are
    // checked again until they are gone or the deadline passes.
    let mut wait = FIRST_LOOK;
    let mut rescanned = false;
    loop {
        if Instant::now() >= until {
            return;
        }
        pause(&mut wait);
        if left.iter().all(|&pid| pid_gone(pid)) {
            return;
        }
        if !rescanned {
            rescanned = true;
            let again: Vec<u32> = in_session(session).unwrap_or_default().into_iter().filter(|&p| p as i32 != me).collect();
            if again.is_empty() {
                return;
            }
            kill_session(session, my_group, &again);
            left.extend(again.iter().copied());
        }
    }
}

/// Ends the session's first group (unless this process is in it) and
/// every process `pids` names. The named pids are only ones a scan saw
/// while the tree was intact: a leader already ended, whose id may since
/// have been reused by another process, is not among them, so it is never
/// ended by name. The group kill is the exception to "only what the scan
/// saw": it also ends a process that joined the group after the scan —
/// that process is in the session's group, so it is in the job either way.
fn kill_session(session: i32, my_group: i32, pids: &[u32]) {
    // The session's first group at once, unless this process is in it
    // (it would end before the rest).
    if my_group != session {
        // SAFETY: plain arguments; a group that is gone gives an error.
        unsafe { libc::kill(-session, libc::SIGKILL) };
    }
    for &pid in pids {
        // SAFETY: plain arguments.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
}

/// Whether `pid` is gone: no such process, or ended and not yet waited
/// for. A zombie is gone for our purpose — it holds nothing and runs
/// nothing; its parent reaps it. (A pid since reused by another process
/// reads as alive here; the rescan in [`end_session`], which only counts
/// processes below this session, is the arbiter then.)
fn pid_gone(pid: u32) -> bool {
    proc_stat_light(pid).is_none_or(|s| s.zombie)
}

/// One process as `/proc/<pid>/stat` describes it.
struct ProcStat {
    parent: u32,
    group: i32,
    session: i32,
    /// Ended, not yet waited for.
    zombie: bool,
    name: String,
}

/// What the system says of a process. @param pid: its ID.
fn proc_stat(pid: u32) -> Option<ProcStat> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name is in parentheses and may hold spaces or parentheses itself.
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let name = text.get(open + 1..close)?.to_owned();
    let mut rest = text.get(close + 1..)?.split_whitespace();
    let state = rest.next()?;
    let parent = rest.next()?.parse().ok()?;
    let group = rest.next()?.parse().ok()?;
    let session = rest.next()?.parse().ok()?;
    Some(ProcStat { parent, group, session, zombie: state == "Z" || state == "X", name })
}

/// The fields of `/proc/<pid>/stat` the job scan needs: the parent, the
/// session, and whether the process has ended. The name is NOT read: it
/// costs an allocation per process and neither the scan nor the
/// gone-checks use it (see [`proc_stat`] for the full read).
struct ProcStatLight {
    parent: u32,
    group: i32,
    session: i32,
    /// Ended, not yet waited for.
    zombie: bool,
}

/// Light stat fields for `pid` without allocating, or `None` when gone or unreadable.
/// @param pid: process whose stat is read.
fn proc_stat_light(pid: u32) -> Option<ProcStatLight> {
    match proc_stat_checked(pid) {
        StatRead::Parsed(stat) => Some(stat),
        StatRead::Gone | StatRead::Unreadable => None,
    }
}

/// A stat read that tells a gone process from an unreadable one, so the
/// bounded proof can fail closed on the second instead of skipping it.
enum StatRead {
    Parsed(ProcStatLight),
    /// No such process: the stat file is not there.
    Gone,
    /// The stat file exists but cannot be read or parsed.
    Unreadable,
}

/// Reads `pid`'s stat, keeping gone apart from unreadable.
/// @param pid: process whose stat is read.
fn proc_stat_checked(pid: u32) -> StatRead {
    match light_stat(pid) {
        LightStat::Parsed(stat) => StatRead::Parsed(stat),
        LightStat::Gone => StatRead::Gone,
        LightStat::Unreadable => StatRead::Unreadable,
        LightStat::Unparsed => match proc_stat(pid) {
            Some(stat) => {
                StatRead::Parsed(ProcStatLight { parent: stat.parent, group: stat.group, session: stat.session, zombie: stat.zombie })
            }
            None => match std::fs::File::open(format!("/proc/{pid}/stat")) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => StatRead::Gone,
                _ => StatRead::Unreadable,
            },
        },
    }
}

/// How the allocation-free read [`proc_stat_light`] tries first ended.
enum LightStat {
    Parsed(ProcStatLight),
    /// The stat file is not there: no such process, no fallback.
    Gone,
    /// The stat file could not be opened for another reason.
    Unreadable,
    /// The line was read but did not parse: the full read decides.
    Unparsed,
}

/// The allocation-free read [`proc_stat_light`] tries first.
/// @param pid: process whose stat is read.
fn light_stat(pid: u32) -> LightStat {
    use std::io::Read as _;
    use std::os::unix::ffi::OsStrExt;
    // "/proc/<pid>/stat": 6 + up to 10 digits + 5.
    let mut path = [0u8; 24];
    let mut len = 0;
    for &b in b"/proc/" {
        path[len] = b;
        len += 1;
    }
    let mut digits = [0u8; 10];
    let mut n = 0;
    let mut p = pid;
    if p == 0 {
        digits[n] = b'0';
        n += 1;
    }
    while p > 0 {
        digits[n] = b'0' + (p % 10) as u8;
        n += 1;
        p /= 10;
    }
    for i in (0..n).rev() {
        path[len] = digits[i];
        len += 1;
    }
    for &b in b"/stat" {
        path[len] = b;
        len += 1;
    }
    let mut file = match std::fs::File::open(std::path::Path::new(std::ffi::OsStr::from_bytes(&path[..len]))) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return LightStat::Gone,
        Err(_) => return LightStat::Unreadable,
    };
    let mut buf = [0u8; 256];
    let Ok(read) = file.read(&mut buf) else { return LightStat::Unparsed };
    match buf.get(..read).and_then(parse_stat_light) {
        Some(stat) => LightStat::Parsed(stat),
        None => LightStat::Unparsed,
    }
}

/// Parses the fields [`ProcStatLight`] holds: the state, parent, group and session after the name, which is in parentheses and may hold spaces or parentheses itself. Only the fields
/// up to the session are read, so a line cut short after them still parses. @param line: the line of `/proc/<pid>/stat`.
fn parse_stat_light(line: &[u8]) -> Option<ProcStatLight> {
    let close = line.iter().rposition(|&b| b == b')')?;
    // The name's opening parenthesis, as the full read requires one.
    if !line.get(..close)?.contains(&b'(') {
        return None;
    }
    let rest = line.get(close + 1..)?;
    let mut fields = rest.split(|&b| b == b' ' || b == b'\t' || b == b'\n').filter(|t| !t.is_empty());
    let state = fields.next()?;
    let parent = parse_stat_u32(fields.next()?)?;
    let group = parse_stat_i32(fields.next()?)?;
    let session = parse_stat_i32(fields.next()?)?;
    Some(ProcStatLight { parent, group, session, zombie: matches!(state, b"Z" | b"X") })
}

/// The whole number in `bytes`, or `None` when it is not one.
fn parse_stat_u32(bytes: &[u8]) -> Option<u32> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

/// The whole number in `bytes`, or `None` when it is not one.
fn parse_stat_i32(bytes: &[u8]) -> Option<i32> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

/// The ids of every process `/proc` lists.
fn all_pids() -> io::Result<Vec<u32>> {
    Ok(std::fs::read_dir("/proc")?.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok()).collect())
}

/// Children of `pid` from every thread's children file.
/// @param pid: process whose children are listed.
pub(crate) fn child_pids(pid: u32) -> Vec<u32> {
    collect_children(pid, false).unwrap_or_default()
}

/// Children of `pid`, or `None` when any task list cannot be read.
/// @param pid: process whose children are listed.
#[cfg(target_os = "linux")]
fn child_pids_checked(pid: u32) -> Option<Vec<u32>> {
    collect_children(pid, true)
}

/// Appends the pids in one `children` file's `bytes`; `None` fails closed.
/// @param bytes: file contents. @param strict: fail on any bad field. @param children: pids found.
fn parse_children(bytes: &[u8], strict: bool, children: &mut Vec<u32>) -> Option<()> {
    let start = children.len();
    let mut pid: u32 = 0;
    let mut in_field = false;
    let mut valid = true;
    let mut non_ascii = false;
    for &byte in bytes.iter().chain(std::iter::once(&b' ')) {
        if byte.is_ascii_whitespace() {
            if in_field {
                if valid {
                    children.push(pid);
                } else if strict {
                    return None;
                } else if non_ascii {
                    children.truncate(start);
                    return Some(());
                }
            }
            pid = 0;
            in_field = false;
            valid = true;
            non_ascii = false;
        } else {
            in_field = true;
            non_ascii |= !byte.is_ascii();
            match byte.checked_sub(b'0') {
                Some(digit) if digit < 10 => match pid.checked_mul(10) {
                    Some(next) => match next.checked_add(u32::from(digit)) {
                        Some(next) => pid = next,
                        None => valid = false,
                    },
                    None => valid = false,
                },
                _ => valid = false,
            }
        }
    }
    Some(())
}

/// Children of `pid`, reusing one path and buffer; `strict` fails closed on unreadable lists.
/// @param pid: process whose children are listed. @param strict: fail on unreadable lists.
fn collect_children(pid: u32, strict: bool) -> Option<Vec<u32>> {
    use std::io::Read;
    let mut children = Vec::new();
    let mut path = format!("/proc/{pid}/task/");
    let base = path.len();
    let tasks = match std::fs::read_dir(&path) {
        Ok(tasks) => tasks,
        Err(_) if strict => return None,
        Err(_) => return Some(children),
    };
    let mut bytes = Vec::new();
    for task in tasks {
        let task = match task {
            Ok(task) => task,
            Err(_) if strict => return None,
            Err(_) => continue,
        };
        let name = task.file_name();
        let Some(name) = name.to_str() else {
            if strict {
                return None;
            }
            continue;
        };
        path.truncate(base);
        path.push_str(name);
        path.push_str("/children");
        bytes.clear();
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(_) if strict => return None,
            Err(_) => continue,
        };
        if file.read_to_end(&mut bytes).is_err() {
            if strict {
                return None;
            }
            continue;
        }
        parse_children(&bytes, strict, &mut children)?;
    }
    Some(children)
}

/// Marks this process a subreaper for a bounded release proof, if childless; a failed arm removes the mark again.
#[cfg(target_os = "linux")]
pub fn arm_orphan_guard() -> bool {
    let me = std::process::id();
    if !matches!(child_pids_checked(me), Some(children) if children.is_empty()) || !set_child_subreaper() {
        return false;
    }
    if child_subreaper() && matches!(child_pids_checked(me), Some(children) if children.is_empty()) {
        return true;
    }
    clear_child_subreaper();
    false
}

/// Off Linux there is no subreaper mark, so the full scan stays in use.
#[cfg(not(target_os = "linux"))]
pub fn arm_orphan_guard() -> bool {
    false
}

/// Extras already ended and confirmed gone; empty proves alone, `None` is doubt the caller fails closed on.
/// @param worker: worker pid, left stopped. @param baseline: own children to ignore.
#[cfg(target_os = "linux")]
pub fn bounded_extras(worker: u32, baseline: &[u32]) -> Option<Vec<u32>> {
    let me = std::process::id();
    let worker_ok = matches!(proc_stat_checked(worker), StatRead::Parsed(stat) if stat.parent == me && !stat.zombie);
    if worker_ok {
        stop_process(worker);
    }
    let (mut extras, mut complete) = bounded_passes(me, worker, baseline);
    complete &= worker_ok;
    if complete && extras.is_empty() {
        return Some(extras);
    }
    for round in 0..4 {
        kill_processes(&extras);
        if !confirm_extras_gone(me, worker, &extras) {
            complete = false;
            break;
        }
        let (more, sweep_complete) = bounded_passes(me, worker, baseline);
        complete &= sweep_complete;
        let mut fresh: Vec<u32> = Vec::new();
        for pid in more {
            if !extras.contains(&pid) {
                fresh.push(pid);
            }
        }
        if fresh.is_empty() {
            if sweep_complete || round == 3 {
                break;
            }
            std::thread::sleep(FIRST_LOOK);
            continue;
        }
        extras.extend(fresh);
        if round == 3 {
            kill_processes(&extras);
            confirm_extras_gone(me, worker, &extras);
            complete = false;
        }
    }
    complete.then_some(extras)
}

/// Off Linux the bounded proof is unavailable and the caller scans instead.
/// @param _worker: worker pid. @param _baseline: own children to ignore.
#[cfg(not(target_os = "linux"))]
pub fn bounded_extras(_worker: u32, _baseline: &[u32]) -> Option<Vec<u32>> {
    None
}

/// Whether a pass settles the proof: later, no new extra, no death first seen in it.
/// @param pass: pass index. @param grew: new extra named. @param transient: death first seen.
#[cfg(target_os = "linux")]
fn proof_settled(pass: usize, grew: bool, transient: bool) -> bool {
    pass > 0 && !grew && !transient
}

/// Whether `pid` may be reaped here: only this process's zombie orphan, never the worker.
/// @param me: this pid. @param worker: worker pid. @param pid: candidate. @param parent: its parent. @param zombie: it ended.
#[cfg(target_os = "linux")]
fn reapable(me: u32, worker: u32, pid: u32, parent: u32, zombie: bool) -> bool {
    zombie && parent == me && pid != worker && pid != me
}

/// Reaps zombie orphan `pid` if it is still one; true when reaped.
/// @param me: this pid. @param worker: worker pid. @param pid: zombie orphan pid.
#[cfg(target_os = "linux")]
fn reap_zombie_orphan(me: u32, worker: u32, pid: u32) -> bool {
    let StatRead::Parsed(stat) = proc_stat_checked(pid) else { return false };
    if !reapable(me, worker, pid, stat.parent, stat.zombie) {
        return false;
    }
    let Ok(id) = i32::try_from(pid) else { return false };
    let mut status = 0;
    // SAFETY: plain arguments; the zombie pins its exact pid until reaped.
    unsafe { libc::waitpid(id, &mut status, libc::WNOHANG) == id }
}

/// Confirms every extra gone, reaping this process's zombie orphans; unreadable or running is not gone.
/// @param me: this pid. @param worker: worker pid. @param extras: extra pids.
#[cfg(target_os = "linux")]
fn confirm_extras_gone(me: u32, worker: u32, extras: &[u32]) -> bool {
    let until = Instant::now() + TERMINATE_FOR;
    let mut wait = FIRST_LOOK;
    loop {
        let mut gone = true;
        for &pid in extras {
            match proc_stat_checked(pid) {
                StatRead::Gone => {}
                StatRead::Parsed(stat) if stat.zombie => {
                    if reapable(me, worker, pid, stat.parent, stat.zombie) && !reap_zombie_orphan(me, worker, pid) {
                        gone = false;
                    }
                }
                StatRead::Parsed(_) => {
                    kill_process(pid);
                    gone = false;
                }
                StatRead::Unreadable => gone = false,
            }
        }
        if gone {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        pause(&mut wait);
    }
}

/// Bounded passes over the worker tree and orphans; a clean first pass plus clean own recheck also settles.
/// @param me: subreaper pid. @param worker: worker pid. @param baseline: own children to ignore.
#[cfg(target_os = "linux")]
fn bounded_passes(me: u32, worker: u32, baseline: &[u32]) -> (Vec<u32>, bool) {
    let mut extras: Vec<u32> = Vec::new();
    let mut seen_dead: Vec<u32> = Vec::new();
    for pass in 0..4 {
        let before = extras.len();
        let mut transient = false;
        let Some(own_children) = child_pids_checked(me) else {
            return (extras, false);
        };
        let worker_children = match child_pids_checked(worker) {
            Some(children) => children,
            None => match proc_stat_checked(worker) {
                StatRead::Gone => Vec::new(),
                StatRead::Parsed(stat) if stat.zombie => Vec::new(),
                _ => return (extras, false),
            },
        };
        let mut queue: Vec<u32> = worker_children;
        for pid in own_children {
            if pid != worker && !baseline.contains(&pid) {
                queue.push(pid);
            }
        }
        queue.extend(extras.iter().copied());
        let mut expanded: Vec<u32> = Vec::new();
        while let Some(pid) = queue.pop() {
            if pid == me {
                continue;
            }
            if pid == worker {
                continue;
            }
            if baseline.contains(&pid) {
                continue;
            }
            if expanded.contains(&pid) {
                continue;
            }
            expanded.push(pid);
            if !extras.contains(&pid) {
                match proc_stat_checked(pid) {
                    StatRead::Gone => {
                        if !seen_dead.contains(&pid) {
                            seen_dead.push(pid);
                            transient = true;
                        }
                        continue;
                    }
                    StatRead::Unreadable => return (extras, false),
                    StatRead::Parsed(stat) if stat.zombie => {
                        if reapable(me, worker, pid, stat.parent, stat.zombie) {
                            reap_zombie_orphan(me, worker, pid);
                        }
                        if !seen_dead.contains(&pid) {
                            seen_dead.push(pid);
                            transient = true;
                        }
                        continue;
                    }
                    StatRead::Parsed(_) => {}
                }
                if extras.len() >= 8192 {
                    return (extras, false);
                }
                extras.push(pid);
                stop_process(pid);
            }
            match child_pids_checked(pid) {
                Some(children) => queue.extend(children),
                None => match proc_stat_checked(pid) {
                    StatRead::Gone => {
                        if !seen_dead.contains(&pid) {
                            seen_dead.push(pid);
                            transient = true;
                        }
                    }
                    StatRead::Parsed(stat) if stat.zombie => {
                        if reapable(me, worker, pid, stat.parent, stat.zombie) {
                            reap_zombie_orphan(me, worker, pid);
                        }
                        if !seen_dead.contains(&pid) {
                            seen_dead.push(pid);
                            transient = true;
                        }
                    }
                    _ => return (extras, false),
                },
            }
        }
        if proof_settled(pass, extras.len() != before, transient) {
            return (extras, true);
        }
        if pass == 0
            && extras.is_empty()
            && !transient
            && matches!(child_pids_checked(me), Some(own) if clean_recheck(&own, worker, baseline))
        {
            return (extras, true);
        }
    }
    (extras, false)
}

/// Whether a recheck of own children names nothing but the worker and baseline.
/// @param own: own children now. @param worker: worker pid. @param baseline: own children to ignore.
#[cfg(target_os = "linux")]
fn clean_recheck(own: &[u32], worker: u32, baseline: &[u32]) -> bool {
    for pid in own {
        if *pid != worker && !baseline.contains(pid) {
            return false;
        }
    }
    true
}

/// Resumes process `pid` stopped by [`bounded_extras`].
/// @param pid: process to resume.
pub fn resume_process(pid: u32) {
    if let Ok(id) = i32::try_from(pid) {
        // SAFETY: plain arguments.
        unsafe { libc::kill(id, libc::SIGCONT) };
    }
}

/// Ends every process in `pids`.
/// @param pids: processes to end.
pub fn kill_processes(pids: &[u32]) {
    for &pid in pids {
        kill_process(pid);
    }
}

/// Running processes in `session` and their nested-session descendants.
/// @param session: session id whose tree is listed.
fn in_session(session: i32) -> io::Result<Vec<u32>> {
    let mut tree: Vec<(u32, bool)> = Vec::new();
    let mut tree_ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut others: Vec<(u32, u32, bool)> = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(text) = name.to_str() else { continue };
        let Ok(pid) = text.parse::<u32>() else { continue };
        let Some(stat) = proc_stat_light(pid) else { continue };
        if stat.session == session {
            tree.push((pid, stat.zombie));
            tree_ids.insert(pid);
        } else {
            others.push((pid, stat.parent, stat.zombie));
        }
    }
    loop {
        let before = tree.len();
        for &(pid, parent, zombie) in &others {
            if !tree_ids.contains(&pid) && tree_ids.contains(&parent) {
                tree.push((pid, zombie));
                tree_ids.insert(pid);
            }
        }
        if tree.len() == before {
            break;
        }
    }
    let mut ids = Vec::new();
    for (pid, zombie) in tree {
        if !zombie {
            ids.push(pid);
        }
    }
    Ok(ids)
}

/// Ends process `pid` and waits until it has ended. The caller must keep
/// `pid` from being reused (by not yet waiting for its own child).
pub fn terminate_process(pid: u32, _exit_code: u32) -> io::Result<()> {
    let id = i32::try_from(pid).map_err(io::Error::other)?;
    // SAFETY: plain arguments.
    if unsafe { libc::kill(id, libc::SIGKILL) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let mut wait = FIRST_LOOK;
    while proc_stat_light(pid).is_some_and(|s| !s.zombie) {
        pause(&mut wait);
    }
    Ok(())
}

/// Stops process `pid` where it stands (`SIGSTOP`), without waiting: it
/// starts nothing more, and a shell task waiting on it does not wake.
/// Best-effort, for the single-process run's teardown (#26 C2), where the
/// process is about to end and only the order of deaths matters.
pub fn stop_process(pid: u32) {
    if let Ok(id) = i32::try_from(pid) {
        // SAFETY: plain arguments.
        unsafe { libc::kill(id, libc::SIGSTOP) };
    }
}

/// Ends process `pid` (`SIGKILL`), without waiting for it to be reaped:
/// the caller ends this process immediately after, and the descendant's
/// death does not need this process to observe it. Best-effort, as
/// [`stop_process`].
pub fn kill_process(pid: u32) {
    if let Ok(id) = i32::try_from(pid) {
        // SAFETY: plain arguments.
        unsafe { libc::kill(id, libc::SIGKILL) };
    }
}

/// More threads than this process ever runs at once.
#[cfg(target_os = "linux")]
const PARKED_MAX: usize = 4096;

/// The threads [`park_handler`] holds, the first [`PARKED_COUNT`] slots; a slot still 0 is being written.
#[cfg(target_os = "linux")]
static PARKED: [AtomicI32; PARKED_MAX] = [const { AtomicI32::new(0) }; PARKED_MAX];
#[cfg(target_os = "linux")]
static PARKED_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Names the interrupted thread in [`PARKED`] and holds it until the process ends. Only atomics, `gettid` and `pause`, all safe in a signal handler.
/// @param _signal: always `SIGUSR2`.
#[cfg(target_os = "linux")]
extern "C" fn park_handler(_signal: i32) {
    if let Some(slot) = PARKED.get(PARKED_COUNT.fetch_add(1, Ordering::SeqCst)) {
        slot.store(current_tid(), Ordering::SeqCst);
    }
    loop {
        // SAFETY: no preconditions.
        unsafe { libc::pause() };
    }
}

/// Parks every other thread of this process for good, waiting at most a second. Each keeps whatever lock it held, the allocator's among them, so from here on the caller may take none and allocate nothing.
/// Two lists in a row must find them all parked: one that a thread started just before it parked may be missing from the first, never from the second.
#[cfg(target_os = "linux")]
fn park_other_threads() {
    // SAFETY: a zeroed sigaction is valid: no flags, an empty mask.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = park_handler as *const () as usize;
    // SAFETY: a valid action for a signal nothing else here uses.
    unsafe { libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()) };
    let (me, mine) = (std::process::id(), current_tid());
    let until = Instant::now() + Duration::from_secs(1);
    let mut clean = 0;
    while clean < 2 && Instant::now() < until {
        let mut all = true;
        // @param tid: a thread of this process.
        let park = |tid: u32| {
            let Ok(tid) = i32::try_from(tid) else { return };
            for parked in PARKED.iter().take(PARKED_COUNT.load(Ordering::SeqCst)) {
                if parked.load(Ordering::SeqCst) == tid {
                    return;
                }
            }
            if tid != mine {
                all = false;
                // SAFETY: plain arguments; the signal can only reach a thread of this process.
                unsafe { libc::syscall(libc::SYS_tgkill, me, tid, libc::SIGUSR2) };
            }
        };
        if !each_number(c"/proc/self/task", park) {
            return;
        }
        if all {
            clean += 1;
        } else {
            clean = 0;
            std::thread::sleep(Duration::from_micros(200));
        }
    }
}

/// Calls `found` for every entry of `directory` whose name is a whole number, allocating nothing; false when it cannot be read. A `getdents64` record is its inode and offset (8 bytes each), its length (2), its type (1), then its name, ended by a zero byte.
/// @param directory: `/proc` or a task list below it. @param found: called with each number.
#[cfg(target_os = "linux")]
fn each_number(directory: &std::ffi::CStr, mut found: impl FnMut(u32)) -> bool {
    // SAFETY: a valid C string and plain flags.
    let fd = unsafe { libc::open(directory.as_ptr(), libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 {
        return false;
    }
    let mut buffer = [0u8; 8192];
    const LENGTH: usize = 16;
    const NAME: usize = 19;
    let read = loop {
        // SAFETY: the buffer is writable and its length is given.
        let read = unsafe { libc::syscall(libc::SYS_getdents64, fd, buffer.as_mut_ptr(), buffer.len()) };
        let Ok(read) = usize::try_from(read) else { break false };
        let mut records = buffer.get(..read).unwrap_or_default();
        if records.is_empty() {
            break true;
        }
        while let Some(&[low, high]) = records.get(LENGTH..LENGTH + 2) {
            let length = usize::from(u16::from_ne_bytes([low, high]));
            let (Some(record), Some(rest)) = (records.get(NAME..length), records.get(length..)) else { break };
            if let Ok(name) = std::ffi::CStr::from_bytes_until_nul(record)
                && let Some(number) = parse_stat_u32(name.to_bytes())
            {
                found(number);
            }
            records = rest;
        }
    };
    // SAFETY: opened above and not used after this.
    unsafe { libc::close(fd) };
    read
}

/// More processes than one command leaves running.
#[cfg(target_os = "linux")]
const TREE_MAX: usize = 1 << 16;

/// Ends this process with `code`, and every process it started that still runs, however far below it or detached: orphans came to this process ([`set_child_subreaper`]). None of them sees another's end and goes on to its next step: this process's threads are parked first, then each program is stopped after its parent, and only then are they killed. Two scans in a row must find nothing new: a program whose parent ended during the first is below this process in the second.
/// @param code: the exit status. @param spared: processes that were here before the command.
#[cfg(target_os = "linux")]
pub fn end_with_tree(code: i32, spared: &[u32]) -> ! {
    let me = std::process::id();
    let mut tree: Vec<u32> = Vec::with_capacity(TREE_MAX);
    tree.push(me);
    park_other_threads();
    let until = Instant::now() + Duration::from_secs(2);
    let mut clean = 0;
    while clean < 2 && Instant::now() < until {
        let before = tree.len();
        // @param pid: a running process.
        let stop = |pid: u32| {
            let known = tree.contains(&pid) || spared.contains(&pid);
            if !known
                && tree.len() < TREE_MAX
                && let LightStat::Parsed(stat) = light_stat(pid)
                && !stat.zombie
                && tree.contains(&stat.parent)
            {
                stop_process(pid);
                tree.push(pid);
            }
        };
        if !each_number(c"/proc", stop) {
            break;
        }
        clean = if tree.len() == before { clean + 1 } else { 0 };
    }
    for &pid in tree.iter().skip(1) {
        kill_process(pid);
    }
    exit_now(code)
}

/// Off Linux there is no `/proc` to find a tree by.
/// @param code: the exit status. @param _spared: unused.
#[cfg(not(target_os = "linux"))]
pub fn end_with_tree(code: i32, _spared: &[u32]) -> ! {
    exit_now(code)
}

/// Ends this process at once with `code`, running no destructors or exit handlers: either could wait for a lock a parked thread holds.
/// @param code: the exit status.
fn exit_now(code: i32) -> ! {
    // SAFETY: plain argument; _exit never returns.
    unsafe { libc::_exit(code) }
}

/// Whether process `pid` still runs, as `kill(pid, 0)` asks: one this
/// process may not signal counts as running.
pub fn process_alive(pid: u32) -> bool {
    let Ok(id) = i32::try_from(pid) else { return false };
    // SAFETY: signal 0 only checks.
    if unsafe { libc::kill(id, 0) } == 0 {
        return proc_stat_light(pid).is_none_or(|s| !s.zombie);
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Whether the reading end of the pipe `fd` writes into has been closed,
/// asked without writing: Linux marks such a pipe's writing end with an
/// error. False for anything else.
pub fn pipe_reader_gone(fd: RawFd) -> bool {
    let mut poll = libc::pollfd { fd, events: 0, revents: 0 };
    // SAFETY: one valid pollfd; a zero timeout does not wait.
    let ready = unsafe { libc::poll(&raw mut poll, 1, 0) };
    ready == 1 && poll.revents & libc::POLLERR != 0
}

/// Marks this process a child subreaper: a descendant whose parent ends moves to this process instead of init, so a program that detaches itself stays below this process and [`end_with_tree`] finds it.
/// True when the mark took.
#[cfg(target_os = "linux")]
pub fn set_child_subreaper() -> bool {
    // SAFETY: plain arguments; PR_SET_CHILD_SUBREAPER takes the value
    // in the second argument and ignores the rest.
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == 0 }
}

/// Off Linux there is no subreaper mark to take.
#[cfg(not(target_os = "linux"))]
pub fn set_child_subreaper() -> bool {
    false
}

/// Whether this process is marked a child subreaper now.
#[cfg(target_os = "linux")]
fn child_subreaper() -> bool {
    let mut value = 0;
    // SAFETY: plain arguments; the mark is written through the pointer.
    unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut value, 0, 0, 0) == 0 && value == 1 }
}

/// Removes this process's child subreaper mark, for a failed arm: a
/// process that believes the guard is off must not collect orphans.
#[cfg(target_os = "linux")]
fn clear_child_subreaper() {
    // SAFETY: plain arguments, as [`set_child_subreaper`].
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 0, 0, 0, 0) };
}

/// This thread's id.
#[cfg(target_os = "linux")]
pub fn current_tid() -> i32 {
    // SAFETY: plain arguments; gettid cannot fail.
    unsafe { libc::syscall(libc::SYS_gettid) as i32 }
}

/// Off Linux the process id stands in.
#[cfg(not(target_os = "linux"))]
pub fn current_tid() -> i32 {
    std::process::id() as i32
}

/// This thread's id, for naming a thread whose priority may later be
/// lowered (see [`lower_thread_priority`]).
pub fn current_thread_id() -> u64 {
    u64::try_from(current_tid()).unwrap_or_default()
}

/// Lowers a thread to the lowest priority, best-effort: one the MCP core cannot stop, in a process that must live on, then uses only idle processor time instead of starving the calls beside it. It is never raised again: its engine is retired for good.
/// Linux only: `setpriority` names a thread there, and elsewhere a process, where lowering the whole core would be wrong. @param id: the thread.
#[cfg(target_os = "linux")]
pub fn lower_thread_priority(id: u64) {
    if let Ok(id) = u32::try_from(id) {
        // SAFETY: plain arguments; PRIO_PROCESS with a thread id names
        // that thread on Linux.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, id, 19) };
    }
}

/// Off Linux there is no per-thread priority to lower (see the Linux
/// version); a busy shell thread there keeps its priority.
#[cfg(not(target_os = "linux"))]
pub fn lower_thread_priority(_id: u64) {}

/// Process `pid`'s start time in clock ticks since boot (field 22 of `/proc/<pid>/stat`): with the pid it names one process for its whole life, not a later one that reused the id.
/// @param pid: the process.
pub fn process_start_time(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = text.rsplit_once(')').map(|(_, rest)| rest)?;
    // Fields after the name start at field 3 (state); start time is
    // field 22, the twentieth of them.
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// The ids of the running processes in this process's own session.
pub fn own_job_process_ids() -> io::Result<Vec<u32>> {
    // SAFETY: no preconditions.
    in_session(unsafe { libc::getsid(0) })
}

/// Stops `file` from being inherited by programs run later.
pub fn make_uninheritable(file: &impl AsRawFd) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: plain arguments on an open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    // SAFETY: as above.
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether a process other than this one runs the program at `exe`.
pub fn others_running(exe: &std::path::Path) -> io::Result<bool> {
    let me = std::process::id();
    Ok(processes()?.iter().any(|p| p.pid != me && p.image.as_deref().is_some_and(|i| std::path::Path::new(i) == exe)))
}

/// One running process.
pub struct ProcessEntry {
    pub pid: u32,
    pub parent: u32,
    /// The program's name (`bash`).
    pub name: String,
    /// The program's full path, when this process may read it.
    pub image: Option<String>,
}

/// Processes, and every one below them that still runs. @param found: the processes.
pub fn with_descendants(mut found: Vec<u32>) -> Vec<u32> {
    if found.is_empty() {
        return found;
    }
    // @param pid: a process.
    let of = |pid: u32| proc_stat_light(pid).map(|stat| (pid, stat.parent));
    let all: Vec<(u32, u32)> = all_pids().unwrap_or_default().into_iter().filter_map(of).collect();
    let mut looked_at = 0;
    while looked_at < found.len() {
        let parent = found[looked_at];
        looked_at += 1;
        let below: Vec<u32> = all.iter().filter(|(pid, above)| *above == parent && !found.contains(pid)).map(|(pid, _)| *pid).collect();
        found.extend(below);
    }
    found
}

/// The processes of some process groups, those that ended aside. @param groups: the groups' IDs.
pub fn in_groups(groups: &[i32]) -> Vec<u32> {
    // @param pid: a process.
    let is_in = |pid: &u32| proc_stat_light(*pid).is_some_and(|stat| !stat.zombie && groups.contains(&stat.group));
    all_pids().unwrap_or_default().into_iter().filter(is_in).collect()
}

/// The processes left in the groups that some programs led, those that ended aside. An ID that another process has by now names no such group: the
/// system gives none out while a group still has it. @param leaders: the programs, each with the time it started.
pub fn left_in_groups(leaders: &[(u32, Option<u64>)]) -> Vec<u32> {
    // @param pid: the program. @param start: when it started.
    let is_left = |&&(pid, start): &&(u32, Option<u64>)| {
        // SAFETY: signal 0 only asks whether the group has a process.
        let has_any = i32::try_from(pid).is_ok_and(|group| unsafe { libc::kill(-group, 0) } == 0);
        has_any && process_start_time(pid).is_none_or(|now| start == Some(now))
    };
    let groups: Vec<i32> = leaders.iter().filter(is_left).filter_map(|&(pid, _)| i32::try_from(pid).ok()).collect();
    if groups.is_empty() { Vec::new() } else { in_groups(&groups) }
}

/// Leaves the terminal this process was started from, so that no program it starts can ask the person there for anything, or be stopped for trying: one that
/// opens `/dev/tty` is told at once that there is none. The first process of a session keeps it, for the session would lose it too.
pub fn leave_terminal() {
    // SAFETY: plain numbers, and a descriptor that is open.
    unsafe {
        if libc::getsid(0) != libc::getpid()
            && let Ok(terminal) = File::open("/dev/tty")
        {
            libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&terminal), libc::TIOCNOTTY);
        }
    }
}

/// Every running process.
pub fn processes() -> io::Result<Vec<ProcessEntry>> {
    Ok(all_pids()?
        .into_iter()
        .filter_map(|pid| {
            let s = proc_stat(pid)?;
            let image = std::fs::read_link(format!("/proc/{pid}/exe")).ok().map(|p| p.to_string_lossy().into_owned());
            Some(ProcessEntry { pid, parent: s.parent, name: s.name, image })
        })
        .collect())
}

/// A copy of this process's standard input that programs started later
/// inherit, and its number: for a worker to pass on to its commands (see
/// [`crate::worker::STDIN_VAR`]). Closed when the file is dropped.
pub fn inheritable_stdin() -> io::Result<(File, i64)> {
    // SAFETY: plain argument; the result is checked. `dup`'s copy is not
    // closed on exec.
    let fd = unsafe { libc::dup(0) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just made and is owned by the File.
    Ok((unsafe { File::from_raw_fd(fd) }, i64::from(fd)))
}

/// Nothing to do on Unix: a program gets only the descriptors it is given.
pub fn keep_std_handles_private() {}

/// Takes this process's standard input and output for private use and
/// points both at the null device. The returned files are closed on exec,
/// so no program run later holds them open. Standard error is left as it is.
pub fn take_std_streams() -> io::Result<(File, File)> {
    let take = |fd: RawFd| -> io::Result<File> {
        // SAFETY: plain arguments; the result is checked.
        let private = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
        if private == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `private` was just made and is owned by the File.
        Ok(unsafe { File::from_raw_fd(private) })
    };
    let input = take(0)?;
    let output = take(1)?;
    let null = std::fs::OpenOptions::new().read(true).write(true).open("/dev/null")?;
    for fd in [0, 1] {
        // SAFETY: both descriptors are open.
        if unsafe { libc::dup2(null.as_raw_fd(), fd) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((input, output))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn tree(job: &Job) -> std::process::Child {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & sleep 30 & wait"]).stdout(Stdio::null());
        prepare(&mut command);
        let child = command.spawn().unwrap();
        job.assign(&child).unwrap();
        child
    }

    fn wait_for(what: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if what() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn terminate_stops_the_whole_tree() {
        let job = Job::new().unwrap();
        let mut child = tree(&job);
        assert!(wait_for(|| job.active_processes().unwrap() == 3), "sh and both sleeps: {:?}", job.process_ids());
        let ids = job.process_ids().unwrap();
        assert!(ids.contains(&child.id()));
        job.terminate(1).unwrap();
        child.wait().unwrap();
        assert!(wait_for(|| job.active_processes().unwrap() == 0));
        assert!(ids.iter().all(|&p| !process_alive(p) || p == child.id()));
    }

    #[test]
    fn dropping_the_job_stops_the_tree() {
        let job = Job::new().unwrap();
        let mut child = tree(&job);
        assert!(wait_for(|| job.active_processes().unwrap() == 3));
        let ids = job.process_ids().unwrap();
        drop(job);
        child.wait().unwrap();
        assert!(wait_for(|| ids.iter().all(|&p| p == child.id() || !process_alive(p))));
    }

    /// A child that begins a session of its own (as a nested `timeout`
    /// does) stays in the job while its parent is there.
    #[test]
    fn a_nested_session_stays_in_the_job() {
        let job = Job::new().unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", "setsid sleep 30 & wait"]).stdout(Stdio::null());
        prepare(&mut command);
        let mut child = command.spawn().unwrap();
        job.assign(&child).unwrap();
        assert!(wait_for(|| job.active_processes().unwrap() == 2), "sh and its sleep: {:?}", job.process_ids());
        let ids = job.process_ids().unwrap();
        let sleep = *ids.iter().find(|&&p| p != child.id()).unwrap();
        assert!(wait_for(|| proc_stat(sleep).is_some_and(|s| s.session != child.id() as i32)), "the sleep has a session of its own");
        assert!(job.process_ids().unwrap().contains(&sleep), "and is still in the job");
        job.terminate(1).unwrap();
        child.wait().unwrap();
        assert!(wait_for(|| !process_alive(sleep)));
    }

    #[test]
    fn a_process_not_prepared_cannot_be_assigned() {
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        assert!(Job::new().unwrap().assign(&child).is_err());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn processes_are_found_by_their_program() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let image = std::fs::read_link(format!("/proc/{}/exe", child.id())).unwrap();
        assert!(others_running(&image).unwrap());
        assert!(processes().unwrap().iter().any(|p| p.pid == child.id() && p.name == "sleep"));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!others_running(std::path::Path::new("/no/such/program")).unwrap());
    }

    #[test]
    fn a_closed_reader_is_seen_without_writing() {
        let (reader, writer) = std::io::pipe().unwrap();
        assert!(!pipe_reader_gone(writer.as_raw_fd()));
        drop(reader);
        assert!(pipe_reader_gone(writer.as_raw_fd()));
    }

    #[test]
    fn stat_fields_parse_without_the_name() {
        // A name with spaces and parentheses, as a real /proc/<pid>/stat has.
        let line = b"1234 (my prog (x)) S 100 200 300 0 -1 4194304 100 0 0 0 0 0 0 0 20 0 1 0 123456 1000000 100 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0";
        let s = parse_stat_light(line).expect("parses");
        assert_eq!((s.parent, s.session, s.zombie), (100, 300, false));
        let zombie =
            b"1234 (sh) Z 1 1 1 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1 1 1 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0";
        assert!(parse_stat_light(zombie).expect("parses").zombie);
        assert!(parse_stat_light(b"").is_none(), "empty");
        assert!(parse_stat_light(b"1234 (sh) S 1").is_none(), "cut short before the session");
        assert!(parse_stat_light(b"1234 (sh) S one 2 3").is_none(), "not a number");
        assert!(parse_stat_light(b"1234 (sh) S 1 group 3").is_none(), "the group is not a number");
        assert!(parse_stat_light(b"1234 sh) S 1 2 3").is_none(), "no opening parenthesis");
    }

    #[test]
    fn the_light_stat_agrees_with_the_full_one() {
        // On this process itself and its parent: the fields must match.
        for pid in [std::process::id(), std::os::unix::process::parent_id()] {
            let (light, full) = (proc_stat_light(pid).expect("light"), proc_stat(pid).expect("full"));
            assert_eq!((light.parent, light.session, light.zombie), (full.parent, full.session, full.zombie));
        }
        assert!(proc_stat_light(u32::MAX).is_none(), "no such process");
    }

    /// The proof settles only on a later pass with nothing new and no
    /// death first seen in it; growth or a death at the cap is doubt.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_bounded_proof_settles_only_on_a_quiet_later_pass() {
        assert!(!proof_settled(0, false, false), "one pass can miss a hidden sibling");
        assert!(proof_settled(1, false, false), "a quiet later pass settles");
        assert!(!proof_settled(3, true, false), "growth at the cap does not settle");
        assert!(!proof_settled(3, false, true), "a death at the cap does not settle");
    }

    /// A clean recheck names only the worker and baseline children;
    /// any other own child is a leftover the proof must not settle on.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_clean_recheck_names_only_worker_and_baseline() {
        assert!(clean_recheck(&[200], 200, &[]), "worker alone");
        assert!(clean_recheck(&[200, 300], 200, &[300]), "baseline ignored");
        assert!(clean_recheck(&[], 200, &[]), "worker already gone");
        assert!(!clean_recheck(&[200, 300], 200, &[]), "an orphan leftover");
    }

    #[test]
    fn children_fields_parse_or_fail_closed() {
        let mut found = vec![1];
        assert_eq!(parse_children(b" 20 300\n", true, &mut found), Some(()));
        assert_eq!(found, vec![1, 20, 300]);
        assert_eq!(parse_children(b"", true, &mut found), Some(()), "no children");
        assert_eq!(parse_children(b"20 x", true, &mut found), None, "strict bad field");
        assert_eq!(parse_children(b"4294967296", true, &mut found), None, "strict overflow");
        let mut loose = Vec::new();
        assert_eq!(parse_children(b"20 x 30", false, &mut loose), Some(()));
        assert_eq!(loose, vec![20, 30], "loose skips the bad field");
        assert_eq!(parse_children(b"20 \xff 30", false, &mut loose), Some(()));
        assert_eq!(loose, vec![20, 30], "non-UTF-8 drops that file only");
    }

    /// Only this process's zombie orphans are reapable here, by exact
    /// pid; the worker and other processes' zombies never are.
    #[test]
    #[cfg(target_os = "linux")]
    fn only_zombie_orphans_of_this_process_are_reapable() {
        let (me, worker, orphan) = (100, 200, 300);
        assert!(reapable(me, worker, orphan, me, true), "zombie orphan of this process");
        assert!(!reapable(me, worker, worker, me, true), "never the worker");
        assert!(!reapable(me, worker, orphan, worker, true), "not another process's zombie");
        assert!(!reapable(me, worker, orphan, me, false), "not a running orphan");
        assert!(!reapable(me, worker, me, me, true), "never this process");
    }

    /// A gone process reads as gone, not unreadable, so the proof can
    /// tell a race it may pass from a stat it must fail closed on.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_gone_stat_reads_as_gone_not_unreadable() {
        assert!(matches!(proc_stat_checked(u32::MAX), StatRead::Gone), "no such process");
        assert!(matches!(proc_stat_checked(std::process::id()), StatRead::Parsed(_)), "this process");
    }
}
