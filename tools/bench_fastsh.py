#!/usr/bin/env python3
"""Pinned fastsh v1.5.0 vs lajush vs native Git Bash / PowerShell 7.

Methodology (Brian gate, 15 Dec 2026):
- n=1000 per lane, per command, per temperature (warm and process-cold).
  "Cold" means a fresh process; it is not filesystem-cache-cold or
  machine-cold. Warm means one persistent initialized process/session
  per lane for the whole run (never restarted between batches), after
  an unmeasured warm-up per command.
- Timing contract (monotonic time.perf_counter_ns; fixture creation,
  output comparison and aggregation are outside the interval):
    warm MCP:    before submitting the request -> complete matching
                 (request-id) response received.
    warm shell:  before submitting the command -> complete output and
                 the unique per-invocation completion marker received.
                 The marker carries the command exit status captured
                 before the marker is emitted; marker/framing overhead
                 is included and never subtracted. This measures the
                 persistent-shell invocation path, not pure command
                 execution.
    cold MCP:    before process creation -> first complete matching
                 command response (spawn + initialize + initialized
                 notification + call all inside). Teardown excluded.
    cold native: before process creation -> process exited and output
                 captured (exit included; this lifecycle asymmetry
                 against cold MCP is disclosed, not hidden).
  The strongest direct comparison is lajush MCP vs fastsh MCP; native
  lanes are reference baselines over a different interface.
  Configurations measured: LAJUSH_CACHE=off, LAJUSH_SAME_MIN=off (every
  lajush call does the work), FASTSH_NO_METRICS=1; not necessarily
  default user configurations. The diagnostic lane `lajush-relayoff`
  additionally sets LAJUSH_RELAY=off and LAJUSH_SHARED=off, so a cold
  sample is the MCP server plus its worker with no relay/core process
  in front: run it beside `lajush` (for example
  --lanes lajush,lajush-relayoff,fastsh) to price the relay layer.
  It is a diagnostic, not a shipped configuration, and adding it
  changes the lane rotation, so its run is not the pinned 4-lane
  comparison.
- Counterbalanced batches of 50 (20 rotations per cell, exact ordinal
  balance for 4 lanes). Outliers kept; failures counted, never
  replaced. Scheduled = attempted + unattempted; attempted =
  successful + failed, reported per cell. Percentiles are
  nearest-rank over successful samples only, with failure counts
  beside them. Raw samples checkpoint incrementally to
  bench-raw.jsonl so a timeout still leaves partial evidence; an
  incomplete cell is not a valid comparative result.
- Correctness: exit status and expected output validated per sample.
  grep -n prints "299:line 299"; Select-String prints its formatted
  match (path/line number/line) - validation requires the line number
  299 and the matched text in both, the full fixture is searched, and
  no newline/format normalization is applied beyond that check.
  The pwsh lane passes -NoEmphasis: PowerShell 7 Select-String
  highlights matches with ANSI escape sequences by default, and
  $PSStyle.OutputRendering does not strip them from output captured
  outside the PowerShell host (this harness reads pwsh stdout through
  a pipe), so the match-299 line arrived as
  "f300.txt:299:<ESC>[7mline 29<ESC>[0m9" and the expected substring
  "line 299" was never present - all 2000 pwsh grep samples failed in
  run 49515896468 while every other lane passed. grep emits no colour
  when piped, so -NoEmphasis is the equivalent configuration, not a
  favour to the pwsh lane. A failed sample records why: ok=false rows
  carry an "error" field (exit status / stderr / output snippet with
  escapes visible, truncated), and the first failure per cell plus
  any warm-up failure is printed to the log.
- Extra warm lanes: 20 x `echo x` as one MCP `run_batch` call for
  lajush/fastsh and 20 sequential warm-shell calls for Git Bash/pwsh,
  plus `seq 1 100000` (pwsh `1..100000`) for returned-output size.
  Interfaces differ by design and are labelled in the summary; the
  batch/output sample counts are recorded beside every cell.
- Output size: every raw row carries out_chars/out_bytes, the size of
  the text returned to the caller for that sample (MCP tool-result
  text for lajush/fastsh, shell stdout without the completion marker
  for gitbash/pwsh), measured after the timing interval stops, so it
  cannot perturb the timing. It is a size proxy for agent token cost,
  not a tokenizer count: actual tokens depend on the tokenizer and on
  MCP/JSON-RPC framing outside the returned text. RSS/memory is not
  measured in this n=1000 timing run: there is no equivalent
  warm/cold measurement with the stdlib alone (a warm process can be
  sampled between batches, a process-cold sample has already exited
  or would need polling inside its own interval), and sampling inside
  the loop would perturb the timing it claims to measure. Memory
  needs a separate lane/run (warm working set sampled between
  batches, cold peak working set per fresh process), reported beside
  - never mixed into - these timing cells.

Usage (Windows CI):
  python tools/bench_fastsh.py --lajush target/release/lajush.exe \
      --fastsh fastsh/fastsh-windows-x86_64.exe --n 1000 --out bench-out
"""

import argparse
import json
import os
import platform
import statistics
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

MARKER = "@@LAJUSH-BENCH-END@@"  # + "-<seq>:<exit-status>" per invocation
CALL_TIMEOUT_S = 30

# bash command, PowerShell equivalent, expected output substring.
# Semantics matched: true/$null produce nothing and succeed; echo prints
# the same word; head/Get-Content -TotalCount print the first 5 lines;
# grep -n / Select-String print the matching line with its line number.
COMMANDS = [
    ("true", "$null", ""),
    ("echo hello-agent", "Write-Output hello-agent", "hello-agent"),
    ("head -5 f300.txt", "Get-Content f300.txt -TotalCount 5", "line 5"),
    ("grep -n 'line 29' f300.txt",
     "Select-String 'line 29' f300.txt -NoEmphasis", "line 299"),
]


def snippet(text, limit=400):
    """repr() of text, truncated: escapes stay visible in diagnostics."""
    shown = repr(text[:limit])
    if len(text) > limit:
        shown += f"... <{len(text)} chars total>"
    return shown


def check_sample(expected, text, failed, detail):
    """Validate one sample; return (ok, error-or-None)."""
    if failed:
        return False, detail or f"command failed; output={snippet(text)}"
    if expected not in text:
        return False, (f"expected {expected!r} not in output "
                       f"{snippet(text)}")
    return True, None


def output_sizes(text):
    """(chars, utf-8 bytes) of the text returned to the caller."""
    return len(text), len(text.encode("utf-8", "surrogatepass"))


def batch_argument(tools):
    """@param tools: MCP tools/list entries. Return run_batch list argument."""
    for tool in tools:
        if tool.get("name") == "run_batch":
            props = (tool.get("inputSchema") or {}).get("properties") or {}
            for name in ("commands", "cmds"):
                if name in props:
                    return name
    raise RuntimeError("run_batch commands/cmds argument not advertised")


def version_probe(argv):
    """@param argv: version command. Return its first output line."""
    try:
        out = subprocess.run(argv, capture_output=True, text=True, timeout=10)
        lines = (out.stdout or out.stderr).strip().splitlines()
        return lines[0] if lines else "unknown"
    except Exception as exc:
        return f"unknown ({type(exc).__name__})"


LANES = ("lajush", "lajush-relayoff", "fastsh", "gitbash", "pwsh")


def lane_env(lane, base):
    """The lajush environment for `lane`, over the shared `base`."""
    env = dict(base)
    if lane == "lajush-relayoff":
        env.update({"LAJUSH_RELAY": "off", "LAJUSH_SHARED": "off"})
    return env


def measure(fn):
    """Run `fn` inside the timing interval; return its sample.

    `fn` returns (text, failed, detail), or that plus the
    perf_counter_ns instant its interval ended (cold MCP, whose
    teardown must stay outside), or that plus an error string for a
    sample that raised before it could return. Returns
    (text, failed, detail, ms, error).
    """
    start = time.perf_counter_ns()
    try:
        out = fn()
    except Exception as exc:
        ms = (time.perf_counter_ns() - start) / 1e6
        return "", True, None, ms, f"{type(exc).__name__}: {exc}"[:500]
    end = out[3] if len(out) > 3 else time.perf_counter_ns()
    error = out[4] if len(out) > 4 else None
    return out[0], out[1], out[2], (end - start) / 1e6, error


def cold_mcp(exe, arg, work, env, cmd, factory=None):
    """One process-cold MCP sample: spawn, initialize, first call.

    The interval ends when the complete matching command response is
    received (or the attempt fails); closing the server is teardown
    and happens after that instant is taken, per the timing contract
    in the module docstring. Returns the 5-tuple `measure` accepts.
    """
    factory = Mcp if factory is None else factory
    server = None
    try:
        server = factory(exe, arg, work, env)
        text, failed, detail = server.call(cmd)
        return text, failed, detail, time.perf_counter_ns(), None
    except Exception as exc:
        end = time.perf_counter_ns()
        error = f"{type(exc).__name__}: {exc}"[:500]
        return "", True, None, end, error
    finally:
        if server is not None:
            server.close()


class Mcp:
    """One MCP stdio server (lajush arg 'command', fastsh arg 'cmd')."""

    def __init__(self, exe, arg, cwd, env_extra):
        env = dict(os.environ, FASTSH_NO_METRICS="1", **env_extra)
        self.arg = arg
        self.child = subprocess.Popen(
            [str(exe), "mcp"], cwd=cwd, env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True, bufsize=1)
        self.next_id = 1
        self.request("initialize", {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "bench", "version": "0"}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def send(self, msg):
        self.child.stdin.write(json.dumps(msg) + "\n")
        self.child.stdin.flush()

    def request(self, method, params):
        rid = self.next_id
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": rid, "method": method,
                   "params": params})
        while True:
            line = self.child.stdout.readline()
            if not line:
                raise RuntimeError("MCP server ended")
            reply = json.loads(line)
            if reply.get("id") == rid:
                return reply

    def call_tool(self, name, arguments):
        """@param name: tool name. @param arguments: tool arguments."""
        reply = self.request("tools/call", {
            "name": name, "arguments": arguments})
        result = reply.get("result") or {}
        text = "".join(c.get("text", "")
                       for c in result.get("content", []))
        failed = bool(result.get("isError")) or "[stderr]" in text
        detail = None
        if failed:
            detail = (f"MCP isError={bool(result.get('isError'))} "
                      f"[stderr]={'[stderr]' in text}; "
                      f"output={snippet(text)}")
        return text, failed, detail

    def call(self, bash_cmd):
        return self.call_tool("run", {self.arg: bash_cmd})

    def batch(self, commands):
        """@param commands: command lines for one run_batch call."""
        if not hasattr(self, "_batch_arg"):
            reply = self.request("tools/list", {})
            tools = (reply.get("result") or {}).get("tools", [])
            self._batch_arg = batch_argument(tools)
        return self.call_tool("run_batch", {self._batch_arg: commands})

    def close(self):
        try:
            self.child.kill()
            self.child.wait(timeout=5)
        except Exception:
            pass
        for stream in (self.child.stdin, self.child.stdout):
            try:
                stream.close()
            except Exception:
                pass


class WarmShell:
    """Persistent shell, one command per line, unique marker per call.

    stderr is merged into stdout so it can never block the pipe; error
    text lands in the captured output and fails validation. The marker
    line is "<MARKER>-<seq>:<status>" where status is the command exit
    status captured before the marker command runs ($? in bash,
    $LASTEXITCODE/$? in PowerShell). A missing marker, broken pipe or
    dead process raises, is recorded as a failure, and the lane is
    marked dead: later samples fail fast instead of silently becoming
    cold measurements.
    """

    def __init__(self, argv, cwd, kind):
        self.kind = kind  # "bash" or "pwsh"
        self.seq = 0
        self.dead = False
        self.child = subprocess.Popen(
            argv, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, text=True, bufsize=1)

    def call(self, cmd):
        if self.dead or self.child.poll() is not None:
            self.dead = True
            raise RuntimeError("warm shell is dead")
        self.seq += 1
        marker = f"{MARKER}-{self.seq}"
        if self.kind == "bash":
            marker_cmd = f'echo "{marker}:$?"'
        else:
            marker_cmd = (f"Write-Output \"{marker}:"
                          f"$(if ($?) {{ 0 }} else {{ 1 }})\"")
        try:
            self.child.stdin.write(cmd + "\n" + marker_cmd + "\n")
            self.child.stdin.flush()
        except (BrokenPipeError, OSError):
            self.dead = True
            raise
        text = []
        while True:
            line = self.child.stdout.readline()
            if not line:
                self.dead = True
                raise RuntimeError("warm shell ended before marker")
            stripped = line.strip()
            if stripped.startswith(marker + ":"):
                status = stripped[len(marker) + 1:]
                joined = "".join(text)
                detail = None
                if status != "0":
                    detail = (f"exit status {status}; "
                              f"output={snippet(joined)}")
                return joined, status != "0", detail
            text.append(line)

    def close(self):
        try:
            self.child.kill()
            self.child.wait(timeout=5)
        except Exception:
            pass
        for stream in (self.child.stdin, self.child.stdout):
            try:
                stream.close()
            except Exception:
                pass


def fresh_native(argv, cmd, cwd):
    out = subprocess.run(argv + [cmd], cwd=cwd, stdin=subprocess.DEVNULL,
                         capture_output=True, text=True,
                         timeout=CALL_TIMEOUT_S)
    failed = out.returncode != 0 or bool(out.stderr.strip())
    detail = None
    if failed:
        detail = (f"exit {out.returncode}; "
                  f"stderr={snippet(out.stderr, 300)}; "
                  f"stdout={snippet(out.stdout, 300)}")
    return out.stdout, failed, detail


def percentile(sorted_samples, q):
    # Nearest-rank: index = ceil(q/100 * n), 1-based.
    import math
    rank = max(1, math.ceil(q / 100 * len(sorted_samples)))
    return sorted_samples[rank - 1]


def summarize(samples, failures, out_chars=()):
    s = sorted(samples)
    sizes = sorted(out_chars)
    return {
        "n": len(samples), "failures": failures,
        "p50_ms": percentile(s, 50), "p95_ms": percentile(s, 95),
        "p99_ms": percentile(s, 99), "max_ms": s[-1],
        "mean_ms": statistics.fmean(s),
        "out_chars_p50": percentile(sizes, 50) if sizes else None,
        "out_chars_max": sizes[-1] if sizes else None,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lajush", required=True)
    ap.add_argument("--fastsh")
    ap.add_argument("--git-bash", default=r"C:\Program Files\Git\bin\bash.exe")
    ap.add_argument("--pwsh", default="pwsh")
    ap.add_argument("--n", type=int, default=1000)
    ap.add_argument("--batch", type=int, default=50)
    ap.add_argument("--lanes", default="lajush,fastsh,gitbash,pwsh")
    ap.add_argument("--out", default="bench-out")
    ap.add_argument("--lajush-sha", default=os.environ.get("GITHUB_SHA", "unknown"))
    args = ap.parse_args()
    lanes = args.lanes.split(",")
    unknown = [lane for lane in lanes if lane not in LANES]
    if unknown:
        ap.error(f"unknown lane(s) {unknown}; lanes are {', '.join(LANES)}")

    work = Path(tempfile.mkdtemp(prefix="lajush-bench-"))
    (work / "f300.txt").write_bytes(
        "".join(f"line {i}\n" for i in range(1, 301)).encode())

    lajush_env = {"LAJUSH_CACHE": "off", "LAJUSH_SAME_MIN": "off"}

    def warm_runner(lane):
        if lane in ("lajush", "lajush-relayoff", "fastsh"):
            m = (Mcp(args.lajush, "command", work,
                     lane_env(lane, lajush_env))
                 if lane != "fastsh" else Mcp(args.fastsh, "cmd", work, {}))
            return {"call": lambda c: m.call(c[0]), "close": m.close,
                    "batch": lambda: m.batch(["echo x"] * 20),
                    "output": lambda: m.call("seq 1 100000")}
        if lane == "gitbash":
            w = WarmShell([args.git_bash, "--noprofile", "--norc"], work,
                          "bash")
            cmd = lambda c: c[0]
            output_cmd = "seq 1 100000"
        else:
            w = WarmShell([args.pwsh, "-NoProfile", "-NonInteractive",
                           "-Command", "-"], work, "pwsh")
            cmd = lambda c: c[1]
            output_cmd = "1..100000"

        def batch():
            texts, failed, detail = [], False, None
            for _ in range(20):
                text, one_failed, one_detail = w.call(
                    "echo x" if lane == "gitbash" else "Write-Output x")
                texts.append(text)
                failed = failed or one_failed
                detail = detail or one_detail
            return "".join(texts), failed, detail

        return {"call": lambda c: w.call(cmd(c)), "close": w.close,
                "batch": batch, "output": lambda: w.call(output_cmd)}

    def cold_call(lane, cmd):
        if lane in ("lajush", "lajush-relayoff"):
            return cold_mcp(args.lajush, "command", work,
                            lane_env(lane, lajush_env), cmd[0])
        if lane == "fastsh":
            return cold_mcp(args.fastsh, "cmd", work, {}, cmd[0])
        if lane == "gitbash":
            return fresh_native([args.git_bash, "-c"], cmd[0], work)
        return fresh_native(
            [args.pwsh, "-NoProfile", "-NonInteractive", "-Command"],
            cmd[1], work)

    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    raw = []          # {lane, temperature, command, ms, ok, out_chars,
    #                    out_bytes[, error]}
    failures = {}     # (lane, temperature, command) -> count
    reported = set()  # cells whose first failure already hit the log
    checkpoint = open(out_dir / "bench-raw.jsonl", "w")

    def record(lane, temperature, cmd, fn):
        # measure stops the interval where the timing contract says:
        # at the complete response for cold MCP (teardown after it),
        # at return for the other lanes. Validation and output sizing
        # stay outside either way.
        text, failed, detail, ms, error = measure(fn)
        if error is None:
            ok, error = check_sample(cmd[2], text, failed, detail)
        else:
            ok = False
        out_chars, out_bytes = output_sizes(text)
        row = {"lane": lane, "temperature": temperature,
               "command": cmd[0], "ms": ms, "ok": ok,
               "out_chars": out_chars, "out_bytes": out_bytes}
        if not ok:
            row["error"] = error
            key = (lane, temperature, cmd[0])
            failures[key] = failures.get(key, 0) + 1
            if key not in reported:
                reported.add(key)
                print(f"FAILURE {lane} {temperature} {cmd[0]}: {error}",
                      flush=True)
        raw.append(row)
        checkpoint.write(json.dumps(row) + "\n")
        checkpoint.flush()

    # Warm: persistent runners, unmeasured warm-up, counterbalanced batches.
    runners = {lane: warm_runner(lane) for lane in lanes}
    try:
        for lane in lanes:
            for cmd in COMMANDS:
                # Warm-up, unmeasured; a failure here means the counted
                # samples will fail too, so say so in the log at once
                # instead of after n=1000 (run 49515896468).
                try:
                    text, failed, detail = runners[lane]["call"](cmd)
                    ok, error = check_sample(cmd[2], text, failed, detail)
                except Exception as exc:
                    ok, error = False, f"{type(exc).__name__}: {exc}"[:500]
                if not ok:
                    print(f"WARM-UP FAILURE {lane} {cmd[0]}: {error}",
                          flush=True)
        for cmd in COMMANDS:
            done = {lane: 0 for lane in lanes}
            batch_no = 0
            while any(done[lane] < args.n for lane in lanes):
                order = lanes[batch_no % len(lanes):] + lanes[:batch_no % len(lanes)]
                for lane in order:
                    take = min(args.batch, args.n - done[lane])
                    for _ in range(take):
                        record(lane, "warm", cmd,
                               lambda lane=lane, cmd=cmd: runners[lane]["call"](cmd))
                    done[lane] += take
                batch_no += 1
        extra = (
            ("batch", "20x echo x", "x", min(50, max(2, args.n // 2))),
            ("output", "seq 1 100000", "100000",
             min(20, max(2, args.n // 10))),
        )
        for temperature, label, expected, count in extra:
            cmd = (label, label, expected)
            for _ in range(count):
                for lane in lanes:
                    record(lane, temperature, cmd,
                           lambda lane=lane, temperature=temperature:
                           runners[lane][temperature]())
    finally:
        for runner in runners.values():
            runner["close"]()

    # Process-cold: fresh process per sample, same batching.
    for cmd in COMMANDS:
        done = {lane: 0 for lane in lanes}
        batch_no = 0
        while any(done[lane] < args.n for lane in lanes):
            order = lanes[batch_no % len(lanes):] + lanes[:batch_no % len(lanes)]
            for lane in order:
                take = min(args.batch, args.n - done[lane])
                for _ in range(take):
                    record(lane, "cold", cmd,
                           lambda lane=lane, cmd=cmd: cold_call(lane, cmd))
                done[lane] += take
            batch_no += 1

    summary = {}
    cells = [(temperature, cmd) for temperature in ("warm", "cold")
             for cmd in COMMANDS]
    cells += [("batch", ("20x echo x",) * 2),
              ("output", ("seq 1 100000",) * 2)]
    for lane in lanes:
        for temperature, cmd in cells:
                ok_rows = [r for r in raw
                           if r["lane"] == lane
                           and r["temperature"] == temperature
                           and r["command"] == cmd[0] and r["ok"]]
                samples = [r["ms"] for r in ok_rows]
                fails = failures.get((lane, temperature, cmd[0]), 0)
                key = f"{lane}|{temperature}|{cmd[0]}"
                attempted = len(samples) + fails
                entry = (summarize(samples, fails,
                                   [r["out_chars"] for r in ok_rows])
                         if samples
                         else {"n": 0, "failures": fails,
                               "out_chars_p50": None,
                               "out_chars_max": None})
                scheduled = (args.n if temperature in ("warm", "cold")
                             else attempted)
                entry.update(scheduled=scheduled, attempted=attempted,
                             successful=len(samples),
                             unattempted=scheduled - attempted)
                summary[key] = entry

    env_info = {
        "measured_at_utc": datetime.now(timezone.utc).isoformat(),
        "lajush_source_sha": args.lajush_sha,
        "versions": {
            "lajush": version_probe([args.lajush, "--version"]),
            "fastsh": (version_probe([args.fastsh, "--version"])
                       if args.fastsh else "not measured"),
            "git_bash": version_probe([args.git_bash, "--version"]),
            "pwsh": version_probe(
                [args.pwsh, "-NoProfile", "-NonInteractive", "-Command",
                 "$PSVersionTable.PSVersion.ToString()"]),
        },
        "extra_lanes": "batch: 20x echo x, one MCP run_batch call for "
                       "lajush/fastsh, 20 sequential warm-shell calls "
                       "for gitbash/pwsh; output: seq 1 100000 "
                       "(pwsh 1..100000), returned text sized after "
                       "timing; token proxy is bytes/4, not a tokenizer",
        "fastsh_pin": "v1.5.0",
        "fastsh_sha256": "046610d0efe44779a141b7a0841a88f02cd82d963743ce61c731a7d918d3d89d",
        "platform": platform.platform(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
        "n_per_lane_command_temperature": args.n,
        "percentile": "nearest-rank over successful samples",
        "lanes": lanes,
        "cold_definition": "fresh process spawn+initialize+first completed "
                           "command; MCP teardown excluded (the interval "
                           "ends at the complete response, before close), "
                           "native ends at process exit; not "
                           "filesystem/machine cold. lajush-relayoff is a "
                           "diagnostic lane (LAJUSH_RELAY=off, "
                           "LAJUSH_SHARED=off), not the shipped default",
        "output_size": "out_chars/out_bytes per raw row = size of text "
                       "returned to the caller (MCP tool-result text; "
                       "shell stdout without completion marker), sized "
                       "after the timing interval; a token-cost size "
                       "proxy, not a tokenizer count",
        "rss": "not measured in this timing run; no equivalent warm/cold "
               "stdlib measurement without perturbing timing - separate "
               "memory lane required",
        "failure_diagnostics": "ok=false rows carry error (exit status / "
                               "stderr / output snippet, truncated); first "
                               "failure per cell and warm-up failures "
                               "printed to the log",
    }
    checkpoint.close()
    out = out_dir
    (out / "bench-raw.json").write_text(json.dumps(
        {"env": env_info, "samples": raw}, indent=1))
    (out / "bench-summary.json").write_text(json.dumps(
        {"env": env_info, "summary": summary}, indent=1))

    lines = ["| lane | temp | command | n | failures | p50 ms | p95 ms | p99 ms | max ms | out_chars p50 |",
             "|---|---|---|---:|---:|---:|---:|---:|---:|---:|"]
    for key in sorted(summary):
        lane, temperature, command = key.split("|", 2)
        s = summary[key]
        if s["n"]:
            lines.append(
                f"| {lane} | {temperature} | `{command}` | {s['n']} | "
                f"{s['failures']} | {s['p50_ms']:.3f} | {s['p95_ms']:.3f} | "
                f"{s['p99_ms']:.3f} | {s['max_ms']:.3f} | "
                f"{s['out_chars_p50']} |")
        else:
            lines.append(f"| {lane} | {temperature} | `{command}` | 0 | "
                         f"{s['failures']} | - | - | - | - |")
    table = "\n".join(lines) + "\n"
    (out / "bench-summary.md").write_text(
        f"lajush source SHA: {args.lajush_sha}; fastsh pinned v1.5.0 "
        f"sha256 {env_info['fastsh_sha256']}; n={args.n} per lane/command/"
        f"temperature; percentiles nearest-rank.\n\n{table}")
    print(table)
    total_failures = sum(failures.values())
    print(f"total failures: {total_failures} of {len(raw)} samples")
    return 1 if total_failures else 0


if __name__ == "__main__":
    sys.exit(main())
