# Configuration

Status: current for v0.0.10, except the unreleased `LAJUSH_VERSION` grammar refusal and `LAJUSH_REDACT_SECRETS` noted below
Owner role: Documentation
Review date: 19 December 2026

Configuration is supplied through command options and environment variables.
Set environment variables in the agent-client process that starts lajush.
Command options take precedence where both forms exist. Secrets must not be
placed in command lines, repository files or logs.

## Output and concurrency

| Variable | Purpose |
|---|---|
| `LAJUSH_OUTPUT_CAP` | Most bytes of an output stream shown whole; default 30000 (4096 in v0.0.10). Of a longer stream at most 8000 bytes are shown: its first and last lines, a summary, and the command that prints the next part. One MCP or `run_batch` reply holds at most 48000 bytes of output, or 1.6 times this if that is more; its longest streams are cut first. See [MCP server](mcp.md#what-a-reply-shows). |
| `LAJUSH_FOLD` | Set to `off` to show runs of routine lines (tests that passed, crates compiled, the same line again) in full. By default, in a stream past 4096 bytes, the first line of such a run stays and the others are counted. It also turns off the headings that search hits in one file and paths in one folder get in place of the name on every line. Unreleased. |
| `LAJUSH_OUTPUT_DIR` | Directory for complete-output files named by cut replies. |
| `LAJUSH_OUTPUT_FILE_CAP` | Maximum bytes in one complete-output file; default 16 MiB. |
| `LAJUSH_OUTPUT_TOTAL_CAP` | Maximum total bytes retained for complete-output files; default 256 MiB, oldest removed first. |
| `LAJUSH_MAX_CALLS` | Maximum concurrent MCP or batch calls; default one per logical processor. |
| `LAJUSH_MAX_SHELL_TASKS` | Maximum admitted shell tasks per engine, from 1 to 1024; default 1024. Tasks past the limit are rejected. |
| `LAJUSH_TIMEOUT_MS` | Default MCP command timeout in milliseconds; default 120000 (120 seconds), accepted range 1 to 86400000. A per-call `timeout_ms` overrides it. This differs from the one-day CLI default. |
| `LAJUSH_FRAME_LIMIT` | Largest command frame in bytes; default 16 MiB, minimum 64 KiB. |
| `LAJUSH_DRAIN_MS` | Time to wait for output pipes to close after a command ends; default 200 ms, maximum 60000 ms. A background process holding the pipes past the limit is reported rather than waited for; what the command itself wrote is always in its reply, whatever the limit. |
| `LAJUSH_READY_MS` | Time a new shell or relay core may take to become ready; default 10000 ms, accepted range 1 to 600000 ms. |
| `LAJUSH_SAME_MIN` | Minimum repeated-output size for a same-output note; default 4096 bytes (1024 in v0.0.10). A command asked for once more after such a note gets its output. Set to `off` to disable same-output and changed-output notes. |
| `LAJUSH_DELTA` | Set to `off` to disable changed-line output; the changed notice remains. |
| `LAJUSH_CACHE` | Set to `off` to disable the in-memory answer cache for eligible read-only pipelines. |
| `LAJUSH_REDACT_SECRETS` | Secret-shaped output and `run_batch` command headers are redacted by default before they are returned, summarised or kept in a complete-output file (unreleased). Set to `off` for exact output. `lajush run --cap 0` is always uncut and unredacted. See [Security model](security.md) for the covered shapes and limits. |

## Execution and MCP

| Variable | Purpose |
|---|---|
| `LAJUSH_FORCE_WORKER` | Set to `1` to use a worker process for `lajush run` where supported. |
| `LAJUSH_HTTP_TOKEN` | Bearer token for loopback MCP HTTP. When unset, a token is printed to standard error at startup. |
| `LAJUSH_HTTP_IDLE_MS` | Idle lifetime of an HTTP MCP session in milliseconds; default 30 minutes. A session with a running request is not expired. |
| `LAJUSH_SHARED` | Set to `on` to use one shared core for compatible MCP clients. |
| `LAJUSH_PIPE` | Names a shared-core pipe explicitly. Clients sharing a pipe also share the starting client's environment. |
| `LAJUSH_CORE_IDLE_MS` | Idle lifetime for a shared core in milliseconds; default ten minutes. |
| `LAJUSH_RELAY` | Set to `off` to disable relay operation and update movement without restart. |

## Built-in web search

| Variable | Purpose |
|---|---|
| `LAJUSH_WEBSEARCH_URL` | Replaces the Marginalia Search endpoint used by the built-in `websearch` command. |
| `MARGINALIA_API_KEY` | Key for the built-in `websearch` command. When unset, the shared `public` key is used and may be rate-limited. Treat a personal key as a secret. |

## Update and installation

| Variable | Purpose |
|---|---|
| `LAJUSH_UPDATE` | Set to `off` to disable automatic update checks. |
| `LAJUSH_UPDATE_CHECK_SECS` | Automatic update-check interval in seconds; default one hour. |
| `LAJUSH_PREFIX` | Installer prefix. Defaults are `~/.local` on Linux and `%LOCALAPPDATA%\lajush` on Windows. |
| `LAJUSH_VERSION` | Pins an installer release tag: `vX.Y.Z`, `vX.Y.Z-alpha.N` or `vX.Y.Z-beta.N`. Any other value is refused before downloading (unreleased; the published v0.0.10 installer assets predate this refusal). |
| `LAJUSH_BOOTSTRAP_BASE_URL` | Overrides the documented one-liners' pinned download base for a trusted mirror or testing; must be an `https://` or `file://` URL. When set without `LAJUSH_RELEASE_BASE_URL`, the same base is used for the program download. |
| `LAJUSH_NO_CLIENT_INSTALL` | Set to `1` to skip agent-client configuration during scripted installation. |
| `LAJUSH_NO_PATH` | Set to `1` to skip PATH modification during scripted installation. |
| `LAJUSH_RELEASE_BASE_URL` | Overrides the installer download base URL for a mirror or testing; must be `https://` or `file://`. The downloaded program is still verified against `SHA256SUMS` from that base. |
| `LAJUSH_FORCE_DOWNLOAD` | Set to `1` to make installer update download the release instead of delegating to `lajush update`. |
| `LAJUSH_MODE` | Installer mode when no mode argument is supplied: `install`, `update` or `uninstall`. A mode argument takes precedence. |

Variables used only for process identity, build identity, tracing and test
control are not a supported configuration interface and may change without a
compatibility commitment. Invalid values for validated settings are errors that
name the variable; they are not silently replaced with defaults.
