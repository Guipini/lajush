# Architecture

Status: current for v0.0.10
Owner role: Documentation
Review date: 16 December 2026

## Components

- CLI: command parsing, client configuration, update, usage reporting and hook responses.
- Relay: accepts MCP sessions and routes requests to a suitable core, including movement to an updated core.
- Core: owns session state and the shell engine. On selected cold paths, the shell runs in the core process to reduce process-start latency.
- [Shell engine](engine.md): brush, kept in `vendor/brush`; executes bash-compatible command lines, built-ins, pipelines, background work, timeouts, cancellation, output limits and process-tree cleanup.
- Worker and fallback paths: provide process separation for selected CLI and fallback execution paths.
- Installer and updater: verify release checksums, maintain versioned installations, update current and previous pointers and support rollback.

## Design trade-offs

In-process shell execution reduces cold latency and process overhead. The trade-off is reduced crash isolation: a hard crash, an abort, or a program that kills the server process can terminate the containing session and concurrent calls (the shell's own `kill -9 $$` ends only its command). Worker execution improves isolation at additional process cost.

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

## The MCP server

`lajush mcp` serves two tools, `run` and `run_batch`, over JSON-RPC 2.0 on stdin and stdout, one message per line.

- **Calls run side by side**, each in a session of its own, up to `LAJUSH_MAX_CALLS` commands at once. A call read past that waits in a queue of at most four times as many calls, and one past that is refused with an error at once. A batch holds one place for itself and takes more while they are free, so it never waits on itself.
- **Threads take turns at reading stdin.** The thread that reads a call gives the reader's turn to a waiting thread and then runs the call itself, so no hand-off between threads stands between a request and its command. When no thread is left waiting, a new one starts, so stdin is always read and a cancellation takes effect at once.
- **An end is complete.** A cancelled call gets no reply. When stdin ends, every running call is stopped, queued calls are dropped, and the server exits once those calls have ended, ending the programs they started. A hard crash or abort in a command, or a program that kills the server, ends the whole session with it: the price of running the shell in this process.
- **Sessions stay warm.** Those not in use are kept for the next calls, at most four of them; a further one is shut down, which ends any background work it still held. An engine built anew for each call sent runtimes and shell templates through the allocator, which the soak test measured as steady growth of the memory on Windows.

## Platform boundary

Supported release platforms are Windows x64/arm64 and Linux x86_64/aarch64 (arm64/aarch64 assets from the first release after this change; v0.0.10 is x64/x86_64 only), each built and tested on a native runner, with a glibc 2.35 floor on both Linux architectures. The installer and updater select only the native architecture's asset and refuse any other. macOS is not supported and no macOS release asset is published; macOS support is outside the product scope, not a known limitation or release gate.
