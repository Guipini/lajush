#!/usr/bin/env python3
"""Linux benchmark gate: cold CLI and warm MCP against native bash.

Baseline (18 Dec 2026, lajush 0.0.10 on the development VM, n=50):
cold `lajush run true` p50 6.28 ms against `bash -c true` 3.14 ms
(about 2x, about +3 ms fixed overhead); warm MCP `true` p50 0.15 ms,
p95 1.08 ms; MCP idle RSS 9,596 KB; cold run tree RSS 15,084 KB;
`seq 1 100000` output capped at 4,188 bytes. Shared CI runners are
noisier and often slower than that VM, so the thresholds below keep
generous headroom over the baseline and fail only on material
regression. They are a regression gate, not a speed claim: passing
does not prove lajush is faster than native on Linux, and the cold
CLI lane is expected to stay slower than native until the cold path
improves. Tighten the thresholds only with fresh measured evidence.

Lanes, interleaved per round to share runner drift:
- cold-cli: fresh `lajush run <command>` process per sample.
- cold-native: fresh `bash -c <command>` process per sample.
- warm-mcp: one persistent `lajush mcp` server, tools/call per
  sample, after unmeasured warm-up calls.

Output bytes are reported as a token-cost proxy (estimated tokens =
bytes / 4, labelled as an estimate; real tokens depend on the
tokenizer and MCP framing). RSS is sampled outside the timing loop:
the warm MCP process at idle, and each cold lane's process tree
during a `sleep 2` command. Percentiles are nearest-rank over
successful samples; failures are counted and fail the gate.

Usage (Linux CI):
  python3 tools/linux_bench_gate.py --lajush target/release/lajush \
      --n 50 --out linux-bench-out
"""

import argparse
import json
import math
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

COMMANDS = [
    ("true", ""),
    ("echo hello-agent", "hello-agent"),
    ("head -5 f300.txt", "line 5"),
    ("grep -n 'line 29' f300.txt", "line 299"),
]
CALL_TIMEOUT_S = 30

# Regression thresholds; see the module docstring for the baseline.
COLD_RATIO_MAX = 3.0
COLD_P50_MAX_MS = 15.0
COLD_OVERHEAD_MAX_MS = 10.0
WARM_P50_MAX_MS = 2.0
WARM_P95_MAX_MS = 10.0
WARM_NATIVE_FRACTION_MAX = 0.5
SMALL_OUTPUT_SLACK_BYTES = 64
BIG_OUTPUT_MAX_BYTES = 8192
MCP_RSS_MAX_KB = 32768
COLD_RSS_MAX_KB = 49152


def percentile(samples, pct):
    """Nearest-rank percentile of a non-empty sample list.

    @param samples: successful sample values, milliseconds.
    @param pct: percentile to read, 0-100.
    """
    ordered = sorted(samples)
    rank = max(1, math.ceil(pct / 100 * len(ordered)))
    return ordered[rank - 1]


def summarise(samples):
    """p50/p95/min/max summary of one lane and command cell.

    @param samples: successful sample values, milliseconds.
    """
    return {
        "n": len(samples),
        "p50_ms": round(percentile(samples, 50), 3),
        "p95_ms": round(percentile(samples, 95), 3),
        "min_ms": round(min(samples), 3),
        "max_ms": round(max(samples), 3),
    }


def run_cold(argv, cwd):
    """One fresh-process sample; returns (ms, output bytes, error).

    @param argv: command line to spawn.
    @param cwd: working directory holding the fixture file.
    """
    start = time.perf_counter_ns()
    try:
        done = subprocess.run(argv, cwd=cwd, capture_output=True,
                              timeout=CALL_TIMEOUT_S)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return None, 0, f"{type(exc).__name__}: {exc}"
    ms = (time.perf_counter_ns() - start) / 1e6
    out = done.stdout.decode("utf-8", "replace")
    if done.returncode != 0:
        return None, len(done.stdout), f"exit {done.returncode}: {out[:200]}"
    return ms, len(done.stdout), None


class Mcp:
    """One persistent lajush MCP stdio server for the warm lane."""

    def __init__(self, exe, cwd):
        """Spawn and initialise the server.

        @param exe: path to the lajush binary.
        @param cwd: working directory holding the fixture file.
        """
        env = dict(os.environ, LAJUSH_CACHE="off", LAJUSH_SAME_MIN="off")
        self.child = subprocess.Popen(
            [str(exe), "mcp"], cwd=cwd, env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True, bufsize=1)
        self.next_id = 1
        self.request("initialize", {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "linux-bench-gate", "version": "0"}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def send(self, msg):
        """Write one JSON-RPC message line.

        @param msg: message object to serialise.
        """
        self.child.stdin.write(json.dumps(msg) + "\n")
        self.child.stdin.flush()

    def request(self, method, params):
        """Send a request and wait for the matching response.

        @param method: JSON-RPC method name.
        @param params: JSON-RPC params object.
        """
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

    def call(self, command):
        """One warm run-tool sample; returns (ms, output bytes, error).

        @param command: shell command for the run tool.
        """
        start = time.perf_counter_ns()
        try:
            reply = self.request("tools/call", {
                "name": "run", "arguments": {"command": command}})
        except (OSError, RuntimeError, ValueError) as exc:
            return None, 0, f"{type(exc).__name__}: {exc}"
        ms = (time.perf_counter_ns() - start) / 1e6
        result = reply.get("result") or {}
        text = "".join(c.get("text", "")
                       for c in result.get("content", []))
        if result.get("isError"):
            return None, len(text.encode()), f"MCP isError: {text[:200]}"
        return ms, len(text.encode()), None

    def rss_kb(self):
        """Resident set size of the server process, in KB."""
        return process_rss_kb(self.child.pid)

    def close(self):
        """Close stdin and reap the server process."""
        try:
            self.child.stdin.close()
            self.child.wait(timeout=10)
        except (OSError, subprocess.TimeoutExpired):
            self.child.kill()


def process_rss_kb(pid):
    """VmRSS of one process from /proc, in KB; 0 when unreadable.

    @param pid: process id to sample.
    """
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    except (OSError, ValueError, IndexError):
        return 0
    return 0


def tree_rss_kb(root_pid):
    """Summed VmRSS of a process and its descendants, in KB.

    @param root_pid: root process id of the tree.
    """
    children = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            stat = (entry / "stat").read_text()
            ppid = int(stat.rsplit(")", 1)[1].split()[1])
        except (OSError, ValueError, IndexError):
            continue
        children.setdefault(ppid, []).append(int(entry.name))
    total, stack = 0, [root_pid]
    while stack:
        pid = stack.pop()
        total += process_rss_kb(pid)
        stack.extend(children.get(pid, []))
    return total


def cold_tree_rss_kb(argv, cwd):
    """Process-tree RSS during a `sleep 2` cold command, in KB.

    @param argv: command line that runs the sleep command.
    @param cwd: working directory for the command.
    """
    child = subprocess.Popen(argv, cwd=cwd, stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL)
    peak = 0
    deadline = time.monotonic() + 5
    while child.poll() is None and time.monotonic() < deadline:
        peak = max(peak, tree_rss_kb(child.pid))
        time.sleep(0.05)
    child.wait(timeout=10)
    return peak


def check_cell(lane, command, cell, native_cell, failures):
    """Apply the regression thresholds to one measured cell.

    @param lane: lane name, cold-cli or warm-mcp.
    @param command: shell command that was measured.
    @param cell: summary dict for this lane and command.
    @param native_cell: summary dict for cold-native, same command.
    @param failures: list collecting gate failure messages.
    """
    if cell["failures"]:
        failures.append(f"{lane} {command!r}: {cell['failures']} failed "
                        f"samples, first: {cell['first_error']}")
        return
    if lane == "cold-cli":
        ratio = cell["p50_ms"] / native_cell["p50_ms"]
        if ratio > COLD_RATIO_MAX:
            failures.append(f"cold-cli {command!r}: p50 ratio {ratio:.2f}x "
                            f"native exceeds {COLD_RATIO_MAX}x")
        if cell["p50_ms"] > COLD_P50_MAX_MS:
            failures.append(f"cold-cli {command!r}: p50 {cell['p50_ms']} ms "
                            f"exceeds {COLD_P50_MAX_MS} ms")
        overhead = cell["p50_ms"] - native_cell["p50_ms"]
        if overhead > COLD_OVERHEAD_MAX_MS:
            failures.append(f"cold-cli {command!r}: overhead {overhead:.2f} "
                            f"ms exceeds {COLD_OVERHEAD_MAX_MS} ms")
    if lane == "warm-mcp":
        if cell["p50_ms"] > WARM_P50_MAX_MS:
            failures.append(f"warm-mcp {command!r}: p50 {cell['p50_ms']} ms "
                            f"exceeds {WARM_P50_MAX_MS} ms")
        if cell["p95_ms"] > WARM_P95_MAX_MS:
            failures.append(f"warm-mcp {command!r}: p95 {cell['p95_ms']} ms "
                            f"exceeds {WARM_P95_MAX_MS} ms")
        limit = WARM_NATIVE_FRACTION_MAX * native_cell["p50_ms"]
        if cell["p50_ms"] > limit:
            failures.append(f"warm-mcp {command!r}: p50 {cell['p50_ms']} ms "
                            f"exceeds {WARM_NATIVE_FRACTION_MAX}x native "
                            f"p50 ({limit:.2f} ms)")


def measure(lajush, n, work):
    """Run all lanes interleaved; returns (cells, rss, failures).

    @param lajush: path to the lajush binary under test.
    @param n: samples per lane and command.
    @param work: directory holding the fixture file.
    """
    raw = {(lane, cmd): [] for lane in ("cold-cli", "cold-native",
                                        "warm-mcp")
           for cmd, _ in COMMANDS}
    out_bytes = {}
    errors = {}
    server = Mcp(lajush, work)
    try:
        for cmd, _ in COMMANDS:
            server.call(cmd)
        for _round in range(n):
            for cmd, _expected in COMMANDS:
                lanes = [
                    ("cold-native", lambda: run_cold(
                        ["bash", "-c", cmd], work)),
                    ("cold-cli", lambda: run_cold(
                        [str(lajush), "run", cmd], work)),
                    ("warm-mcp", lambda: server.call(cmd)),
                ]
                for lane, sample in lanes:
                    ms, size, error = sample()
                    if error is None:
                        raw[(lane, cmd)].append(ms)
                        out_bytes[(lane, cmd)] = size
                    else:
                        errors.setdefault((lane, cmd), []).append(error)
        mcp_rss = server.rss_kb()
        big_ms, big_bytes, big_error = server.call("seq 1 100000")
    finally:
        server.close()
    cells = {}
    for (lane, cmd), samples in raw.items():
        cell = summarise(samples) if samples else {
            "n": 0, "p50_ms": 0.0, "p95_ms": 0.0,
            "min_ms": 0.0, "max_ms": 0.0}
        cell["failures"] = len(errors.get((lane, cmd), []))
        cell["first_error"] = (errors.get((lane, cmd)) or [None])[0]
        cell["out_bytes"] = out_bytes.get((lane, cmd), 0)
        cell["est_tokens"] = round(cell["out_bytes"] / 4)
        cells.setdefault(cmd, {})[lane] = cell
    failures = []
    for cmd, _expected in COMMANDS:
        native = cells[cmd]["cold-native"]
        if native["failures"]:
            failures.append(f"cold-native {cmd!r}: {native['failures']} "
                            f"failed samples, first: "
                            f"{native['first_error']}")
            continue
        for lane in ("cold-cli", "warm-mcp"):
            check_cell(lane, cmd, cells[cmd][lane], native, failures)
            slack = (cells[cmd][lane]["out_bytes"]
                     - native["out_bytes"])
            if slack > SMALL_OUTPUT_SLACK_BYTES:
                failures.append(
                    f"{lane} {cmd!r}: output {cells[cmd][lane]['out_bytes']}"
                    f" bytes exceeds native by {slack} bytes "
                    f"(slack {SMALL_OUTPUT_SLACK_BYTES})")
    if big_error is not None:
        failures.append(f"warm-mcp big output failed: {big_error}")
    elif big_bytes > BIG_OUTPUT_MAX_BYTES:
        failures.append(f"warm-mcp big output {big_bytes} bytes exceeds "
                        f"cap gate {BIG_OUTPUT_MAX_BYTES} bytes")
    rss = {
        "mcp_idle_kb": mcp_rss,
        "cold_cli_tree_kb": cold_tree_rss_kb(
            [str(lajush), "run", "sleep 2"], work),
        "cold_native_tree_kb": cold_tree_rss_kb(
            ["bash", "-c", "sleep 2"], work),
        "big_output_bytes": big_bytes,
        "big_output_ms": None if big_ms is None else round(big_ms, 3),
    }
    if rss["mcp_idle_kb"] > MCP_RSS_MAX_KB:
        failures.append(f"MCP idle RSS {rss['mcp_idle_kb']} KB exceeds "
                        f"{MCP_RSS_MAX_KB} KB")
    if rss["cold_cli_tree_kb"] > COLD_RSS_MAX_KB:
        failures.append(f"cold CLI tree RSS {rss['cold_cli_tree_kb']} KB "
                        f"exceeds {COLD_RSS_MAX_KB} KB")
    return cells, rss, failures


def render_markdown(cells, rss, failures, n):
    """Markdown summary table for the CI step summary.

    @param cells: per-command lane summaries from measure.
    @param rss: RSS and big-output measurements from measure.
    @param failures: gate failure messages, empty on pass.
    @param n: samples per lane and command.
    """
    lines = [
        "## Linux benchmark gate",
        "",
        f"n={n} per lane and command, interleaved. Cold means a fresh "
        "process; warm MCP is one persistent server. Output bytes are "
        "a token-cost proxy (estimated tokens = bytes / 4). Passing "
        "is a regression gate with headroom over the 18 Dec 2026 "
        "baseline, not a claim that cold CLI beats native.",
        "",
        "| Command | Native cold p50/p95 ms | lajush cold p50/p95 ms "
        "| Ratio | Warm MCP p50/p95 ms | Out bytes native/cold/warm |",
        "|---|---:|---:|---:|---:|---:|",
    ]
    for cmd, _expected in COMMANDS:
        native = cells[cmd]["cold-native"]
        cold = cells[cmd]["cold-cli"]
        warm = cells[cmd]["warm-mcp"]
        ratio = cold["p50_ms"] / native["p50_ms"] if native["p50_ms"] else 0
        lines.append(
            f"| `{cmd}` | {native['p50_ms']}/{native['p95_ms']} "
            f"| {cold['p50_ms']}/{cold['p95_ms']} | {ratio:.2f}x "
            f"| {warm['p50_ms']}/{warm['p95_ms']} "
            f"| {native['out_bytes']}/{cold['out_bytes']}/"
            f"{warm['out_bytes']} |")
    lines += [
        "",
        f"- MCP idle RSS: {rss['mcp_idle_kb']} KB "
        f"(gate {MCP_RSS_MAX_KB} KB)",
        f"- Cold CLI tree RSS during sleep: {rss['cold_cli_tree_kb']} KB "
        f"(gate {COLD_RSS_MAX_KB} KB); native tree "
        f"{rss['cold_native_tree_kb']} KB",
        f"- Big output `seq 1 100000` warm: {rss['big_output_bytes']} "
        f"bytes (gate {BIG_OUTPUT_MAX_BYTES}), {rss['big_output_ms']} ms",
        "",
    ]
    if failures:
        lines.append("**Gate: FAIL**")
        lines += [f"- {failure}" for failure in failures]
    else:
        lines.append("**Gate: PASS** (no material regression against "
                     "the recorded baseline thresholds)")
    return "\n".join(lines) + "\n"


def main(argv=None):
    """Entry point; returns 0 on gate pass, 1 on failure.

    @param argv: argument list, defaults to sys.argv.
    """
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--lajush", required=True,
                        help="path to the lajush binary under test")
    parser.add_argument("--n", type=int, default=50,
                        help="samples per lane and command")
    parser.add_argument("--out", default="linux-bench-out",
                        help="output directory for JSON and markdown")
    parser.add_argument("--report-only", action="store_true",
                        help="measure and report without failing")
    args = parser.parse_args(argv)
    lajush = Path(args.lajush).resolve()
    if not lajush.is_file():
        print(f"lajush binary not found: {lajush}", file=sys.stderr)
        return 1
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        (work / "f300.txt").write_text(
            "".join(f"line {i}\n" for i in range(1, 301)))
        cells, rss, failures = measure(lajush, args.n, work)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    report = {"n": args.n, "cells": cells, "rss": rss,
              "failures": failures}
    (out / "linux-bench.json").write_text(json.dumps(report, indent=2))
    markdown = render_markdown(cells, rss, failures, args.n)
    (out / "linux-bench.md").write_text(markdown)
    print(markdown)
    if failures and not args.report_only:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
