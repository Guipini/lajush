# Changelog

All notable changes to lajush are recorded here. Release notes in
`release-notes/` carry the full evidence and limitations for each
published version.

## 0.0.10 — 2026-12-16

### Fixed

- A shell death or channel disconnect received after a call's deadline
  is now reported as the timeout it was, not as the shell dying. The
  deadline and cancel flag are checked again when the death is
  received in the core-shell, worker-session and single-process paths,
  with deterministic regression tests for death before, at and after
  the deadline.
