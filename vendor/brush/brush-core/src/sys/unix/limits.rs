//! Limits of processes: the file mask and resource limits.

use std::{
    cell::Cell,
    io,
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::limits::Limit;

/// Whether a shell of this process has set a file mask of its own. Until then every thread has
/// the process's, and nothing needs to be done.
static HAS_OWN_MASKS: AtomicBool = AtomicBool::new(false);

/// The mask the process holds while its threads can't have masks of their own.
static SHARED_MASK: Mutex<Option<u32>> = Mutex::new(None);

thread_local! {
    /// The mask of the calling thread, once it has one of its own.
    static OWN_MASK: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Returns the mode bits that this process's new files lack: those it was started with.
pub(crate) fn process_file_mask() -> u32 {
    static MASK: OnceLock<u32> = OnceLock::new();
    *MASK.get_or_init(|| {
        read_file_mask().unwrap_or_else(|| {
            // Only setting it tells it. A file that another thread makes at that moment has too
            // few permissions, not too many.
            let mask = set_file_mask(0o077);
            set_file_mask(mask);
            mask
        })
    })
}

/// Reads the calling thread's mask, where the system tells it without a change.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn read_file_mask() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/thread-self/status").ok()?;
    let mask = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))?;
    u32::from_str_radix(mask.trim(), 8).ok()
}

/// Reads the calling thread's mask, where the system tells it without a change.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const fn read_file_mask() -> Option<u32> {
    None
}

/// Sets the mask, and returns the one before it.
// `mode_t` is as wide as `u32` on some systems only.
#[allow(
    clippy::cast_possible_truncation,
    clippy::unnecessary_cast,
    clippy::useless_conversion
)]
fn set_file_mask(mask: u32) -> u32 {
    // SAFETY: it takes and returns a number, and can't fail.
    unsafe { libc::umask((mask & 0o777) as libc::mode_t) }.into()
}

/// Gives the calling thread a mask that other threads don't share, if the system lets it.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn part_from_other_threads() -> bool {
    // SAFETY: it takes a number. The thread then has its own working directory, root and mask,
    // the same as before.
    unsafe { libc::unshare(libc::CLONE_FS) == 0 }
}

/// Gives the calling thread a mask that other threads don't share, if the system lets it.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const fn part_from_other_threads() -> bool {
    false
}

/// Runs `work` with a file mask, which the calling thread keeps. No other thread's mask changes
/// that of `work`.
///
/// Where the system doesn't let threads have their own (some sandboxes don't), the process gets
/// it, until one with another mask needs it.
///
/// # Arguments
///
/// * `mask` - The mask; `None` for the process's own.
/// * `work` - What to do.
pub(crate) fn with_file_mask<T>(mask: Option<u32>, work: impl FnOnce() -> T) -> T {
    if mask.is_none() && !HAS_OWN_MASKS.load(Ordering::Acquire) {
        return work();
    }

    // Read before the first change, so that it's what the process was started with.
    let mask = mask.map_or_else(process_file_mask, |mask| {
        process_file_mask();
        mask
    });
    HAS_OWN_MASKS.store(true, Ordering::Release);

    if OWN_MASK.get().is_some() || part_from_other_threads() {
        if OWN_MASK.replace(Some(mask)) != Some(mask) {
            set_file_mask(mask);
        }
        return work();
    }

    let mut held = SHARED_MASK.lock().unwrap_or_else(PoisonError::into_inner);
    if held.replace(mask) != Some(mask) {
        set_file_mask(mask);
    }
    let done = work();
    drop(held);
    done
}

/// The type of a resource's number.
#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "uclibc")))]
type ResourceNumber = libc::__rlimit_resource_t;

/// The type of a resource's number.
#[cfg(not(all(target_os = "linux", any(target_env = "gnu", target_env = "uclibc"))))]
type ResourceNumber = libc::c_int;

/// Returns this process's limit on a resource.
///
/// # Arguments
///
/// * `resource` - The system's number of the resource.
// The numbers are small, and the limits are as wide as `u64` on some systems only.
#[allow(
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::unnecessary_cast
)]
pub(crate) fn process_limit(resource: i32) -> io::Result<Limit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: it writes the limit into a place that lives long enough.
    if unsafe { libc::getrlimit(resource as ResourceNumber, &raw mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let number = |value: libc::rlim_t| {
        if value == libc::RLIM_INFINITY {
            Limit::UNLIMITED
        } else {
            value as u64
        }
    };
    Ok(Limit {
        soft: number(limit.rlim_cur),
        hard: number(limit.rlim_max),
    })
}

/// Sets this process's limit on a resource. It may be called between `fork` and `exec`.
///
/// # Arguments
///
/// * `resource` - The system's number of the resource.
/// * `limit` - The limit.
#[allow(
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    clippy::unnecessary_cast
)]
pub(crate) fn set_process_limit(resource: i32, limit: Limit) -> io::Result<()> {
    let number = |value: u64| {
        if value == Limit::UNLIMITED {
            libc::RLIM_INFINITY
        } else {
            value as libc::rlim_t
        }
    };
    let limit = libc::rlimit {
        rlim_cur: number(limit.soft),
        rlim_max: number(limit.hard),
    };
    // SAFETY: it only reads the limit.
    if unsafe { libc::setrlimit(resource as ResourceNumber, &raw const limit) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Checks whether a process may change its limit on a resource so, by the rules the system has
/// for that: it's asked of one that doesn't exist yet.
///
/// # Arguments
///
/// * `resource` - The system's number of the resource.
/// * `before` - The limit it would have.
/// * `limit` - The limit it would set.
pub(crate) fn check_limit(resource: i32, before: Limit, limit: Limit) -> io::Result<()> {
    if limit.soft > limit.hard {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let is_too_many_files = i64::from(resource) == i64::from(libc::RLIMIT_NOFILE)
        && most_open_files().is_some_and(|most| limit.hard > most);
    if is_too_many_files || (limit.hard > before.hard && !may_raise_limits()) {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    Ok(())
}

/// Returns how many files the system lets a process have open at most.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn most_open_files() -> Option<u64> {
    let most = std::fs::read_to_string("/proc/sys/fs/nr_open").ok()?;
    most.trim().parse().ok()
}

/// Returns how many files the system lets a process have open at most.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const fn most_open_files() -> Option<u64> {
    None
}

/// Returns whether this process may raise hard limits: whether it has `CAP_SYS_RESOURCE` in the
/// first user namespace.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn may_raise_limits() -> bool {
    const SYS_RESOURCE: u32 = 24;
    const FIRST_NAMESPACE: &str = "user:[4026531837]";

    let is_first = std::fs::read_link("/proc/self/ns/user")
        .is_ok_and(|namespace| namespace.as_os_str() == FIRST_NAMESPACE);
    let status = std::fs::read_to_string("/proc/thread-self/status").unwrap_or_default();
    let capabilities = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok());
    is_first && capabilities.is_some_and(|mask| mask >> SYS_RESOURCE & 1 == 1)
}

/// Returns whether this process may raise hard limits.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn may_raise_limits() -> bool {
    nix::unistd::geteuid().is_root()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_threads_mask_is_its_own() {
        let before = process_file_mask();
        let mask_now = || {
            let mask = set_file_mask(0o077);
            set_file_mask(mask);
            mask
        };
        let other = std::thread::spawn(move || {
            assert_eq!(with_file_mask(Some(0o123), mask_now), 0o123);
            // A thread it starts begins with its mask, and has the process's when asked for.
            std::thread::spawn(move || with_file_mask(None, mask_now))
                .join()
                .unwrap()
        });
        assert_eq!(other.join().unwrap(), before);
        assert_eq!(with_file_mask(None, mask_now), before);
        assert_eq!(with_file_mask(Some(0o7), mask_now), 0o7);
        assert_eq!(with_file_mask(None, mask_now), before);
    }

    #[test]
    fn limits_are_checked_as_the_system_does() {
        let is_core = |number: &i32| i64::from(*number) == i64::from(libc::RLIMIT_CORE);
        let resource = (0..32).find(is_core).unwrap();
        let limit = |soft, hard| Limit { soft, hard };
        assert!(check_limit(resource, limit(5, 10), limit(3, 10)).is_ok());
        let refused = check_limit(resource, limit(5, 10), limit(11, 10)).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(
            check_limit(resource, limit(5, 10), limit(5, 11)).is_ok(),
            may_raise_limits()
        );
    }
}
