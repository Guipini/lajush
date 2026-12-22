# Command-line reference

Status: current for v0.0.10, except the unreleased Linux bounded release proof, one-call worker shell, worker settings read and secret redaction noted under `run`
Owner role: Documentation
Review date: 19 December 2026

## Commands

| Command | Purpose |
|---|---|
| `lajush --version` | Print version, release lane and build identifier. |
| `lajush run [option]... <command>` | Run one bash command line and exit with the command status. |
| `lajush run_batch [option]... <command>...` | Run independent command lines concurrently and report each result in input order. |
| `lajush mcp` | Serve MCP over standard input and output. |
| `lajush mcp --http 127.0.0.1:<port>` | Serve MCP Streamable HTTP on a loopback address. |
| `lajush install [--dry-run] [client...]` | Configure supported agent clients. |
| `lajush uninstall [--dry-run] [client...]` | Remove agent-client configuration. |
| `lajush update [--rollback]` | Apply a newer release in the current lane or return to the previous version. |
| `lajush usage <transcript.jsonl>...` | Report token and tool-call usage from supported transcript files. |
| `lajush hook <client>` | Answer a supported client shell-tool hook. |

## `run`

Options: `--cwd <dir>`, `--cap <bytes>`, `--timeout-ms <ms>` and `--file <path>`. Use `--` before a command that begins with an option-like word. `--file -` reads the command line from standard input. The default timeout is one day. A cap of `0` disables output cutting and redaction; otherwise secret-shaped output is redacted by default (`LAJUSH_REDACT_SECRETS=off` restores exact output, unreleased), a stream of up to `--cap` bytes (30,000 by default) is written whole, and of a longer one the first and last parts remain (8000 bytes at most) and a named file holds the complete stream as returned. Without `--file -`, the command receives standard input. The command runs as `bash -c` runs it, so a `trap ... EXIT` handler runs when it ends (unreleased); a command that is timed out or cancelled is killed and runs no handler. Exit status is the command status, `124` for timeout, `125` when the command cannot run, `137` when the shell is killed, `141` for a closed output pipe and `2` for another output-write failure.

On Linux, a clean `run` releases its worker only after proving nothing the command started is still running. Before the worker starts, the one-shot CLI process marks itself a child subreaper when it has no children yet, so work orphaned by an intermediate parent — including a daemon that starts its own session — is reparented to the CLI instead of init. The proof then walks only the worker's children tree and the CLI's own children, in bounded passes with the worker stopped, instead of scanning every process in `/proc`; leftovers it names are ended and confirmed gone, with a further sweep for children reparented by those deaths, before the worker stops. Only a settled pass — no new leftover and no death first seen in it — within the pass cap proves the worker alone; a first pass that names no leftover and no death also proves it once a recheck of the CLI's own children is clean, because the stopped worker's only possible miss is an orphan reparented to the CLI while the worker's children were read, which that recheck names. Any doubt after the guard is armed — the cap reached while leftovers or deaths are still arriving, a stat or task list that cannot be read, the worker no longer the CLI's running child, or a leftover not confirmed gone — fails closed as not-alone and the worker stops; it never falls back to a session scan that orphaned leftovers have already left. The full session scan is used only when the guard could not be armed, and a failed arm removes the subreaper mark again. This is containment of leftovers, not a sandbox: a command runs with the user's authority and can ask another service manager to start work outside the tree, as the security model states. Limit: this bounded proof is unreleased and absent from the published v0.0.10 program until a later release. The worker for a `run` call is likewise told one call is expected, so it spends its prepared shell on that call instead of cloning it first; a further request to such a worker rebuilds a fresh shell and is served as usual. A worker also reads only the settings it uses (`LAJUSH_FRAME_LIMIT`, `LAJUSH_DRAIN_MS` and `LAJUSH_MAX_SHELL_TASKS`); the CLI still validates the whole configuration before the command runs, so a bad value elsewhere is still status `2`. This is unreleased and absent from v0.0.10 until a later release.

## `run_batch`

Options: `--cwd <dir>`, `--cap <bytes>`, `--timeout-ms <ms>`, `--file <path>`, `--fail-fast` and repeatable `--after <list>`. With `--file`, commands are read one per line and blank lines are skipped. `--after` lists earlier command numbers for each command in turn; a command waiting on a non-zero result is not run. A stream of up to `--cap` bytes (30,000 by default) is shown whole; when all of them together pass 48,000 bytes, or 1.6 times the cap if that is more, the longest are cut first, each to at least 2048 bytes. Routine lines are counted as in the MCP tools ([What a reply shows](mcp.md#what-a-reply-shows)). A part's header is the first line of its command, 100 characters at most. At most `LAJUSH_MAX_CALLS` commands run at once, in a pool of warm workers reused across the batch: one worker per place, each command in a fresh shell, so `cd`, variables and functions do not carry over and a command that ends its shell ends only its worker. Work left in the background runs on while the batch continues and ends by the time the batch ends, with its worker; past sixteen retired workers in one place the oldest background work ends first. Each part's exit status omits that command's own elapsed time; the `[batch: ...]` summary carries the batch elapsed time. Secret-shaped values in each echoed command header are redacted by default (`LAJUSH_REDACT_SECRETS=off` restores the exact header, unreleased). Commands receive no standard input. Exit status is `0` only when every command exits `0`; otherwise `1`, except usage or output-write failure (`2`) and closed output pipe (`141`).

## Client configuration

Supported client identifiers in v0.0.10 are `claude-code`, `claude-desktop`, `cursor`, `devin`, `antigravity`, `zcode`, `omp`, `pi`, `codex`, `grok` and `opencode`. Unreleased: `kilo`, `gemini`, `qwen`, `copilot-cli`, `droid`, `kiro`, `kimi`, `qoder`, `cline`, `amp` and `zed`. [Agent clients](clients.md) lists what each one gets. A dry run reports planned changes before configuration is modified.

## `usage`

`lajush usage <transcript.jsonl>...` reports prompts, model calls, token use,
tool-call counts, result bytes and repeated calls from supported Claude Code
transcript files. Exit status is `0` when the report is printed, `1` when a
transcript cannot be read and `2` for a usage error.

## Update and hooks

`lajush update` applies a newer release from the current lane.
`lajush update --rollback` returns to the previous version; running rollback
again moves forward. `lajush hook <client>` is an integration entry point for
supported client shell-tool hooks, not an interactive command.
