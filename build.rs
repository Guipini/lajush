//! Windows MSVC delay-load linker options; see docs/architecture.md.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS");
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV");
    if target_os.as_deref() != Ok("windows") || target_env.as_deref() != Ok("msvc") {
        return;
    }
    for dll in ["winhttp.dll", "ws2_32.dll", "version.dll", "mpr.dll", "userenv.dll"] {
        println!("cargo::rustc-link-arg-bin=lajush=/DELAYLOAD:{dll}");
    }
    println!("cargo::rustc-link-arg-bin=lajush=delayimp.lib");
}
