# Architecture

Status: current for v0.0.10
Owner role: Documentation
Review date: 16 December 2026

## Components

- CLI: command parsing, client configuration, update, usage reporting and hook responses.
- Relay: accepts MCP sessions and routes requests to a suitable core, including movement to an updated core.
- Core: owns session state and the shell engine. On selected cold paths, the shell runs in the core process to reduce process-start latency.
- Shell engine: executes bash-compatible command lines, built-ins, pipelines, background work, timeouts, cancellation, output limits and process-tree cleanup.
- Worker and fallback paths: provide process separation for selected CLI and fallback execution paths.
- Installer and updater: verify release checksums, maintain versioned installations, update current and previous pointers and support rollback.

## Design trade-offs

In-process shell execution reduces cold latency and process overhead. The trade-off is reduced crash isolation: a hard crash, abort or self-kill can terminate the containing session and concurrent calls. Worker execution improves isolation at additional process cost.

On Linux the server gives memory back as soon as a command has freed it (unreleased): blocks of 1 MiB and more at once, and smaller ones once 1 MiB of them is free at the end of an arena. The C library would raise its own limit to 64 MB for each arena after the first large block, and a server that had run a few heavy commands held 90 to 240 MB for nothing. That is not only memory: `fork` copies the page tables of all of it, so each program the shell started took 3 to 14 ms where it takes 2.5.

Output handling is part of the architecture. Long output is bounded for agent context while complete output remains available through a named file when truncation occurs. Status, errors and required facts must remain visible.

On Windows MSVC, `build.rs` delay-loads the in-box system DLLs a plain
run never calls (`winhttp.dll` for `fetch`, `ws2_32.dll` for std net
and MCP HTTP, `version.dll` for update/install version info,
`mpr.dll` for UNC paths and `userenv.dll` for the profile directory),
so the loader maps them only on first call; `delayimp.lib` provides
the helper, and the link arguments are scoped to the `lajush` binary
so test harnesses get no unused-delay-load warnings. `kernel32`,
`ntdll`, `api-ms-win-core-synch` and the randomness/security DLLs are
deliberately not delayed: the helper and early startup need them.
The PE delay-import gate in CI checks the exact delay descriptor set.

## Platform boundary

Supported release platforms are Windows x64/arm64 and Linux x86_64/aarch64 (arm64/aarch64 assets from the first release after this change; v0.0.10 is x64/x86_64 only), each built and tested on a native runner, with a glibc 2.35 floor on both Linux architectures. The installer and updater select only the native architecture's asset and refuse any other. macOS is not supported and no macOS release asset is published; macOS support is outside the product scope, not a known limitation or release gate.
