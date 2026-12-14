//! Windows MSVC linker options for the `lajush` binary (#26 A2/B).
//!
//! Delay-load the system DLLs that a plain `lajush run "true"` never
//! calls, so the loader does not map them (or what they pull in, such
//! as gdi32 behind user32) into either the parent or the worker
//! process at startup. Microsoft: `/DELAYLOAD:dllname` loads the DLL
//! only on the first call to a function in it, and `delayimp.lib`
//! must be linked for the delay-load helper. The same pattern is used
//! by rustup's build.rs for user32/ws2_32 startup delay-loads.
//!
//! Deliberately not delay-loaded: kernel32/ntdll (the delay-load
//! helper itself needs kernel32; ntdll is always present),
//! api-ms-win-core-synch (WaitOnAddress is on the std sync path),
//! advapi32/bcrypt/bcryptprimitives (randomness/security may be
//! called during early startup, so delaying would only move the
//! load). Every DLL listed is an in-box system DLL, so a first call
//! cannot fail to find it on a supported Windows.
//!
//! Link arguments are scoped to the `lajush` binary only
//! (`rustc-link-arg-bin`), so test/bench harnesses that may not
//! import these DLLs do not get unused `/DELAYLOAD` warnings.
//!
//! B (#26): `/STACK:524288,16384` halves the main-thread stack
//! reserve from the MSVC default 1 MiB and pre-commits 16 KiB
//! instead of 4 KiB. Microsoft: reserve is virtual memory, only
//! the commit is initially backed, and a higher commit can save
//! time when the application needs more stack. This affects the
//! main thread (and threads created with the PE default) only:
//! Rust spawned threads get their own 2 MiB stack, and shell tasks
//! run on the blocking pool, not the main thread. Measured as its
//! own stage on top of A2; keep only if f20-2 shows a win and the
//! full Windows test/shim suite stays green (stack overflow on a
//! deep main-thread path would fail there).

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS");
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV");
    if target_os.as_deref() != Ok("windows") || target_env.as_deref() != Ok("msvc") {
        return;
    }
    // winhttp: `fetch` on Windows only. ws2_32: std net / MCP HTTP.
    // user32: keyboard layout / foreground window. version: file
    // version info (update/install). mpr: WNetGetConnectionW (UNC).
    // userenv: profile directory (install).
    for dll in ["winhttp.dll", "ws2_32.dll", "user32.dll", "version.dll", "mpr.dll", "userenv.dll"] {
        println!("cargo::rustc-link-arg-bin=lajush=/DELAYLOAD:{dll}");
    }
    println!("cargo::rustc-link-arg-bin=lajush=delayimp.lib");
    println!("cargo::rustc-link-arg-bin=lajush=/STACK:524288,16384");
}
