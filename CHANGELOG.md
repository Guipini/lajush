# Changelog

All notable changes to lajush are recorded here. Release notes in
`release-notes/` carry the full evidence and limitations for each
published version.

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
