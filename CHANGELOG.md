# Changelog

All notable changes to lajush are recorded here. Release notes in
`release-notes/` carry the full evidence and limitations for each
published version.

## Unreleased

### Fixed

- Parser diff stateful, imbasan penuh rename/copy/mode, suffix Unicode fail-closed, kredit dokumentasi substantif, serta sasaran include/path/symlink dalam checker komen kod.

- Bypass suffix tidak dikenali, folder vendor/build/dist/target bersarang, kredit dokumentasi fixture/vendor/generated, rename/mode-only diff dan laluan Unicode berpetik dalam checker komen kod.

- Raw keyword Rust, method JS bernama keyword, parameter macro $ dan parameter this TS.

- Konteks @param di atas call, direktif Go embed/linkname/noinline, destructure rename JS, macro Rust 2.0 dan SPDX LicenseRef.

- Konteks @returns arrow/lambda/interface, parameter shell dalam expansion bersarang dan fungsi anonymous zsh.

- Doc terpisah oleh baris kosong/atribut multiline, pola @ Rust, arrow satu parameter JS, method abstract/computed TS/JS, docblock terapung dan BOM.

- Doc terpisah oleh atribut/decorator, konteks @returns dan @param bukan fungsi, arrow/function expression JS tanpa nama, serta fungsi shell bersarang dalam if/case/operator logik.

- Closure literal Rust dalam struct/tuple/array/match, jenis fn pointer, atribut doc berturutan/embedded, pengecam underscore/dollar, jenis JSDoc bersarang dan token SPDX tidak sah.

- Raw identifier Rust, blok komen bersarang, closure multiline/assignment, atribut multiline, staticmethod Python, fungsi shell dalam case, nama Unicode Go, call signature TS dan arrow return JS.

- Blok doc berturutan melebihi dua baris, method/arrow/interface JS dan TS, pengecam Unicode, regex literal JS, string multiline Java/Kotlin/Swift/TOML/C#, heredoc PHP/Ruby, closure static/const Rust dan nama fungsi shell bertitik.

- Receiver, jenis fungsi, literal fungsi dan deklarasi berganda Go; subshell, shift aritmetik, heredoc tidak berpetik dan fungsi bersarang shell; lambda dan dokumentasi terpisah Python; penyembunyian summary melalui lesen/direktif; serta suffix `.bash`, `.zsh`, `.pyi`, `.mjs`, `.cjs`, `.mts` dan `.cts`.

- Code comment checker false positives and bypasses for Python docstrings and string literals, licence lines hiding summaries, shell functions/heredocs/positional parameters, and Go `@param`, unnamed/grouped parameters, interface methods, function types and raw strings.

### Added

- Code comment gate: new or changed comment blocks are limited to two lines, summary `//` comments are prohibited, every named parameter requires `@param`, and documentation is mandatory in the same change. Enforced on pull-request diffs by the `Code comment gate` workflow; see `docs/code-comment-standard.md` and `CONTRIBUTING.md`.


- Complete documentation index covering installation, CLI, MCP,
  configuration, architecture, security, benchmark method, limitations,
  troubleshooting, release history and contribution process.

## 0.0.10 — 2026-12-16

### Added

- One-line install, update and uninstall for Windows x64 and Linux
  x86_64 (#55, PR #56). macOS is not supported; the installer refuses
  there and no macOS asset is published.
- Cold MCP single-process path (PR #70): the MCP shell runs in the core
  process with no worker on the cold stdio relay/shared HTTP path. A
  worker remains for CLI `run_batch` and fallback `run`.

### Changed

- Windows `lajush run` uses the single-process core-shell path (C2,
  integrated in PR #67). A hard crash, abort or self-kill can end the
  parent/MCP session and every concurrent call; `LAJUSH_FORCE_WORKER=1`
  restores a worker for `lajush run`. This hard-crash divergence is
  documented in the v0.0.10 release notes.
- Resource caps bound long-running sessions: retired engines are capped
  at one per MCP session (#49, PR #59; tightened in PR #70), HTTP
  sessions at 64 with 30 idle minutes (#50, PR #62), queued MCP calls
  at 4x `LAJUSH_MAX_CALLS` and the idle engine pool at 4 (#51, PR #60),
  and old relay cores at two with dead cores reaped on request (#53,
  PR #61).
- Shell tasks run on a bounded blocking pool (D-2, #24, PR #34; default
  up to 48 concurrent per shell engine, `LAJUSH_MAX_SHELL_TASKS` 1-48 to
  lower). Tasks past the limit are rejected, not queued.

### Fixed

- A shell death or channel disconnect received after a call's deadline
  is now reported as the timeout it was, not as the shell dying. The
  deadline and cancel flag are checked again when the death is
  received in the core-shell, worker-session and single-process paths,
  with deterministic regression tests for death before, at and after
  the deadline (PR #71).
- Finished thread handles are pruned and free threads reused (#52,
  PR #63).
- Cut-output summaries keep middle errors, the delta notice is trimmed,
  and pointer lifetime handling is fixed (#54, PR #58). Output accuracy
  was verified at 46/46 required facts with 98.94% token saving on the
  accuracy corpus.
- Outer host `ENOSPC`/`EPIPE` output failures are reported instead of
  exiting 0 (#21, PR #27).
- awk correctness: file and pipe with the same name coexist (#17,
  PR #28); stdout/stderr on a closed descriptor fails with EBADF at
  finish (#18, PR #29); fatal cleanup ordering for pipes, pending
  stdout and file flush (#16, PR #30); paragraph-mode newline separator
  only for one-ASCII-character FS (#19, PR #31); `BEGINFILE` runs
  before a cannot-open fatal (#20, PR #32); getline on closed stdin
  reports EBADF like gawk (#36, PR #39); output pipes stream and report
  `Broken pipe` (#15, PR #40 and PR #42).
- Update/relay hardening (#25, PR #35 and PR #38): zombie swap-lock
  holders lose the lock, single version probe, stale pointer temp
  sweep, whole Windows exit status, stage lock across download,
  bounded downloads, same-tag relay pickup, pointer floor by lane, and
  the HTTP server-start update step.

### Known limitations

- The absolute <=5.0 ms fresh-process startup target was not met and is
  not claimed (NOT ACHIEVED). Issue #26 closed on the combined gate
  (median <=22.408 ms, p95 <=24.650 ms, Git Bash ratio <=1.00x, empty2
  ratio <=2.00x), passed in 3/3 valid Windows CI sessions at n=120 per
  lane.
- The sustained >=24-hour soak (#66) is WAIVED/INCOMPLETE, not PASS.
- macOS is not supported.
- The single-process hard-crash divergence described above remains.
- Full evidence, benchmark figures and limitation detail are recorded
  in `release-notes/v0.0.10.md`.

## 0.0.9 — 2026-12-14

### Fixed

- Awk flush and finalisation errors on covered redirect paths are reported
  instead of being silently discarded.

### Known limitations

- Outer-host `ENOSPC`/`EPIPE` output failures could still go unreported
  (#21), and scheduler starvation under heavy parallel load remained open
  (D-2).
- Awk pipe streaming, fatal cleanup ordering, same-name file/pipe handling,
  closed-stdout handling, multibyte paragraph-mode separators and
  `BEGINFILE` ordering still differed from gawk in recorded edge cases.
- Update/relay limitations in `docs/releases.md` still applied, including
  Windows child exit codes over 255 being reported as 1.
- Fresh-process startup was a qualified relative-gate pass; the absolute
  5.0 ms target was not achieved and was not claimed.

## 0.0.8 — 2026-12-12

### Changed

- Release-lane build published for Windows and Linux with checksum-covered
  assets. Historical benchmark records in `docs/fastsh-comparison.md` were
  measured against this version.

## 0.0.1-alpha.7 — 2026-12-11

### Added

- MCP Streamable HTTP transport on a loopback address with bearer-token
  authentication and session headers.
- Relay operation by default, with movement to an updated core without a
  client restart.
- Claude Code shell-tool denial entries during client installation.

## 0.0.1-alpha.6 — 2026-12-11

### Added

- `lajush usage` reporting for supported Claude Code transcript files.

### Fixed

- MCP tools accept and ignore `run_in_background` and `description` inputs
  sent by clients.
- Bundled commands end with status 141 when their output reader closes the
  pipe, matching the recorded platform behaviour.

## 0.0.1-alpha.5 — 2026-12-11

### Changed

- Alpha-lane build published with checksum-covered Windows and Linux assets.

## 0.0.1-alpha.4 — 2026-12-11

### Changed

- Alpha-lane build published with checksum-covered Windows and Linux assets.

## 0.0.1-alpha.3 — 2026-12-11

### Changed

- Alpha-lane build published with checksum-covered Windows assets.

## 0.0.1-alpha.2 — 2026-12-11

### Changed

- Alpha-lane build published with checksum-covered Windows assets.

## 0.0.1-alpha.1 — 2026-12-10

### Added

- First published alpha build with checksum-covered Windows assets.
