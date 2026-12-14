# Releases and updates

Releases come in three lanes, `alpha`, `beta` and `release`, built by [`release.yml`](../.github/workflows/release.yml) from a commit CI passed, each with `lajush.exe` (Windows), `lajush-linux-x86_64` (Linux) and `SHA256SUMS`. `lajush --version` names the build: `lajush 0.0.1 (alpha 7, abc1234)`, `(release, …)`, or `(dev)` for a source build.

A release install is versioned. The program on PATH is a launcher (`<prefix>/bin/lajush`, on Windows `lajush.exe`), and each version lives in its own directory under `<prefix>/lib/lajush/<tag>`, with a plain-text file `<prefix>/lib/lajush/current` naming the current tag and `previous` naming the one before it. The launcher reads the pointer and starts the version it names, so every new process is current; a `bash`/`sh` copy beside the launcher, and beside each versioned binary, dispatches through the pointer the same way. A single-file install moves into this layout the first time `lajush install` or `lajush update` runs from it (a `dev` build, and a program not in a `bin` directory, stay single-file).

The MCP server looks for a later release of its own lane at most once an hour (and again each hour it keeps running; `LAJUSH_UPDATE_CHECK_SECS` sets the interval in seconds), checks the download against `SHA256SUMS`, stages it into its version directory, and swaps the pointer to it at once: the swap is atomic, running processes keep their old version, and every new process is the new one. A running relay server picks the new version up at its next request, including after a rollback to a version it served before; `lajush update` does that at once. `lajush update --rollback` puts the previous version back with the same swap (a second rollback goes forward again). A version whose binary does not answer `--version` is never swapped to. `LAJUSH_UPDATE=off` turns updates off. A `dev` build (one not made by `release.yml`) never updates, and `lajush update` says so.

`lajush install` writes the launcher's path into each client's settings, so clients keep launching the current version across updates; `lajush uninstall` takes those entries out again and leaves the install itself on disk (delete `<prefix>/lib/lajush`, the launcher, and the `bash`/`sh` copies beside it to remove it by hand). A single-file install still updates the old way: the download waits beside the program as `lajush.exe.update`, and the next server start puts it in the program's place once no other process runs the same program file.

By default (`LAJUSH_RELAY=off` turns it off), `lajush mcp` is a relay to a core of its own (a child `lajush core`) and moves to an update without a restart: once the pointer names a new version, the next request made while no reply is awaited goes to a new core run from that version's binary; a version that waits already when the relay starts is moved to on the client's first request, and a core that does not answer within `LAJUSH_READY_MS` is passed over. The earlier core stays until the relay ends, so files its replies named stay readable and its background work goes on; answers kept in memory start again, and the client keeps the tool list it read first. `LAJUSH_SHARED=on` comes first.

## v0.0.9 status: fixed, not fixed, and qualified

- Fixed in v0.0.9: awk flush/finalisation errors on the covered redirect
  paths are reported (exit code 2) instead of swallowed; see the
  [v0.0.9 release notes](../release-notes/v0.0.9.md).
- Not fixed in v0.0.9, tracked as known limitations: #21 outer host
  `ENOSPC`/`EPIPE` output failures may still go unreported (high
  priority, first fix planned after v0.0.9); D-2 scheduler starvation;
  awk #15 pipe streaming/`Broken pipe`, #16 fatal cleanup ordering,
  #17 file/pipe same name, #18 closed fd 1 `EBADF`, #19 multibyte
  character field separator in paragraph mode, #20 `BEGINFILE` before
  cannot-open fatal; and the update/relay limitations listed below.
  Issues #15–#21 were closed administratively on 14 Dec 2026 and
  reopened the same day so tracking matches the code; closure was never
  evidence of a fix.
- Qualified, not unconditional: F20-1 startup is a qualified pass;
  F20-2 startup passed its ≤1.50x ratio gate (0.9462x) while the
  absolute ≤5.0 ms target was not met and is not claimed.

Known limitations (update/relay): two processes staging the same release at once both download it (each verifies the checksum, and the first placement wins); a download that keeps growing a little per try retries without an overall limit; the relay does not pick up bytes changed under an unchanged tag (tags name immutable releases); with no pointer the newest staged version is picked by version alone, across lanes; on Windows a child exit code over 255 is reported as 1; stale `current.tmp-<pid>-<n>` files from a crashed pointer write are harmless and left alone; `lajush mcp --http` does not run the server-start update step, so it serves the version it started from until restarted; a refused staged version is probed twice per apply (once in the swap, once to tell a refusal from a failed write); a swap to the version already current still takes the swap lock briefly before returning early; a swap-lock holder that is a zombie still counts as alive (its `/proc` entry exists), so the lock is only stolen once it has been untouched for over 60 s.
