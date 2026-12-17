# MCP reference

Status: current for v0.0.10
Owner role: Documentation
Review date: 16 December 2026

## Transports

The default transport is JSON-RPC 2.0 over standard input and output, one message per line. Streamable HTTP is available only on a loopback address through `lajush mcp --http 127.0.0.1:<port>` at `/mcp`.

HTTP requests require a bearer token. The token is supplied through `LAJUSH_HTTP_TOKEN`; when unset, a token is printed to standard error at startup. Non-loopback origins are refused. Sessions use the `Mcp-Session-Id` header, and `DELETE /mcp` ends a session. At most 64 sessions live at once; a further `initialize` receives `503` with `Retry-After`. A session idle for 30 minutes by default is ended when the next message is posted, unless a request is still running. No server-sent stream is offered; each request is answered in the response body.

## Tools

### `run`

Runs one bash command line in a fresh shell. Required input is `command`; optional inputs include `cwd` and `timeout_ms`; when `timeout_ms` is omitted, `LAJUSH_TIMEOUT_MS` applies, defaulting to 120000 ms (120 seconds). The response contains standard output, standard error when present and a final status line.

### `run_batch`

Runs multiple independent command lines concurrently. Required input is `commands`; optional inputs include shared `cwd`, `timeout_ms` (same 120-second server default), `fail_fast` and dependency ordering through `after`. Results retain input order and end with a batch summary.

## Linux: the warm MCP path is the fast path

On Linux, agents should run commands through the MCP `run` and
`run_batch` tools, not by starting `lajush run` for each command. The
MCP server stays resident, so a call pays no process start; each
`lajush run` CLI call starts a fresh process and worker.

Measured on one Linux virtual machine with lajush 0.0.10 (n=50 per
case, interleaved with native bash, machine under load, so treat the
absolute values as indicative, not a guarantee): MCP warm `true`
median 0.15 ms and `echo hello` median 0.10 ms, against `lajush run`
cold medians of about 6.3 ms and 6.0 ms and `bash -c` medians of about
3.1 ms. The cold CLI therefore costs roughly 3 ms more per command
than a new native bash, while the warm MCP path is roughly an order
of magnitude faster than either cold path for small commands. Large
commands are dominated by their own work and the difference matters
less. The Linux benchmark gate in CI (`bench-linux.yml`, see
[Benchmark](benchmark.md)) re-measures cold CLI, MCP warm, `run_batch`,
resident memory and reply bytes against native bash on every change
to `dev`, so these numbers are checked rather than assumed.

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
