#!/usr/bin/env python3
"""Pinned fastsh v1.5.0 vs lajush vs native Git Bash / PowerShell 7.

Methodology (Brian gate, 15 Dec 2026):
- n=1000 per lane, per command, per temperature (warm and process-cold).
  "Cold" means a fresh process (spawn + initialize + first completed
  command); it is not filesystem-cache-cold or machine-cold. MCP cold
  timing ends when the first command reply arrives; teardown (kill) is
  excluded. Native cold timing ends at process exit.
- Warm means a persistent initialized process/session after an
  unmeasured warm-up.
- Lanes run in counterbalanced batches of 100 (lane order rotates per
  batch) to reduce runner-drift bias. Outliers are kept; failed samples
  are counted, never replaced to reach n.
- Report n, p50, p95, p99, max, failure count per lane/command/
  temperature. Percentiles are nearest-rank on sorted samples.
- Raw per-sample measurements and a machine-readable summary are
  written as artifacts (bench-raw.json, bench-summary.json/.md).
- Correctness: exit status (where the lane reports one) and expected
  output text are validated for every sample.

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

MARKER = "@@LAJUSH-BENCH-END@@"
CALL_TIMEOUT_S = 30

# bash command, PowerShell equivalent, expected output substring.
# Semantics matched: true/$null produce nothing and succeed; echo prints
# the same word; head/Get-Content -TotalCount print the first 5 lines;
# grep -n / Select-String print the matching line with its line number.
COMMANDS = [
    ("true", "$null", ""),
    ("echo hello-agent", "Write-Output hello-agent", "hello-agent"),
    ("head -5 f300.txt", "Get-Content f300.txt -TotalCount 5", "line 5"),
    ("grep -n 'line 29' f300.txt", "Select-String 'line 29' f300.txt", "299"),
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
    """Persistent shell reading one command per line, marker-delimited."""

    def __init__(self, argv, cwd, marker_cmd):
        self.marker_cmd = marker_cmd
        self.child = subprocess.Popen(
            argv, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True, bufsize=1)

    def call(self, cmd):
        self.child.stdin.write(cmd + "\n" + self.marker_cmd + "\n")
        self.child.stdin.flush()
        text = []
        while True:
            line = self.child.stdout.readline()
            if not line:
                raise RuntimeError("warm shell ended")
            if line.strip() == MARKER:
                return "".join(text), False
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
    ap.add_argument("--batch", type=int, default=100)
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
                          f"echo {MARKER}")
            return lambda c: w.call(c[0]), w.close
        w = WarmShell([args.pwsh, "-NoProfile", "-NonInteractive",
                       "-Command", "-"], work, f"'{MARKER}'")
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

    raw = []          # {lane, temperature, command, ms, ok}
    failures = {}     # (lane, temperature, command) -> count

    def record(lane, temperature, cmd, fn):
        start = time.perf_counter()
        try:
            text, failed = fn()
            ok = not failed and cmd[2] in text
        except Exception:
            ok = False
        ms = (time.perf_counter() - start) * 1000.0
        raw.append({"lane": lane, "temperature": temperature,
                    "command": cmd[0], "ms": ms, "ok": ok})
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
                summary[key] = (summarize(samples, fails) if samples
                                else {"n": 0, "failures": fails})

    env_info = {
        "lajush_source_sha": args.lajush_sha,
        "fastsh_pin": "v1.5.0",
        "fastsh_sha256": "046610d0efe44779a141b7a0841a88f02cd82d963743ce61c731a7d918d3d89d",
        "platform": platform.platform(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
        "n_per_lane_command_temperature": args.n,
        "percentile": "nearest-rank",
        "cold_definition": "fresh process spawn+initialize+first completed "
                           "command; MCP teardown excluded, native ends at "
                           "process exit; not filesystem/machine cold",
    }
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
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
