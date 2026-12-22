//! Ending a single-process run while one of its threads holds the allocator's lock (Linux).
#![cfg(target_os = "linux")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// An allocator with one lock for the whole process, as each of the C library's arenas has.
struct Locked;

/// Held through every allocation and release.
static LOCK: Mutex<()> = Mutex::new(());
/// Set once the ending process has reserved the memory it needs: the last thing it may ask of the allocator.
static RESERVED: AtomicBool = AtomicBool::new(false);
/// Set while a thread holds [`LOCK`] for good.
static HELD: AtomicBool = AtomicBool::new(false);
/// The size that thread asks for.
const STUCK: usize = 123_457;

/// @param flag: what to wait for.
fn wait_for(flag: &AtomicBool) {
    while !flag.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(1));
    }
}

// SAFETY: every call is passed on unchanged to the system's allocator.
unsafe impl GlobalAlloc for Locked {
    /// @param layout: what to allocate.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let held = LOCK.lock();
        while layout.size() == STUCK {
            HELD.store(true, Ordering::Release);
            std::thread::sleep(Duration::from_millis(1));
        }
        // SAFETY: the caller's own promises about `layout`.
        let block = unsafe { System.alloc(layout) };
        drop(held);
        if layout.size() >= 1 << 18 {
            RESERVED.store(true, Ordering::Release);
            wait_for(&HELD);
        }
        block
    }

    /// @param block: what to release. @param layout: how it was allocated.
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        let _held = LOCK.lock();
        // SAFETY: the caller's own promises about both.
        unsafe { System.dealloc(block, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Locked = Locked;

/// Names the role this test's second process plays.
const ROLE: &str = "LAJUSH_TEST_TEARDOWN";

/// The run's other threads are parked wherever they are, so one of them can be inside the allocator: ending the process and its tree must not need it.
#[test]
fn ending_the_process_needs_no_lock_a_parked_thread_holds() {
    if std::env::var_os(ROLE).is_some() {
        assert!(lajush::job::set_child_subreaper());
        let mut program = Command::new("sleep").arg("60").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        eprintln!("program {}", program.id());
        std::thread::spawn(move || program.wait());
        std::thread::spawn(|| {
            wait_for(&RESERVED);
            std::hint::black_box(Vec::<u8>::with_capacity(STUCK))
        });
        lajush::job::end_with_tree(7, &[]);
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture", "ending_the_process_needs_no_lock_a_parked_thread_holds"])
        .env(ROLE, "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= until {
            child.kill().unwrap();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let said = std::io::read_to_string(child.stderr.take().unwrap()).unwrap();
    assert_eq!(status.code(), Some(7), "{status}: {said}");
    let program: u32 = said.split_whitespace().last().expect("its program").parse().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while lajush::job::process_alive(program) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!lajush::job::process_alive(program), "the program it started still runs");
}
