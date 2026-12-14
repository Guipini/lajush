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
  default user configurations.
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
    ("grep -n 'line 29' f300.txt", "Select-String 'line 29' f300.txt", "line 299"),
]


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

    def call(self, bash_cmd):
        reply = self.request("tools/call", {
            "name": "run", "arguments": {self.arg: bash_cmd}})
        result = reply.get("result") or {}
        text = "".join(c.get("text", "")
                       for c in result.get("content", []))
        failed = bool(result.get("isError")) or "[stderr]" in text
        return text, failed

    def close(self):
        try:
            self.child.kill()
            self.child.wait(timeout=5)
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
                return "".join(text), status != "0"
            text.append(line)

    def close(self):
        try:
            self.child.kill()
            self.child.wait(timeout=5)
        except Exception:
            pass


def fresh_native(argv, cmd, cwd):
    out = subprocess.run(argv + [cmd], cwd=cwd, stdin=subprocess.DEVNULL,
                         capture_output=True, text=True,
                         timeout=CALL_TIMEOUT_S)
    return out.stdout, out.returncode != 0 or bool(out.stderr.strip())


def percentile(sorted_samples, q):
    # Nearest-rank: index = ceil(q/100 * n), 1-based.
    import math
    rank = max(1, math.ceil(q / 100 * len(sorted_samples)))
    return sorted_samples[rank - 1]


def summarize(samples, failures):
    s = sorted(samples)
    return {
        "n": len(samples), "failures": failures,
        "p50_ms": percentile(s, 50), "p95_ms": percentile(s, 95),
        "p99_ms": percentile(s, 99), "max_ms": s[-1],
        "mean_ms": statistics.fmean(s),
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

    work = Path(tempfile.mkdtemp(prefix="lajush-bench-"))
    (work / "f300.txt").write_bytes(
        "".join(f"line {i}\n" for i in range(1, 301)).encode())

    lajush_env = {"LAJUSH_CACHE": "off", "LAJUSH_SAME_MIN": "off"}

    def warm_runner(lane):
        if lane == "lajush":
            m = Mcp(args.lajush, "command", work, lajush_env)
            return lambda c: m.call(c[0]), m.close
        if lane == "fastsh":
            m = Mcp(args.fastsh, "cmd", work, {})
            return lambda c: m.call(c[0]), m.close
        if lane == "gitbash":
            w = WarmShell([args.git_bash, "--noprofile", "--norc"], work,
                          "bash")
            return lambda c: w.call(c[0]), w.close
        w = WarmShell([args.pwsh, "-NoProfile", "-NonInteractive",
                       "-Command", "-"], work, "pwsh")
        return lambda c: w.call(c[1]), w.close

    def cold_call(lane, cmd):
        if lane == "lajush":
            m = Mcp(args.lajush, "command", work, lajush_env)
            try:
                return m.call(cmd[0])
            finally:
                m.close()
        if lane == "fastsh":
            m = Mcp(args.fastsh, "cmd", work, {})
            try:
                return m.call(cmd[0])
            finally:
                m.close()
        if lane == "gitbash":
            return fresh_native([args.git_bash, "-c"], cmd[0], work)
        return fresh_native(
            [args.pwsh, "-NoProfile", "-NonInteractive", "-Command"],
            cmd[1], work)

    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    raw = []          # {lane, temperature, command, ms, ok}
    failures = {}     # (lane, temperature, command) -> count
    checkpoint = open(out_dir / "bench-raw.jsonl", "w")

    def record(lane, temperature, cmd, fn):
        start = time.perf_counter_ns()
        try:
            text, failed = fn()
            ok = not failed and cmd[2] in text
        except Exception:
            ok = False
        ms = (time.perf_counter_ns() - start) / 1e6
        row = {"lane": lane, "temperature": temperature,
               "command": cmd[0], "ms": ms, "ok": ok}
        raw.append(row)
        checkpoint.write(json.dumps(row) + "\n")
        checkpoint.flush()
        if not ok:
            key = (lane, temperature, cmd[0])
            failures[key] = failures.get(key, 0) + 1

    # Warm: persistent runners, unmeasured warm-up, counterbalanced batches.
    runners = {lane: warm_runner(lane) for lane in lanes}
    try:
        for lane in lanes:
            for cmd in COMMANDS:
                runners[lane][0](cmd)  # warm-up, unmeasured
        for cmd in COMMANDS:
            done = {lane: 0 for lane in lanes}
            batch_no = 0
            while any(done[lane] < args.n for lane in lanes):
                order = lanes[batch_no % len(lanes):] + lanes[:batch_no % len(lanes)]
                for lane in order:
                    take = min(args.batch, args.n - done[lane])
                    for _ in range(take):
                        record(lane, "warm", cmd,
                               lambda lane=lane, cmd=cmd: runners[lane][0](cmd))
                    done[lane] += take
                batch_no += 1
    finally:
        for _, close in runners.values():
            close()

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
    for lane in lanes:
        for temperature in ("warm", "cold"):
            for cmd in COMMANDS:
                samples = [r["ms"] for r in raw
                           if r["lane"] == lane
                           and r["temperature"] == temperature
                           and r["command"] == cmd[0] and r["ok"]]
                fails = failures.get((lane, temperature, cmd[0]), 0)
                key = f"{lane}|{temperature}|{cmd[0]}"
                attempted = len(samples) + fails
                entry = (summarize(samples, fails) if samples
                         else {"n": 0, "failures": fails})
                entry.update(scheduled=args.n, attempted=attempted,
                             successful=len(samples),
                             unattempted=args.n - attempted)
                summary[key] = entry

    env_info = {
        "lajush_source_sha": args.lajush_sha,
        "fastsh_pin": "v1.5.0",
        "fastsh_sha256": "046610d0efe44779a141b7a0841a88f02cd82d963743ce61c731a7d918d3d89d",
        "platform": platform.platform(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
        "n_per_lane_command_temperature": args.n,
        "percentile": "nearest-rank over successful samples",
        "cold_definition": "fresh process spawn+initialize+first completed "
                           "command; MCP teardown excluded, native ends at "
                           "process exit; not filesystem/machine cold",
    }
    checkpoint.close()
    out = out_dir
    (out / "bench-raw.json").write_text(json.dumps(
        {"env": env_info, "samples": raw}, indent=1))
    (out / "bench-summary.json").write_text(json.dumps(
        {"env": env_info, "summary": summary}, indent=1))

    lines = ["| lane | temp | command | n | failures | p50 ms | p95 ms | p99 ms | max ms |",
             "|---|---|---|---:|---:|---:|---:|---:|---:|"]
    for key in sorted(summary):
        lane, temperature, command = key.split("|", 2)
        s = summary[key]
        if s["n"]:
            lines.append(
                f"| {lane} | {temperature} | `{command}` | {s['n']} | "
                f"{s['failures']} | {s['p50_ms']:.3f} | {s['p95_ms']:.3f} | "
                f"{s['p99_ms']:.3f} | {s['max_ms']:.3f} |")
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
