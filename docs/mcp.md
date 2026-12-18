# MCP reference

Status: current for v0.0.10
Owner role: Documentation
Review date: 16 December 2026

## Transports

The default transport is JSON-RPC 2.0 over standard input and output, one message per line. Streamable HTTP is available only on a loopback address through `lajush mcp --http 127.0.0.1:<port>` at `/mcp`.

HTTP requests require a bearer token. The token is supplied through `LAJUSH_HTTP_TOKEN`; when unset, a token is printed to standard error at startup. Non-loopback origins are refused. Sessions use the `Mcp-Session-Id` header, and `DELETE /mcp` ends a session. At most 64 sessions live at once; a further `initialize` receives `503` with `Retry-After`. A session idle for 30 minutes by default is ended when the next message is posted, unless a request is still running. No server-sent stream is offered; each request is answered in the response body.

## Tools

Discovery is two-stage: `tools/list` returns compact descriptions so the
tool definitions cost little context on every turn, and this page carries
the full semantics.

### `run`

Runs one bash command line in a fresh shell: `cd`, variables and functions
do not carry over between calls, and standard input is empty. Required input
is `command`; optional inputs include `cwd` (default: the server's working
directory) and `timeout_ms`; when `timeout_ms` is omitted,
`LAJUSH_TIMEOUT_MS` applies, defaulting to 120000 ms (120 seconds). On
timeout the command and everything it started are stopped. The response
contains standard output, then standard error after a `[stderr]` line when
present, then a final status line such as `[exit 0 · 12 ms]`. Long output
keeps its first and last lines; its `[... cut: <command> ...]` line prints
the rest from a file. Output given before may come as a
`[same output as ...]` note or as the lines that changed
(`[stdout changed since ...]`), each naming a file with all of it; a
`· cached` mark means the answer came from memory. Calls sent together run
side by side. Work left in the background (`cmd &`) keeps running until the
server exits; its later output is dropped.

### `run_batch`

Runs multiple command lines side by side, each in its own fresh shell.
Required input is `commands`; optional inputs include shared `cwd`,
`timeout_ms` per command (same 120-second server default, stopping the
command and everything it started), `fail_fast` (once a command fails, do
not start the ones still waiting; default false) and dependency ordering
through `after`: for each command in turn, the numbers, as in its `[n]`
line, of earlier commands it waits for; when one of them did not exit 0 it
is not run, and only the order changes. At most `LAJUSH_MAX_CALLS` commands
run at once (one per logical processor by default); the rest wait their
turn. Results retain input order, each part headed `[n] command` with its
output and status, and end with a `[batch: ...]` summary. The call is an
error only when no command exited 0. The summary carries the batch elapsed time; a part's exit status omits that command's own elapsed time.

## Concurrency and output

Concurrent calls are bounded by `LAJUSH_MAX_CALLS`, defaulting to one per logical processor. Excess calls wait in a queue of at most four times that many calls; a call past that limit is refused immediately. Output cutting preserves the beginning and end of long streams, removes colour codes and overwritten carriage-return text, and names a file containing the complete output when truncation occurs. Cut replies can include a summary of files and error or warning lines. Repeated and changed output can be reported by reference or as changed lines; see [Configuration](configuration.md) for the controls and retention limits. Eligible read-only pipelines over unchanged files can be answered from memory and are marked `cached` in the status line.

## Isolation limitation

The MCP shell runs in the core process on the cold path. A hard crash, abort or self-kill can terminate the MCP session and concurrent calls. MCP execution is therefore not equivalent to process-isolated execution.

## Relay and shared core

By default, standard-input/output MCP operation uses a relay so a later
request can move to an updated core without restarting the client. With
`LAJUSH_SHARED=on`, compatible clients share one core. Shared operation also
shares the environment of the client that started the core unless clients are
joined explicitly through `LAJUSH_PIPE`. See [Releases and updates](releases.md)
and [Configuration](configuration.md).
