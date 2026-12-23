//! Programs that leave the command that started them, and the process group a command's programs share. On Linux a program whose parent has ended comes to the nearest process above it that takes such programs, else to init, where it goes on for good. On Windows a job object holds everything a command starts, so there is nothing to do.
//! A server takes them: what comes to it is collected as soon as it ends, so that no zombie stays, and is ended with the server. It must not collect the children that some part of lajush started and waits for, so each of those is started through [`spawn`] or [`started`].

use std::process::{Child, Command};

#[cfg(target_os = "linux")]
pub(crate) use linux::{Group, adopt, adopted, came_since, clock, end, end_since, gone, start_of, started};
#[cfg(not(target_os = "linux"))]
pub(crate) use other::{adopted, came_since, clock, end, end_since, gone, start_of, started};

/// Starts a process that the caller waits for. @param command: the process.
pub(crate) fn spawn(command: &mut Command) -> std::io::Result<Child> {
    started(|| command.spawn(), |child| child.as_ref().ok().map(Child::id))
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::ffi::{c_int, c_void};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock, PoisonError, RwLock};
    use std::thread::Thread;
    use std::time::{Duration, Instant};
    use std::{io, ptr};

    use crate::job::{kill_process, process_start_time, send_signal, with_descendants};

    /// The children that a part of lajush waits for, with the time each started.
    static OWN: Mutex<Option<HashMap<u32, Option<u64>>>> = Mutex::new(None);
    /// Read while a child starts that is not among them yet.
    static STARTING: RwLock<()> = RwLock::new(());
    /// Whether programs that lost their parent come to this process.
    static ADOPTS: AtomicBool = AtomicBool::new(false);
    /// The thread that collects them.
    static COLLECTOR: OnceLock<Thread> = OnceLock::new();
    /// How many children are remembered before those that ended are forgotten.
    const REMEMBERED: usize = 1024;
    /// How long programs are given to end by themselves, and then to be gone, once the server ends.
    const TO_END: Duration = Duration::from_millis(500);

    /// Has every program below this process that loses its parent come here, to be collected when it ends. @param after: when to start collecting.
    pub(crate) fn adopt(after: Duration) {
        if ADOPTS.load(Ordering::Acquire) || !crate::job::set_child_subreaper() {
            return;
        }
        ADOPTS.store(true, Ordering::Release);
        let collector = std::thread::Builder::new().name("orphans".to_owned()).stack_size(128 * 1024).spawn(move || {
            std::thread::sleep(after);
            collect()
        });
        if let Ok(collector) = collector {
            let _is_first = COLLECTOR.set(collector.thread().clone());
        }
    }

    /// Runs what starts a child that someone waits for, so that nobody else collects it. @param start: starts it. @param id: its process ID, if it runs.
    pub(crate) fn started<T>(start: impl FnOnce() -> T, id: impl FnOnce(&T) -> Option<u32>) -> T {
        if !ADOPTS.load(Ordering::Acquire) {
            return start();
        }
        let starting = STARTING.read().unwrap_or_else(PoisonError::into_inner);
        let child = start();
        if let Some(pid) = id(&child) {
            let begun = process_start_time(pid);
            let mut own = OWN.lock().unwrap_or_else(PoisonError::into_inner);
            let own = own.get_or_insert_default();
            if own.len() >= REMEMBERED {
                own.retain(|&pid, &mut begun| crate::psub::live(pid, begun));
            }
            own.insert(pid, begun);
        }
        drop(starting);
        if let Some(collector) = COLLECTOR.get() {
            collector.unpark();
        }
        child
    }

    /// When a program started that [`started`] has just seen start. @param pid: its process ID.
    pub(crate) fn start_of(pid: u32) -> Option<u64> {
        let noted = OWN.lock().unwrap_or_else(PoisonError::into_inner).as_ref().and_then(|own| own.get(&pid).copied().flatten());
        noted.or_else(|| process_start_time(pid))
    }

    /// Whether a part of lajush waits for a child. @param pid: the child.
    fn is_own(pid: u32) -> bool {
        let noted = OWN.lock().unwrap_or_else(PoisonError::into_inner).as_ref().and_then(|own| own.get(&pid).copied());
        noted.is_some_and(|begun| begun.is_none() || begun == process_start_time(pid))
    }

    /// The programs that came to this process and have not been collected. The system gives them to its first thread.
    pub(crate) fn adopted() -> Vec<u32> {
        if !ADOPTS.load(Ordering::Acquire) {
            return Vec::new();
        }
        let _none_starts = STARTING.write().unwrap_or_else(PoisonError::into_inner);
        let children = std::fs::read_to_string(format!("/proc/self/task/{}/children", std::process::id())).unwrap_or_default();
        children.split_ascii_whitespace().filter_map(|pid| pid.parse().ok()).filter(|&pid| !is_own(pid)).collect()
    }

    /// The time, as [`process_start_time`] counts it.
    pub(crate) fn clock() -> u64 {
        // SAFETY: the call fills in the time; the other only reads a setting.
        let (now, rate) = unsafe {
            let mut now: libc::timespec = std::mem::zeroed();
            libc::clock_gettime(libc::CLOCK_BOOTTIME, &raw mut now);
            (now, libc::sysconf(libc::_SC_CLK_TCK))
        };
        let rate = u64::try_from(rate).unwrap_or(100);
        now.tv_sec.unsigned_abs() * rate + now.tv_nsec.unsigned_abs() * rate / 1_000_000_000
    }

    /// Whether a program that started at some time or later has come here and still runs. @param begun: the time, from [`clock`].
    pub(crate) fn came_since(begun: u64) -> bool {
        adopted().into_iter().any(|pid| process_start_time(pid).is_some_and(|start| start >= begun) && crate::job::process_alive(pid))
    }

    /// Collects a program that ended, unless some part of lajush waits for it. @param pid: the program. @returns whether it is gone.
    fn reap(pid: u32) -> bool {
        let _none_starts = STARTING.write().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: a plain number, and no status is asked for.
        !is_own(pid) && libc::pid_t::try_from(pid).is_ok_and(|pid| unsafe { libc::waitpid(pid, ptr::null_mut(), libc::WNOHANG) == pid })
    }

    /// Waits for a child that has ended, and leaves it as it is. `None` when there are no children.
    fn an_ended_child() -> Option<u32> {
        loop {
            // SAFETY: an all-zero siginfo_t is valid, and waitid only writes to it.
            let (done, pid) = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let done = libc::waitid(libc::P_ALL, 0, &raw mut info, libc::WEXITED | libc::WNOWAIT);
                (done, info.si_pid())
            };
            if done == 0 {
                return Some(pid.unsigned_abs());
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return None;
            }
        }
    }

    /// Collects what comes here, for good. A child that someone waits for is theirs, and may stand in front of others for as long as they like.
    fn collect() -> ! {
        let (soon, late) = (Duration::from_millis(10), Duration::from_secs(1));
        let (mut last, mut patience) = (0, soon);
        loop {
            match an_ended_child() {
                None => std::thread::park(),
                Some(pid) if reap(pid) => {}
                Some(pid) => {
                    patience = if pid == last { (patience * 2).min(late) } else { soon };
                    last = pid;
                    std::thread::sleep(patience);
                    adopted().into_iter().for_each(|pid| {
                        let _is_gone = reap(pid);
                    });
                }
            }
        }
    }

    /// Waits until a child that is ending has ended, and leaves it as it is: its pipes close first, and what it started comes here last. @param pid: the child.
    pub(crate) fn gone(pid: u32) {
        let begun = Instant::now();
        while begun.elapsed() < TO_END * 4 {
            // SAFETY: an all-zero siginfo_t is valid, and waitid only writes to it.
            let (done, ended) = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let done = libc::waitid(libc::P_PID, pid, &raw mut info, libc::WEXITED | libc::WNOWAIT | libc::WNOHANG);
                (done, info.si_pid() != 0)
            };
            let is_interrupted = done != 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted;
            if ended || done != 0 && !is_interrupted {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Ends the programs that came here, and what they started: asked first, then killed.
    /// The system's list can leave out one that follows a child collected while it is read, so it is read twice.
    pub(crate) fn end() {
        let begun = Instant::now();
        let mut asked = Vec::new();
        while begun.elapsed() < TO_END * 2 {
            let mut left = adopted();
            left.extend(adopted());
            left.sort_unstable();
            left.dedup();
            left.retain(|&pid| crate::job::process_alive(pid));
            if left.is_empty() {
                return;
            }
            let is_late = begun.elapsed() >= TO_END;
            for pid in with_descendants(left) {
                if is_late {
                    kill_process(pid);
                } else if !asked.contains(&pid) {
                    let _may_be_gone = send_signal(pid, libc::SIGTERM.unsigned_abs());
                    asked.push(pid);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Kills the programs that came here since some time, and waits until they are gone: a core that died left them. @param before: what [`adopted`] gave then.
    pub(crate) fn end_since(before: &[u32]) {
        let begun = Instant::now();
        while begun.elapsed() < TO_END {
            let mut new = adopted();
            new.retain(|pid| !before.contains(pid) && crate::job::process_alive(*pid));
            if new.is_empty() {
                return;
            }
            with_descendants(new).into_iter().for_each(kill_process);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The process group that the programs of one command share, so that what one sends to its group (`kill 0`) reaches them and not the server. None of them
    /// leads it, as none does under `bash -c`: the first process of a group may not start a session (`setsid`).
    #[derive(Default)]
    pub(crate) struct Group(Mutex<Seat>);

    /// A group's state.
    #[derive(Default)]
    struct Seat {
        /// Its ID; 0 before the first program.
        id: i32,
        /// The ended process that keeps the group from vanishing while a program is about to join it.
        holder: i32,
        /// How many programs are about to join it.
        joining: u32,
    }

    /// A place in a group, which stands as long as this does.
    pub(crate) struct Place<'a> {
        group: &'a Group,
        /// The group's ID.
        pub(crate) id: i32,
    }

    impl Group {
        /// Makes sure of the group for a program that is about to join it.
        pub(crate) fn enter(&self) -> io::Result<Place<'_>> {
            let mut seat = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if seat.joining == 0 {
                (seat.holder, seat.id) = hold(seat.id)?;
            }
            seat.joining += 1;
            Ok(Place { group: self, id: seat.id })
        }

        /// The group's programs that still run. The system gives no process the ID of a group that has one, so whoever has the ID by now leads another group.
        pub(crate) fn left(&self) -> Vec<u32> {
            let seat = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            // SAFETY: signal 0 only asks whether the group has a process.
            let has_any = seat.id != 0 && unsafe { libc::kill(-seat.id, 0) } == 0;
            if has_any && (seat.joining > 0 || process_start_time(seat.id.unsigned_abs()).is_none()) {
                crate::job::in_groups(&[seat.id])
            } else {
                Vec::new()
            }
        }
    }

    impl Drop for Place<'_> {
        fn drop(&mut self) {
            let mut seat = self.group.0.lock().unwrap_or_else(PoisonError::into_inner);
            seat.joining -= 1;
            if seat.joining == 0 {
                // SAFETY: plain numbers, and no status is asked for. `__WALL`, as the holder tells nobody that it ended.
                unsafe { libc::waitpid(seat.holder, ptr::null_mut(), libc::__WALL) };
            }
        }
    }

    /// Starts a process that joins a group, or leads a new one if that is gone, and has ended when this returns. @param group: the group's ID, or 0.
    /// @returns the process and the group, which stands until the process is waited for.
    fn hold(mut group: i32) -> io::Result<(i32, i32)> {
        /// Runs in the memory of its parent, which waits meanwhile. @param group: where the group's ID stands.
        extern "C" fn join(group: *mut c_void) -> c_int {
            // SAFETY: system calls alone, and a pointer to a number of the waiting parent.
            unsafe {
                let group = group.cast::<i32>();
                if *group == 0 || libc::setpgid(0, *group) != 0 {
                    libc::setpgid(0, 0);
                    *group = libc::getpid();
                }
            }
            0
        }
        let mut stack = [0_u128; 512];
        // SAFETY: the child has this stack for itself until it ends, and the parent goes on only then. No signal handler may run in it.
        let holder = unsafe {
            let (mut all, mut before): (libc::sigset_t, libc::sigset_t) = (std::mem::zeroed(), std::mem::zeroed());
            libc::sigfillset(&raw mut all);
            libc::pthread_sigmask(libc::SIG_BLOCK, &raw const all, &raw mut before);
            let holder =
                libc::clone(join, stack.as_mut_ptr_range().end.cast(), libc::CLONE_VM | libc::CLONE_VFORK, (&raw mut group).cast());
            let failed = io::Error::last_os_error();
            libc::pthread_sigmask(libc::SIG_SETMASK, &raw const before, ptr::null_mut());
            if holder == -1 {
                return Err(failed);
            }
            holder
        };
        Ok((holder, group))
    }
}

#[cfg(not(target_os = "linux"))]
mod other {
    /// Runs what starts a child. @param start: starts it. @param _id: unused.
    pub(crate) fn started<T>(start: impl FnOnce() -> T, _id: impl FnOnce(&T) -> Option<u32>) -> T {
        start()
    }

    /// When a program started. @param pid: its process ID.
    pub(crate) fn start_of(pid: u32) -> Option<u64> {
        crate::job::process_start_time(pid)
    }

    /// The programs that came to this process: none.
    pub(crate) fn adopted() -> Vec<u32> {
        Vec::new()
    }

    /// The time, which only [`came_since`] asks for.
    pub(crate) fn clock() -> u64 {
        0
    }

    /// Whether a program has come here. @param _begun: unused.
    pub(crate) fn came_since(_begun: u64) -> bool {
        false
    }

    /// What a child started does not come here. @param _pid: unused.
    pub(crate) fn gone(_pid: u32) {}

    /// There is nothing to end.
    pub(crate) fn end() {}

    /// There is nothing to end. @param _before: unused.
    pub(crate) fn end_since(_before: &[u32]) {}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::Read;
    use std::process::{Command, Stdio};

    /// A child's pipes close before it has ended.
    #[test]
    fn a_child_that_is_ending_is_waited_for() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec >&-; exec /bin/sleep 0.2"]).stdin(Stdio::null()).stdout(Stdio::piped());
        let mut child = super::spawn(&mut command).unwrap();
        let _none = child.stdout.take().unwrap().read_to_end(&mut Vec::new()).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        super::gone(child.id());
        assert!(child.try_wait().unwrap().is_some());
    }
}
