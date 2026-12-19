# Releases and updates

Status: current for v0.0.10, except the unreleased download bound and attestation enforcement noted below
Owner role: Documentation
Review date: 18 December 2026

Releases come in three lanes, `alpha`, `beta` and `release`, built by [`release.yml`](../.github/workflows/release.yml) from a commit CI passed, each with `lajush.exe` (Windows x64), `lajush-windows-arm64.exe` (Windows arm64), `lajush-linux-x86_64` and `lajush-linux-aarch64` (Linux), the one-line installers `install.sh` and `install.ps1`, and `SHA256SUMS` covering all six files. The arm64/aarch64 assets arrive with the first release after this change; v0.0.10 carries the x64/x86_64 programs only. Every program is built and tested on a native runner of its own architecture (`windows-11-arm`, `ubuntu-24.04-arm` in CI; the release build asserts the runner architecture matches the asset), and the installer and updater each select only the native architecture's asset and refuse any other architecture. There is no macOS asset; macOS is not supported and `install.sh` refuses there. macOS support is outside the product scope, not a known limitation or release gate. `lajush --version` names the build: `lajush 0.0.1 (alpha 7, abc1234)`, `(release, …)`, or `(dev)` for a source build.

## Build provenance attestation

Releases are attested before they are
published: the `publish` job of `release.yml` — the only job holding
`contents: write`, `id-token: write` and `attestations: write`; the
workflow's other jobs are read-only — creates a GitHub artifact
attestation (SLSA build provenance, via
`actions/attest-build-provenance` v4.2.2, SHA-pinned) for `lajush.exe`,
`lajush-windows-arm64.exe`, `lajush-linux-x86_64`,
`lajush-linux-aarch64`, `install.sh`, `install.ps1` and `SHA256SUMS`.
Attestation is retried three times with pauses, because Sigstore's
transparency log can fail an upload transiently; if the last try
fails, the job fails and no release is published, so a published
release published by the workflow with this attestation step always carries its attestation; v0.0.10 was published before the step existed and has none.

The bootstrap one-liners, the installer scripts and the built-in
updater verify the attestation themselves, with the GitHub CLI
(`gh`, signed in with `gh auth login`), pinning the repository, the
signer workflow and the SLSA provenance predicate type, and fail
closed: without `gh`, or when verification fails for any reason (no
attestation, wrong signer, not signed in, or not finished within
120 seconds — every check is bounded at 120 seconds), the installer
script is not run, the downloaded program is not run (not even for
`--version`) or installed, and an update is not staged or applied;
an existing install is left untouched. The updater verifies again
before applying an already-staged update, and an already-staged
copy is never trusted on its checksum alone: a staged file replaced
after staging, or staged before this enforcement existed, is
refused at apply, and staging replaces an unverified staged copy
with a checked download instead of accepting it. The same check by hand:

```sh
gh attestation verify <file> -R UntaDotMy/lajush --signer-workflow UntaDotMy/lajush/.github/workflows/release.yml --predicate-type https://slsa.dev/provenance/v1
```

`SHA256SUMS` alone proves integrity, not origin: it is unsigned and
comes from the same release as the assets. The attestation is the
origin proof — it binds the asset digest to this repository's release
workflow identity. The pinned v0.0.10 release predates attestation
and has none; verification of its assets fails by design of history,
not because they were tampered with, and the one-liners and installer
in this repository now refuse it. Do not describe checksum
verification as provenance verification.

## Linux glibc floor

Both Linux programs are built on the oldest supported Ubuntu runners
(`ubuntu-22.04` and `ubuntu-22.04-arm`), so they need glibc 2.35 or
newer and no newer: the release workflow fails if either binary
references a `GLIBC_` symbol newer than 2.35. That floor is the same on
x86_64 and aarch64. When those runner images retire, moving to a newer
Ubuntu raises the floor, and this section and the README must move with
it in the same change.

## Pinned installer bootstrap

The documented one-liners in the README are pinned to the published
v0.0.10 release assets. The bootstrap downloads `install.sh` or
`install.ps1` together with `SHA256SUMS` from
`releases/download/v0.0.10`, requires exactly one checksum entry for the
script, compares the SHA-256 digest, verifies the script's
build-provenance attestation with `gh`, and executes the script only
when both pass. A missing, duplicated or mismatching entry, a
non-HTTPS download base, a failed download, a missing `gh`, or a
failed or timed-out (120 seconds) attestation check aborts before the script runs; until the pin is bumped, that refusal covers install, update and uninstall alike. Install mode
pins the program to v0.0.10 unless `LAJUSH_VERSION`
is already set; update mode uses `lajush update` with a
checksum- and attestation-verified download as fallback, and
`LAJUSH_FORCE_DOWNLOAD=1` skips that delegation and downloads the
release directly, still checksum- and attestation-verified. `LAJUSH_PREFIX` sets
the install prefix (default `~/.local` on Linux,
`%LOCALAPPDATA%\lajush` on Windows); the same value must be set
for update and uninstall to address a non-default install.
Rollback uses `lajush update --rollback`, and uninstall mode
removes the launcher, version tree, PATH entry and temporary
output as before. The pinned v0.0.10 bootstrap remains Windows x64 and
Linux x86_64 only: on arm64/aarch64 it must not be used (the v0.0.10
Linux installer refuses aarch64; its Windows installer would fetch the
x64 program under emulation). Arm64/aarch64 installs start when the pin
moves to the first release carrying those assets, by the pin procedure
below. macOS refusal is preserved.

The trust boundary is exact: the checksum proves the script matches
the `SHA256SUMS` published in the same pinned release, and the
attestation proves the script and the program were built by this
repository's release workflow, so a release compromised consistently
across script, program and sums still fails closed. Residual trust
rests on the copied bootstrap text, TLS, the hosting service, the
GitHub CLI and its sign-in, and the pinned signer workflow identity.
The installer script does not claim to verify itself after execution
has started; the bootstrap verifies it before execution. `LAJUSH_BOOTSTRAP_BASE_URL` is a trusted-mirror and testing
override (`https://` or `file://` only); when set without
`LAJUSH_RELEASE_BASE_URL`, the same base is used for the program
download so a mirror stays self-consistent.

Release procedure for the pin: publish the new (attested) release
first, then bump the pinned tag in the README one-liners and this
section in a follow-up change, and verify the new one-liners against
the published assets, attestation included. The pin must never point
at an unpublished tag or a mutable branch. Because the pinned
v0.0.10 release has no attestation, the one-liners in this repository
fail closed against it until the pin is bumped to the first attested
release; that refusal is the intended fail-safe state, not a broken
installer to work around by dropping the check.

A release install is versioned. The program on PATH is a launcher (`<prefix>/bin/lajush`, on Windows `lajush.exe`), and each version lives in its own directory under `<prefix>/lib/lajush/<tag>`, with a plain-text file `<prefix>/lib/lajush/current` naming the current tag and `previous` naming the one before it. The launcher reads the pointer and starts the version it names, so every new process is current; a `bash`/`sh` copy beside the launcher, and beside each versioned binary, dispatches through the pointer the same way. A single-file install moves into this layout the first time `lajush install` or `lajush update` runs from it (a `dev` build, and a program not in a `bin` directory, stay single-file).

The MCP server looks for a later release of its own lane at most once an hour (and again each hour it keeps running; `LAJUSH_UPDATE_CHECK_SECS` sets the interval in seconds), checks the download against `SHA256SUMS` and its build-provenance
attestation with `gh` (failing closed, staging and applying nothing, without `gh`,
on any verification failure, or when verification does not finish
within 120 seconds; an already-staged update is verified again
before it is applied), stages it into its version directory, and swaps the pointer to it at once: the swap is atomic, running processes keep their old version, and every new process is the new one. A running relay server picks the new version up at its next request, including after a rollback to a version it served before; `lajush update` does that at once. `lajush update --rollback` puts the previous version back with the same swap (a second rollback goes forward again). A version whose binary does not answer `--version` is never swapped to (it is probed once per apply), and a swap to the version already current returns without taking the swap lock. A swap-lock holder that is dead, a zombie included, loses the lock at once; a live holder is never displaced. Stale pointer temporary files (`current.tmp-<pid>-<n>`, `previous.tmp-<pid>-<n>`) from a crashed write are swept once their writer is dead. On Windows a child exit code is reported whole, over 255 included. Two processes staging the same release do not both download it: a stage lock is held across the download and the second finds the version staged and verifies its attestation before accepting it. A download is bounded overall in the unreleased code (30 minutes and 100 attempts for the program, resuming from the bytes already received while progress continues and giving up after six stagnant attempts; 60 seconds for the release list and sums). The published v0.0.10 program and installer assets predate that bound and lack it until a later release. With no pointer file, a staged version is picked by the running version's lane and floor, never across lanes. A relay also picks up bytes changed under an unchanged tag, and `lajush mcp --http` runs the same server-start update step as `lajush mcp`, re-executing on the same address when a staged update applies. `LAJUSH_UPDATE=off` turns updates off. A `dev` build (one not made by `release.yml`) never updates, and `lajush update` says so.

`lajush install` writes the launcher's path into each client's settings, so clients keep launching the current version across updates; `lajush uninstall` takes those entries out again and leaves the install itself on disk. For a clean removal use the installer's uninstall mode (see the README): it runs `lajush uninstall`, then removes the launcher, `<prefix>/lib/lajush`, lajush's own `bash`/`sh` copies, the PATH entry and temporary output. By hand: delete `<prefix>/lib/lajush`, the launcher, and the `bash`/`sh` copies beside it. A single-file install still updates the old way: the download waits beside the program as `lajush.exe.update`, and the next server start verifies its attestation again and only then puts it in the program's place, once no other process runs the same program file; a staged file that does not verify is refused and the running program is left in place.

By default (`LAJUSH_RELAY=off` turns it off), `lajush mcp` is a relay to a core of its own and moves to an update without a restart. The first core runs in the relay process when it would run the relay's own program file, shell included — there is no worker process, so a hard crash, abort or self-kill in a command ends the whole MCP session (see Known limitations in the README); from the launcher, whose core is the pointer's binary, and for every core moved to, the core is a child `lajush core` process: once the pointer names a new version, the next request made while no reply is awaited goes to a new core run from that version's binary; a version that waits already when the relay starts is moved to on the client's first request, and a core that does not answer within `LAJUSH_READY_MS` is passed over. Earlier cores stay, so files their replies named stay readable and their background work goes on, at most two of them beside the current core: moving to a further update ends and waits for the oldest, whose background work ends with it, and an old core that dies on its own is reaped on the next request; answers kept in memory start again, and the client keeps the tool list it read first. `LAJUSH_SHARED=on` comes first.

## v0.0.10 status: fixed, not fixed, and qualified

- Fixed in v0.0.10: #21 outer-host `ENOSPC`/`EPIPE`, D-2 scheduler
  starvation (#24), awk #15-#20 and #36, update/relay hardening (#25),
  resource caps and leak fixes #49-#54, and one-line
  install/update/uninstall for Windows x64 and Linux x86_64 (#55;
  macOS not supported). See the
  [v0.0.10 release notes](../release-notes/v0.0.10.md).
- Startup (#26, closed): the combined gate passed in 3/3 valid Windows
  CI sessions. Startup continues to be optimised and measured, with
  no fixed 5 ms target or claim.
- Benchmark: pinned fastsh v1.5.0 bench run 49633653526 on the exact
  pre-RC head won warm 4/4 and process-cold 4/4 on p50 and p95
  (n=1000 per lane/command, 32,000 samples, 0 failures). Lajush output
  was one character shorter per command, so output was not
  byte-identical.
- Qualified: single-process Windows `lajush run` and in-core MCP shell
  remove worker isolation; hard crash/abort/self-kill can end the
  parent/MCP session and concurrent calls, busy-loop shell threads
  cannot be stopped in-process, and pre-containment/daemonized
  descendants can escape containment. This divergence was accepted
  explicitly before release.
- Endurance scope: a 24-hour soak has not been run and is outside
  the release gate. The recorded shorter run reached 4,991.77 seconds
  and 99,660 operations with 0 errors and no zombies when stopped;
  that is not 24-hour evidence.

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

