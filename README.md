<picture>
  <source media="(prefers-color-scheme: dark)" srcset="site/assets/logo/lockup-dark-transparent.svg">
  <source media="(prefers-color-scheme: light)" srcset="site/assets/logo/lockup-light.svg">
  <img alt="lajush" src="site/assets/logo/lockup-light.svg" width="215" height="64">
</picture>

> **Work in progress (v0.0.10).** v0.0.10 is the current build of the `release` lane ([releases](https://github.com/UntaDotMy/lajush/releases)); see [Known limitations](#known-limitations) below, the [v0.0.10 release notes](release-notes/v0.0.10.md) and the [changelog](CHANGELOG.md). Interfaces, output and numbers below may change.

![lajush run and run_batch in a terminal](docs/demo.svg)

[![Watch the silent 18-second lajush demo: warm MCP speed and capped output](site/assets/video/lajush-poster.png)](https://untadotmy.github.io/lajush/assets/video/lajush.mp4)

Silent 18-second demo (no audio): warm MCP `true` p50 0.073 ms, capped
output 588,895 B → 4,218 B. Select the poster to open the MP4.

A fast, native command runner for AI agents on Windows (and, newer, Linux). One Rust executable runs bash command lines in a bash-compatible shell kept warm in the MCP core process itself (no worker process), with built-ins that start no new process per command, and serves them over MCP as two tools, `run` and `run_batch`.

## Install

Windows x64/arm64 and Linux x86_64/aarch64 from the next release; the one-liners below are still pinned to v0.0.10, which carries Windows x64 and Linux x86_64 only, so do not use them on arm64/aarch64 until the pin moves to a release with the arm64 assets (the v0.0.10 Linux installer refuses aarch64, and its Windows installer would fetch the x64 program). **macOS is not supported**: there is no macOS release asset, and the installer refuses on macOS instead of guessing. macOS support is outside the product scope, not a known limitation or release gate. The Linux programs need glibc 2.35 or newer on both architectures (built on the oldest supported Ubuntu runners; the release workflow asserts no newer `GLIBC_` symbol). The installer picks the asset for the native architecture and refuses any other architecture instead of guessing; the built-in updater likewise only ever downloads its own architecture's asset.

One line, Linux:

```
sh -c 'set -eu; b=${LAJUSH_BOOTSTRAP_BASE_URL:-https://github.com/UntaDotMy/lajush/releases/download/v0.0.10}; case "$b" in https://*|file://*) ;; *) echo "lajush installer: refusing non-HTTPS bootstrap URL: $b" >&2; exit 1;; esac; d=$(mktemp -d); trap "rm -rf \"$d\"" EXIT; dl(){ dl_t=$(date +%s); dl_s=0; dl_n=0; while [ "$dl_n" -lt 100 ]; do dl_n=$((dl_n+1)); dl_r=$((1800-($(date +%s)-dl_t))); [ "$dl_r" -le 0 ] && return 1; dl_b=0; [ -f "$2" ] && dl_b=$(wc -c < "$2"); if curl -fsSL --proto "=https,file" --proto-redir "=https" --tlsv1.2 --connect-timeout 30 --speed-limit 102400 --speed-time 10 --max-time "$dl_r" --continue-at - -o "$2" "$1"; then return 0; fi; dl_a=0; [ -f "$2" ] && dl_a=$(wc -c < "$2"); if [ "$dl_a" -gt "$dl_b" ]; then dl_s=0; else dl_s=$((dl_s+1)); [ "$dl_s" -ge 6 ] && return 1; fi; sleep 1; done; return 1; }; dl "$b/install.sh" "$d/install.sh"; dl "$b/SHA256SUMS" "$d/SHA256SUMS"; e=$(awk "\$2==\"install.sh\"||\$2==\"*install.sh\"{print tolower(\$1);c++} END{if(c!=1)exit 1}" "$d/SHA256SUMS") || { echo "lajush installer: SHA256SUMS does not list install.sh exactly once; nothing run" >&2; exit 1; }; a=$({ sha256sum "$d/install.sh" 2>/dev/null || shasum -a 256 "$d/install.sh"; } | awk "{print \$1}"); [ -n "$a" ] && [ "$a" = "$e" ] || { echo "lajush installer: SHA-256 mismatch for install.sh; nothing run" >&2; exit 1; }; command -v gh >/dev/null 2>&1 || { echo "lajush installer: GitHub CLI (gh) is required to verify build provenance; install gh and sign in (gh auth login), then retry; nothing run" >&2; exit 1; }; gs=0; timeout 120 gh attestation verify "$d/install.sh" -R UntaDotMy/lajush --signer-workflow UntaDotMy/lajush/.github/workflows/release.yml --predicate-type https://slsa.dev/provenance/v1 || gs=$?; [ "$gs" -ne 124 ] || { echo "lajush installer: build provenance attestation verification for install.sh did not finish within 120 seconds; nothing run" >&2; exit 1; }; [ "$gs" -eq 0 ] || { echo "lajush installer: build provenance attestation verification failed for install.sh; nothing run" >&2; exit 1; }; m=${LAJUSH_MODE:-install}; if [ -n "${LAJUSH_BOOTSTRAP_BASE_URL:-}" ] && [ -z "${LAJUSH_RELEASE_BASE_URL:-}" ]; then LAJUSH_RELEASE_BASE_URL=$b; export LAJUSH_RELEASE_BASE_URL; fi; if [ "$m" = install ] && [ -z "${LAJUSH_VERSION:-}" ]; then LAJUSH_VERSION=v0.0.10; export LAJUSH_VERSION; fi; sh "$d/install.sh" "$m"'
```

One line, Windows (PowerShell):

```
& { $ErrorActionPreference='Stop'; $b=if($env:LAJUSH_BOOTSTRAP_BASE_URL){$env:LAJUSH_BOOTSTRAP_BASE_URL.TrimEnd('/')}else{'https://github.com/UntaDotMy/lajush/releases/download/v0.0.10'}; if($b -notmatch '^(https|file)://'){throw "lajush installer: refusing non-HTTPS bootstrap URL: $b"}; $m=if($env:LAJUSH_MODE){$env:LAJUSH_MODE}else{'install'}; $oldVersion=$env:LAJUSH_VERSION; $oldBase=$env:LAJUSH_RELEASE_BASE_URL; $d=Join-Path ([IO.Path]::GetTempPath()) ('lajush-bootstrap-'+[Guid]::NewGuid().ToString('N')); New-Item -ItemType Directory -Path $d|Out-Null; try{ function dl($f){ $dst=Join-Path $d $f; if($b -like 'file://*'){Copy-Item -LiteralPath (Join-Path ([Uri]$b).LocalPath $f) -Destination $dst; return}; $curl=Join-Path $env:SystemRoot 'System32\curl.exe'; if(-not (Test-Path -LiteralPath $curl -PathType Leaf)){throw "lajush installer: curl.exe is required (expected at $curl)"}; $t=Get-Date; $s=0; for($n=1; $n -le 100; $n++){ $r=1800-[int]((Get-Date)-$t).TotalSeconds; if($r -le 0){break}; $before=if(Test-Path -LiteralPath $dst){(Get-Item -LiteralPath $dst).Length}else{0}; & $curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 --connect-timeout 30 --speed-limit 102400 --speed-time 10 --max-time $r --continue-at - -o $dst "$b/$f"; if($LASTEXITCODE -eq 0){return}; $after=if(Test-Path -LiteralPath $dst){(Get-Item -LiteralPath $dst).Length}else{0}; if($after -gt $before){$s=0}else{$s++; if($s -ge 6){break}}; Start-Sleep -Seconds 1 }; throw "lajush installer: could not download $f (curl exit $LASTEXITCODE)" }; dl 'install.ps1'; dl 'SHA256SUMS'; $entries=@(Get-Content -LiteralPath (Join-Path $d 'SHA256SUMS')|Where-Object{$_ -match '^([0-9a-fA-F]{64})\s+\*?install\.ps1\s*$'}); if($entries.Count -ne 1){throw 'lajush installer: SHA256SUMS does not list install.ps1 exactly once; nothing run'}; $expected=($entries[0]-split '\s+')[0]; $actual=(Get-FileHash -LiteralPath (Join-Path $d 'install.ps1') -Algorithm SHA256).Hash; if($actual -ine $expected){throw 'lajush installer: SHA-256 mismatch for install.ps1; nothing run'}; $gh=Get-Command gh -ErrorAction SilentlyContinue; if(-not $gh){throw 'lajush installer: GitHub CLI (gh) is required to verify build provenance; install gh and sign in (gh auth login), then retry; nothing run'}; $job=Start-Job -ScriptBlock{param($g,$t); & $g attestation verify $t -R UntaDotMy/lajush --signer-workflow UntaDotMy/lajush/.github/workflows/release.yml --predicate-type https://slsa.dev/provenance/v1; $LASTEXITCODE} -ArgumentList $gh.Source,(Join-Path $d 'install.ps1'); if(-not (Wait-Job $job -Timeout 120)){Stop-Job $job; Remove-Job $job -Force; throw 'lajush installer: build provenance attestation verification for install.ps1 did not finish within 120 seconds; nothing run'}; $code=@(Receive-Job $job)|Select-Object -Last 1; Remove-Job $job; if($code -ne 0){throw 'lajush installer: build provenance attestation verification failed for install.ps1; nothing run'}; if($env:LAJUSH_BOOTSTRAP_BASE_URL -and -not $env:LAJUSH_RELEASE_BASE_URL){$env:LAJUSH_RELEASE_BASE_URL=$b}; if($m -eq 'install' -and -not $env:LAJUSH_VERSION){$env:LAJUSH_VERSION='v0.0.10'}; & ([scriptblock]::Create((Get-Content -Raw -LiteralPath (Join-Path $d 'install.ps1')))) $m } finally{ $env:LAJUSH_VERSION=$oldVersion; $env:LAJUSH_RELEASE_BASE_URL=$oldBase; Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction SilentlyContinue } }
```

The one-liners are pinned to the published v0.0.10 release. Each downloads the installer script and `SHA256SUMS` from that release into a temporary directory, verifies the script against `SHA256SUMS` and against its GitHub build-provenance attestation with the GitHub CLI (`gh`, signed in with `gh auth login`), and runs the script only when both checks pass; a missing, duplicated or mismatching checksum entry, a missing `gh`, a failed attestation check, or a check that does not finish within 120 seconds aborts before anything runs. Install mode also pins the program to v0.0.10 unless `LAJUSH_VERSION` is already set. Update and uninstall use the same line with a mode: prefix `LAJUSH_MODE=update` (or `uninstall`) on Linux, or set `$env:LAJUSH_MODE='update'` (or `'uninstall'`) first on Windows. Update moves to a newer release of the installed lane through `lajush update`, with a checksum- and attestation-verified download as fallback; `lajush update --rollback` returns to the previous version. Until the pin is bumped to the first attested release (below), every mode — install, update and uninstall — refuses at that script check, because the pinned v0.0.10 script has no attestation. Uninstall is clean: the program, its version directory, the PATH entry and temporary output all go; a `bash`/`sh` file beside the launcher is removed only when it is byte-identical to lajush, so own files stay.

The installer verifies the downloaded program against the release `SHA256SUMS` and its build-provenance attestation (with `gh`, before the program is run even for `--version`) before installing anything (a missing or mismatching checksum, a missing `gh`, a failed attestation check, or a check that does not finish within 120 seconds aborts and leaves any existing install untouched), puts the launcher in `<prefix>/bin` (`~/.local/bin` on Linux, `%LOCALAPPDATA%\lajush\bin` on Windows) with each version under `<prefix>/lib/lajush/<tag>` plus `current`/`previous` pointers, adds `<prefix>/bin` to the PATH, and runs `lajush install` to set up agent clients. `LAJUSH_VERSION=vX.Y.Z` pins a different release. `LAJUSH_PREFIX` sets the install prefix (default `~/.local` on Linux, `%LOCALAPPDATA%\lajush` on Windows); set the same value for update and uninstall so they address that install. `LAJUSH_FORCE_DOWNLOAD=1` makes installer update mode download the release directly instead of delegating to the installed program's `lajush update`; the download is still checksum- and attestation-verified. `LAJUSH_NO_CLIENT_INSTALL=1` and `LAJUSH_NO_PATH=1` opt out of those steps. `LAJUSH_BOOTSTRAP_BASE_URL` overrides the pinned download base for a trusted mirror or testing and must be an `https://` or `file://` URL. Restart agent clients afterwards.

Trust note: the checksum proves the installer script matches the `SHA256SUMS` published in the same pinned release, and the attestation proves the script and the program were built by this repository's release workflow, so a tampered or corrupted asset, a mismatched pair, or a release replaced consistently across script, program and `SHA256SUMS` fails closed. The remaining trust is in the copied one-liner itself, TLS, the hosting service, the GitHub CLI and its sign-in, and the release workflow identity the attestation is pinned to.

Build provenance: the release workflow creates a GitHub artifact attestation (SLSA build provenance) for every asset of a release it publishes — all four programs (Windows x64/arm64, Linux x86_64/aarch64), both installer scripts and `SHA256SUMS` — before the release is published; the published v0.0.10 predates that workflow step and has no attestation (see below). A release whose attestation fails after retries is not published. The bootstrap one-liners, the installer scripts and the built-in updater verify the attestation themselves and fail closed: without `gh`, or when verification fails for any reason (no attestation, wrong signer, not signed in, or not finished within 120 seconds), nothing is run, installed, staged or applied, and an existing install is left untouched. The updater verifies again before applying an already-staged update, and an already-staged copy is never trusted on its checksum alone, so a staged file replaced after staging, or staged before this enforcement existed, is refused at apply. The same check by hand, before running a downloaded file:

```sh
gh attestation verify <file> -R UntaDotMy/lajush --signer-workflow UntaDotMy/lajush/.github/workflows/release.yml --predicate-type https://slsa.dev/provenance/v1
```

The pinned v0.0.10 release predates attestation and has none, so verification fails for its assets and the one-liners and installer in this repository now refuse it; that is expected, not a sign of tampering. The pin must be bumped to the first attested release after it is published (never to an unpublished tag) before the one-liners install again; until that bump, they fail closed by design.

The manual steps below work as a fallback for an attested release; against v0.0.10 their attestation step fails closed like the one-liners, so they do not install v0.0.10 either. A program kept outside a `bin` directory (such as `C:\tools\lajush`) stays single-file and does not move into the `bin`/`lib` layout. On Linux `lajush install` finds the clients' folders from `HOME` (and `XDG_CONFIG_HOME`).

### Let your AI agent install it

Paste this into your agent (Claude Code, Codex, Cursor, …):

```text
Install lajush (https://github.com/UntaDotMy/lajush) on this Windows PC:
1. Find the newest release: the first entry of https://api.github.com/repos/UntaDotMy/lajush/releases (prereleases count).
2. Download its lajush.exe and SHA256SUMS into C:\tools\lajush (make the folder). lajush stays there: install writes this path into every client.
3. Check lajush.exe's SHA-256 against SHA256SUMS, and verify its build provenance with `gh attestation verify lajush.exe -R UntaDotMy/lajush --signer-workflow UntaDotMy/lajush/.github/workflows/release.yml --predicate-type https://slsa.dev/provenance/v1`. Stop if either check fails or `gh` is unavailable.
4. Run `C:\tools\lajush\lajush.exe install --dry-run`, show me its output, and wait for my OK. Warn me that other open agent sessions lose their own shell tool until they are restarted.
5. Run `C:\tools\lajush\lajush.exe install` as your last shell command: after it, your own shell tool may be denied. Do not work around that.
6. Tell me to restart my agent clients, and, if Codex was changed, to trust the lajush hook in /hooks.
```

### By hand

1. Close your agent clients.
2. Download `lajush.exe` and `SHA256SUMS` from the [releases page](https://github.com/UntaDotMy/lajush/releases) into a folder it will stay in, with no spaces in its path, such as `C:\tools\lajush`.
3. Check it: verify the build provenance with `gh attestation verify lajush.exe -R UntaDotMy/lajush --signer-workflow UntaDotMy/lajush/.github/workflows/release.yml --predicate-type https://slsa.dev/provenance/v1` (stop if it fails or `gh` is unavailable), and in PowerShell in that folder this prints `True`:
   ```
   (Get-FileHash lajush.exe -Algorithm SHA256).Hash -eq ((Get-Content SHA256SUMS | Select-String lajush.exe).Line -split " ")[0]
   ```
4. Install, after a dry run that shows what would change:
   ```
   C:\tools\lajush\lajush.exe install --dry-run
   C:\tools\lajush\lajush.exe install
   ```
5. Start the clients again. In Codex, trust the lajush hook in `/hooks`.

On Linux, manual installation follows the same pattern: download the
program for the machine's architecture (`lajush-linux-x86_64` or
`lajush-linux-aarch64`; glibc 2.35 or newer) and `SHA256SUMS` from the
release, verify the binary with `sha256sum -c --ignore-missing SHA256SUMS`,
confirm its `OK` line, and verify its build provenance with
`gh attestation verify <program> -R UntaDotMy/lajush --signer-workflow UntaDotMy/lajush/.github/workflows/release.yml --predicate-type https://slsa.dev/provenance/v1`
(stop if it fails or `gh` is unavailable), place it in a stable directory on `PATH` as
`lajush`, make it executable, then run `lajush install --dry-run` before
`lajush install`. On Windows arm64 the manual program is
`lajush-windows-arm64.exe`, kept in its folder as `lajush.exe`.

Install adds lajush as an MCP server to every agent client it finds ([the list](docs/clients.md)), with a rule telling agents to use it and, where the client takes one, a hook that turns the client's own shell off, in every project. `lajush.exe uninstall` gives each file back as it was. [Agent clients](docs/clients.md) has the details, ZCode's hook switch included.

## Use

```
lajush run [option]... <command>    run one bash command line and exit with its status
lajush run_batch [option]... <command>...    run several side by side; report each
lajush mcp             serve MCP on stdin/stdout (tools: run, run_batch)
lajush update          put a newer release of this build's lane in place now
lajush install [--dry-run] [client...]    add the MCP server to the agent clients here
lajush uninstall [--dry-run] [client...]  take it out of them again
lajush usage <transcript.jsonl>...    count a Claude Code session's tokens, calls per prompt, tool result bytes, repeated calls
lajush hook <client>   answer a client's shell-tool hook: deny the call, pointing at `run`
lajush --version       print the version, lane and build
```

`lajush run` writes the command's output with secret-shaped values redacted by default (`LAJUSH_REDACT_SECRETS=off` restores byte-for-byte output; `--cap 0` is uncut and unredacted); a stream of up to `--cap` bytes (30,000 by default) is written whole, and of a longer one the first and last parts (8000 bytes at most), with a line naming a file that holds all of it as returned. On Windows it runs the command in lajush's own process, contained in a job so work it left running is ended when lajush exits, and a command that kills its own shell (`kill -9 $$`) gets status 137. A hard crash or abort of that process is not turned into 137: the native termination status stands and final output may be lost, though the job still ends the process tree. `LAJUSH_FORCE_WORKER=1` runs it in a worker process instead, as it does on Linux. It takes `--cwd`, `--cap` (`0` keeps everything, uncut), `--timeout-ms`, and `--file <path>` for a command line longer than the system lets one argument be (about 128 KiB on Linux); `lajush run --help` lists them. The command gets lajush's standard input. `lajush run_batch` runs several command lines side by side, each in a fresh shell in a pool of warm workers reused across the batch, and reports each part in order with its exit status (secret-shaped values in the echoed command headers are redacted by default, as output is), then a `[batch: ...]` summary; work left in the background ends when the batch ends, and its commands get no standard input.

An MCP client starts it as `lajush.exe mcp`. The `run` tool takes `command`, and optionally `cwd` and `timeout_ms`. It replies with stdout, then stderr after a `[stderr]` line, then a status line such as `[exit 0 · 12 ms]`. Each call gets a fresh shell. Calls sent together run side by side, up to `LAJUSH_MAX_CALLS` commands at once (one per logical processor by default); later calls wait their turn in a queue of at most four times that many calls, and a call past that is refused with an error at once. `run_batch` takes `commands`, a list of command lines run side by side, with an optional shared `cwd` and `timeout_ms`, `fail_fast` (do not start what still waits once one fails) and `after` (for each command, the numbers of earlier commands it waits for; one waiting on a command that did not exit 0 is not run); it replies with each command's part in the order given, then a `[batch: …]` summary, and is an error only when no command exited 0. Replies leave out colour codes and text a carriage return overwrites. A stream of up to `LAJUSH_OUTPUT_CAP` bytes (30,000 by default) comes back whole. A longer one keeps its first and last lines, 8000 bytes at most, and a `[... lines A-B of N cut, A-C next: <command> ...]` line gives the command that prints the next part, as much as a reply shows whole, from a file holding all of it. In a stream past 4096 bytes, eight or more routine lines in a row (`test … ok`, `Compiling …`, or one line that repeats) become the first of them and a count; `LAJUSH_FOLD=off` shows them all. One reply holds at most 48,000 bytes of output; when the streams of a call or a batch pass that together, the longest are cut first. The files go in `LAJUSH_OUTPUT_DIR` (default `%TEMP%\lajush-output`), hold at most `LAJUSH_OUTPUT_FILE_CAP` bytes each (16 MiB by default) and `LAJUSH_OUTPUT_TOTAL_CAP` bytes together (256 MiB by default; the oldest go first). They survive the server or command ending, so a file a reply named can still be read in a later session; a later start removes ones older than a day and bounds the total, oldest first. That retention is best-effort, not a promise a file is there for a day. A cut output also gets `[summary: …]` lines when its lines name files or hold error or warning lines (none for plain numbers such as `seq`): the files named, with counts, and the error and warning lines counted, at most five quoted with their line numbers from the part cut, errors first and spread over that part so a middle error is shown. When a command run again in the same folder gives the same status and output as last time, and that output is at least `LAJUSH_SAME_MIN` bytes (4096 by default; `off` turns this off), the reply carries a `[same output as …]` note naming a file that holds it instead of the output; asked for once more, the output comes. When it gives a different stdout instead and the lines that changed (two lines around each, as unified-diff hunks) are under half of it and smaller than the reply they replace, the reply carries those lines under a `[stdout changed since …]` line naming a file that holds all of it, including when the output was cut both times and the change sits in the cut middle (the whole kept files are compared, up to 4 MiB and 100,000 lines each). When the changed lines cannot be shown and the output is cut, a notice that it changed, or that the cut part could not be compared, stands above the cut output instead of repeating the same head and tail silently. `LAJUSH_DELTA=off` turns the changed lines off (the notice stays); `LAJUSH_SAME_MIN=off` turns both notes off. A pipeline of plain words joined by `|`, made of read-only built-ins (`cat`, `head`, `tail`, `wc`, `grep`, `sort`, `uniq`, `cut`, `tr`, `seq`, `echo`, `sed -n N,Mp`, `rev`, `strings`, `cmp`, `diff`, `column`, `file`, `od`, `tac`, `base64`, the `*sum` checksums without `-c`, and `jq` or `yq` with a filter that reads no clock, environment or further input) reading at least one existing file, is answered from memory while each file is still the same file with the same size and times (`· cached` in the status line); a file written in the last two seconds is never cached, identical calls running together share one run, and `LAJUSH_CACHE=off` turns this off. When the server ends it writes one line to stderr counting its calls, cached answers, notes and deltas, its guesses at each next `run` call (the call that followed the same one last time; none is run, they are only counted: how many were right, and how many of those the cache could have answered ahead), and the bytes commands wrote against the bytes it sent.

`lajush mcp --http 127.0.0.1:<port>` serves the same tools over MCP's Streamable HTTP transport at `http://127.0.0.1:<port>/mcp`, for clients that reach a server by URL: each session (begun by `initialize`, named in the `Mcp-Session-Id` header) is a server of its own over a core of its own, whose shell runs in the HTTP server process — so its version is the server's until the server is restarted after an update, a request is answered in the response body, and no server-sent stream is offered. It serves this computer only: the address must be a loopback one, a request with an `Origin` other than `localhost` or a loopback address is refused, and every request needs `Authorization: Bearer <token>`, the token in `LAJUSH_HTTP_TOKEN` or, when that is not set, one printed on stderr at start. At most 64 sessions live at once (a further `initialize` gets `503` with `Retry-After`), and a session idle for 30 minutes (`LAJUSH_HTTP_IDLE_MS` sets the idle time) is ended when the next message is posted; a session with a request still running is never expired.

With `LAJUSH_SHARED=on`, `lajush mcp` becomes a thin relay to one core shared by every client started the same way: the same program file, user, elevation and environment, which together name the core's pipe (`LAJUSH_PIPE` names it instead). The first client starts the core; answers kept in memory serve every client, while each client keeps its own same-output notes, runs commands without `cwd` in the folder it was started in (a relative `cwd` is taken from there), and runs as many commands at once as its own `LAJUSH_MAX_CALLS` allows. Commands run with the environment of the client that started the core, so clients share a core only when their environments match, unless `LAJUSH_PIPE` joins them. The pipe admits only the user (at high integrity when elevated) and no remote client, and a client talks only to a core that runs the same program file. The core ends once no client has been connected for `LAJUSH_CORE_IDLE_MS` (ten minutes by default).

Build from source with `cargo build --release` (Rust 1.99.0 and a C compiler).

## With and without lajush

Historical benchmark figures in this section describe the versions and dates named with them; they do not describe unreleased changes.

Times from [one benchmark run](docs/benchmark.md) of lajush v0.0.1 on 10 Dec 2026 (median of 7 rounds) on a GitHub Windows runner, ms per command, tool time only. The two "without" columns start a new Git Bash or `pwsh` process for each command and time it to its exit.

| | Without: new Git Bash process | Without: new `pwsh` process | With lajush |
|---|---|---|---|
| `true` (the cost of a call) | 36.8 | 275 | 0.25 |
| Small commands (`head`, `grep`, `sed -n 5p`, `ls`) | 43–56 | 340–410 | 0.35–0.40 |
| Over 105,000 lines (`wc`, `grep -c`, `awk`) | 45–64 | 590–1,600 | 0.5–30 |

lajush won all 28 rows of that run, against fastsh v1.4.2 and warm PowerShell too. These are that run's numbers (lajush 0.0.1, fastsh v1.4.2), not a current-version claim; the pinned fastsh v1.5.0 comparison for v0.0.10 is summarised below. `run_batch` also runs several commands side by side in one tool call.

### Against fastsh

fastsh (QwinkleTee/fastsh) is a Windows-only command runner and MCP server. In the pinned v0.0.10 benchmark (bench run 49633653526, 15 Dec 2026 UTC, Windows runner, n=1000 per lane/command, 32,000 samples, 0 failures), lajush beat fastsh v1.5.0 on p50 and p95 in all four warm and all four process-cold commands. Warm p50 lajush/fastsh was `true` 0.4224/0.8783 ms, `echo hello-agent` 0.4603/0.9107 ms, `head -5` 0.4568/1.0938 ms and `grep` 0.5547/3.1894 ms. Process-cold p50 was `true` 8.0479/13.6720 ms, `echo hello-agent` 7.9747/13.2603 ms, `head -5` 8.4656/14.5545 ms and `grep` 8.9092/17.8229 ms. Lajush output was one character shorter per command in that harness, so this is a timing result, not a claim of byte-identical output. fastsh has no Linux binary. The older head-to-head, with the Linux numbers measured here, is in [docs/fastsh-comparison.md](docs/fastsh-comparison.md).

### On Linux (measured here, 12 Dec 2026)

lajush v0.0.8 vs native bash (measured 12 Dec 2026; this is a v0.0.8 measurement record, not a v0.0.10 measurement), 28 rows, same method as the Windows run, on this Linux VM while it was heavily loaded, so absolute times are inflated; the relative comparison holds. lajush MCP (cache off) is faster than native bash on median in 26 of 28 rows, with 6 strict wins and 0 strict losses. A repeated call answered from memory costs about 0.06 to 0.3 ms. `run_batch` beats sequential native about 3x at 10x and 20x commands (single saved trial). A 1.29 MB output reaches the agent as about 4.2 KB (about a 300x reduction). The MCP server held about 2.4 MB RSS, flat over 100 calls (v0.0.8, measured 12 Dec 2026 on this loaded Linux VM; not a current-version measurement).

Honest gaps from that same v0.0.8 Linux measurement (12 Dec 2026), filed for Engineering: awk on a 200,000-line file is slower than native (`awk '{s += length($0)} END {print s}'` 1278 ms vs 396 ms); a small 5-command `run_batch` loses to sequential native (3.9 s vs 1.0 s, single saved trial) while 10x and 20x win; and the CLI is much slower than the MCP server, so the MCP server is the fast path. See [docs/fastsh-comparison.md](docs/fastsh-comparison.md) for the full numbers.

What it costs you: each call gets a fresh shell, so `cd` and variables do not carry to the next call (pass `cwd`); permission rules written for the client's own shell tool do not apply to lajush's `run`; it is a 0.0.x release, first made for Windows; and some coreutils (`cp`, `mkdir`, …) still start a bundled process instead of running as built-ins.

## Known limitations

Known, tracked, and not fixed in v0.0.10 (full detail in the
[v0.0.10 release notes](release-notes/v0.0.10.md) and
[Releases and updates](docs/releases.md)). This list describes
v0.0.10; it does not state the status of unreleased changes on
the `dev` branch:

- Single-process crash behaviour: Windows `lajush run` and the MCP
  shell in the core process have no worker isolation. A hard crash,
  abort or self-kill can end the parent/MCP session and concurrent
  calls; final output may be lost. `LAJUSH_FORCE_WORKER=1` restores a
  worker for `lajush run`. A busy-loop MCP shell task that never
  yields cannot be stopped in-process and can leave an abandoned
  lowered-priority thread until the core ends. A program that starts
  another before containment, or daemonizes out of the Unix parent
  chain, can escape per-engine containment.

Shell tasks run on a bounded blocking pool, so CPU-bound shell jobs
cannot monopolize the asynchronous worker executor and starve timers or
later jobs (D-2, #24, fixed in v0.0.10). Up to 48
concurrent shell tasks are admitted per shell engine by default; set
`LAJUSH_MAX_SHELL_TASKS` to an integer from 1 to 48 to lower this limit.
Tasks past the limit are rejected rather than queued for admission, and
nested commands and pipeline stages also consume capacity, so lowering
the limit may make complex commands fail under concurrency. The limit
does not guarantee CPU availability.

- MCP shell containment detail: a command that ends the core
  (`kill -9 $$`, `taskkill /F /PID $$`, another program ending the
  core) ends every call running beside it, where a worker's death
  was one call's outcome. A busy-loop shell task that never yields
  still times out or cancels and the next call runs in a fresh
  engine, but the abandoned thread keeps a processor at lowered
  priority until the core ends, and repeated busy-loop timeouts
  leave one such thread each. Programs a command starts are
  contained per engine (a Windows job, recorded pids on Unix). The
  HTTP server's shell version is the server's until it is restarted
  after an update.

## Scope outside the limitations

Startup is optimised and measured on the cold worker, cold
single-process and warm MCP paths, with no fixed 5 ms target or claim.
A 24-hour soak has not been run; it is outside the release gate, and
the shorter soak evidence is not presented as 24-hour evidence.

## Documentation

Start with the [documentation index](docs/index.md). It links the
[command-line reference](docs/cli.md), [MCP reference](docs/mcp.md),
[configuration](docs/configuration.md), [architecture](docs/architecture.md),
[security model](docs/security.md), [troubleshooting](docs/troubleshooting.md),
[agent clients](docs/clients.md), [built-in commands](docs/commands.md),
[releases and updates](docs/releases.md), [benchmark](docs/benchmark.md) and
[contribution process](CONTRIBUTING.md).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Code comments follow the [code comment, `@param` and documentation standard](docs/code-comment-standard.md): comment blocks of at most two lines, no summary `//` comments, `@param` for every named parameter, independent review, and documentation in the same change.

## License

MIT
