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

Supported release platforms are Windows x64 and Linux x86_64. macOS is not supported and no macOS release asset is published; macOS support is outside the product scope, not a known limitation or release gate.
