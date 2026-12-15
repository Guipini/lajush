# Releases and updates

Releases come in three lanes, `alpha`, `beta` and `release`, built by [`release.yml`](../.github/workflows/release.yml) from a commit CI passed, each with `lajush.exe` (Windows), `lajush-linux-x86_64` (Linux), the one-line installers `install.sh` and `install.ps1`, and `SHA256SUMS` covering all four files. There is no macOS asset; macOS is not supported and `install.sh` refuses there. `lajush --version` names the build: `lajush 0.0.1 (alpha 7, abc1234)`, `(release, …)`, or `(dev)` for a source build.

A release install is versioned. The program on PATH is a launcher (`<prefix>/bin/lajush`, on Windows `lajush.exe`), and each version lives in its own directory under `<prefix>/lib/lajush/<tag>`, with a plain-text file `<prefix>/lib/lajush/current` naming the current tag and `previous` naming the one before it. The launcher reads the pointer and starts the version it names, so every new process is current; a `bash`/`sh` copy beside the launcher, and beside each versioned binary, dispatches through the pointer the same way. A single-file install moves into this layout the first time `lajush install` or `lajush update` runs from it (a `dev` build, and a program not in a `bin` directory, stay single-file).

The MCP server looks for a later release of its own lane at most once an hour (and again each hour it keeps running; `LAJUSH_UPDATE_CHECK_SECS` sets the interval in seconds), checks the download against `SHA256SUMS`, stages it into its version directory, and swaps the pointer to it at once: the swap is atomic, running processes keep their old version, and every new process is the new one. A running relay server picks the new version up at its next request, including after a rollback to a version it served before; `lajush update` does that at once. `lajush update --rollback` puts the previous version back with the same swap (a second rollback goes forward again). A version whose binary does not answer `--version` is never swapped to (it is probed once per apply), and a swap to the version already current returns without taking the swap lock. A swap-lock holder that is dead, a zombie included, loses the lock at once; a live holder is never displaced. Stale pointer temporary files (`current.tmp-<pid>-<n>`, `previous.tmp-<pid>-<n>`) from a crashed write are swept once their writer is dead. On Windows a child exit code is reported whole, over 255 included. Two processes staging the same release do not both download it: a stage lock is held across the download and the second finds the version staged. A download is bounded overall (30 minutes and 20 attempts for the program, 60 seconds for the release list and sums). With no pointer file, a staged version is picked by the running version's lane and floor, never across lanes. A relay also picks up bytes changed under an unchanged tag, and `lajush mcp --http` runs the same server-start update step as `lajush mcp`, re-executing on the same address when a staged update applies. `LAJUSH_UPDATE=off` turns updates off. A `dev` build (one not made by `release.yml`) never updates, and `lajush update` says so.

`lajush install` writes the launcher's path into each client's settings, so clients keep launching the current version across updates; `lajush uninstall` takes those entries out again and leaves the install itself on disk. For a clean removal use the installer's uninstall mode (see the README): it runs `lajush uninstall`, then removes the launcher, `<prefix>/lib/lajush`, lajush's own `bash`/`sh` copies, the PATH entry and temporary output. By hand: delete `<prefix>/lib/lajush`, the launcher, and the `bash`/`sh` copies beside it. A single-file install still updates the old way: the download waits beside the program as `lajush.exe.update`, and the next server start puts it in the program's place once no other process runs the same program file.

By default (`LAJUSH_RELAY=off` turns it off), `lajush mcp` is a relay to a core of its own (a child `lajush core`) and moves to an update without a restart: once the pointer names a new version, the next request made while no reply is awaited goes to a new core run from that version's binary; a version that waits already when the relay starts is moved to on the client's first request, and a core that does not answer within `LAJUSH_READY_MS` is passed over. Earlier cores stay, so files their replies named stay readable and their background work goes on, at most two of them beside the current core: moving to a further update ends and waits for the oldest, whose background work ends with it, and an old core that dies on its own is reaped on the next request; answers kept in memory start again, and the client keeps the tool list it read first. `LAJUSH_SHARED=on` comes first.

## v0.0.10 status: fixed, not fixed, and qualified

- Fixed in v0.0.10: the v0.0.9 known limitations #21 (outer host
  `ENOSPC`/`EPIPE`), D-2 scheduler starvation (#24), awk #15-#20 and
  #36, and update/relay hardening (#25); resource caps and leak fixes
  #49-#54; one-line install/update/uninstall for Windows x64 and Linux
  x86_64 (#55, macOS not supported). See the
  [v0.0.10 release notes](../release-notes/v0.0.10.md).
- Startup (#26, closed): the combined gate (median ≤22.408 ms,
  p95 ≤24.650 ms, Git Bash ratio ≤1.00x, empty2 ratio ≤2.00x) passed
  in 3/3 valid Windows CI sessions at n=120 per lane; current session
  median 6.585 ms, p95 7.865 ms, Git Bash 0.2618x, empty2 0.8261x.
  The absolute ≤5.0 ms target was not met and is not claimed
  (NOT ACHIEVED).
- Qualified, not unconditional: single-process `lajush run` on Windows
  (C2) means a hard crash of the executed workload can take the parent
  process down with it, where the previous two-process design isolated
  it (`LAJUSH_FORCE_WORKER=1` restores a worker process). Accepted
  explicitly before release.
- Not yet complete: the sustained ≥24-hour soak (#66) on the exact
  v0.0.10 candidate, and the pinned fastsh v1.5.0 benchmark; no
  v0.0.10-vs-fastsh speed claim is made until that benchmark is
  verified.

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
  cannot-open fatal. The update/relay limitations tracked as #25
  were fixed after v0.0.9 (see above).
  Issues #15–#21 were closed administratively on 14 Dec 2026 and
  reopened the same day so tracking matches the code; closure was never
  evidence of a fix.
- Qualified, not unconditional: F20-1 startup is a qualified pass;
  F20-2 startup passed its ≤1.50x ratio gate (0.9462x) while the
  absolute ≤5.0 ms target was not met and is not claimed.

