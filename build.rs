//! Windows MSVC linker options for the `lajush` binary (#26 A2/A2b).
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
//! api-ms-win-core-synch (WaitOnAddress is on the std sync path), and
//! bcrypt/bcryptprimitives (randomness may be called during early
//! startup, so delaying would only move the load). A2b adds advapi32:
//! its security/token and SystemFunction036 calls are first exercised
//! by CI smoke tests after the PE delay-import layout check, because
//! mixed-case advapi32/ADVAPI32 import descriptors are a known
//! link-order hazard. Every DLL listed is an in-box system DLL, so a
//! first call cannot fail to find it on a supported Windows.
//!
//! Link arguments are scoped to the `lajush` binary only
//! (`rustc-link-arg-bin`), so test/bench harnesses that may not
//! import these DLLs do not get unused `/DELAYLOAD` warnings.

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
    // userenv: profile directory (install). advapi32: token/security
    // descriptors and SystemFunction036 randomness (A2b).
    for dll in [
        "winhttp.dll",
        "ws2_32.dll",
        "user32.dll",
        "version.dll",
        "mpr.dll",
        "userenv.dll",
        "advapi32.dll",
    ] {
        println!("cargo::rustc-link-arg-bin=lajush=/DELAYLOAD:{dll}");
    }
    println!("cargo::rustc-link-arg-bin=lajush=delayimp.lib");
}
