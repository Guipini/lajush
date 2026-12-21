#!/usr/bin/env python3
"""@param argv: command-line arguments; see --help. Linux benchmark gate."""

import argparse
import json
import os
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def median(values):
    """@param values: numbers. @returns their median."""
    return statistics.median(values)


def percentile(values, pct):
    """@param values: numbers. @param pct: percentile 0-100. @returns that percentile."""
    ordered = sorted(values)
    index = min(len(ordered) - 1, max(0, round(pct / 100 * len(ordered)) - 1))
    return ordered[index]


def summarise(rounds):
    """@param rounds: list of per-round sample lists (ms). @returns median-of-medians and p95."""
    flat = [sample for round_samples in rounds for sample in round_samples]
    return {
        "p50_ms": round(median([median(r) for r in rounds]), 3),
        "p95_ms": round(percentile(flat, 95), 3),
        "samples": len(flat),
        "rounds": len(rounds),
    }


def timed(argv, cwd, env=None, *, expected_stdout=None):
    """@param argv: command. @param cwd: folder. @param env: environment or None.
    @param expected_stdout: fixture oracle or None. @returns (ms, stdout byte count, status)."""
    start = time.perf_counter()
    done = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, timeout=60)
    elapsed_ms = (time.perf_counter() - start) * 1000
    if done.returncode != 0 or (expected_stdout is not None and
                                (done.stdout != expected_stdout or done.stderr)):
        raise RuntimeError(
            f"invalid benchmark sample for {argv!r}: exit={done.returncode}, "
            f"stdout={done.stdout[:120]!r}, stderr={done.stderr[:120]!r}, "
            f"expected_stdout={expected_stdout!r}")
    return elapsed_ms, len(done.stdout), done.returncode


AWK_ROWS = 2000
AWK_COMMAND = "awk '{s += $1} END {print s}' awk-data.txt"
TRACE_STAGES = ("main", "shim-done", "cli-session", "worker-ready",
                "session-request-sent", "session-done-received", "session-release-done")


def cold_lane(lajush, command, cwd, rounds, samples, *, expected_stdout):
    """@param lajush: binary. @param command: shell line. @param cwd: folder. @param rounds: rounds.
    @param samples: per round. @param expected_stdout: fixture oracle. @returns (lajush, native) summaries."""
    lajush_rounds, native_rounds = [], []
    for round_no in range(rounds):
        lajush_samples, native_samples = [], []
        pair = (([lajush, "run", command], lajush_samples),
                (["bash", "-c", command], native_samples))
        for sample_no in range(samples):
            order = pair if (round_no * samples + sample_no) % 2 == 0 else pair[::-1]
            for argv, bucket in order:
                bucket.append(timed(argv, cwd, expected_stdout=expected_stdout)[0])
        lajush_rounds.append(lajush_samples)
        native_rounds.append(native_samples)
    return summarise(lajush_rounds), summarise(native_rounds)


class Mcp:
    """One warm lajush MCP server over stdio."""

    def __init__(self, lajush, cwd):
        """@param lajush: binary path. @param cwd: working folder."""
        env = dict(os.environ, LAJUSH_DRAIN_MS="50", LAJUSH_CACHE="off")
        self.proc = subprocess.Popen(
            [lajush, "mcp"], cwd=cwd, env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True)
        self.next_id = 1
        self.request("initialize", {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "bench-linux", "version": "0"}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})

    def send(self, message):
        """@param message: JSON-RPC message dict."""
        self.proc.stdin.write(json.dumps(message) + "\n")
        self.proc.stdin.flush()

    def request(self, method, params):
        """@param method: JSON-RPC method. @param params: parameters. @returns the reply."""
        request_id = self.next_id
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params})
        while True:
            line = self.proc.stdout.readline()
            if not line:
                raise RuntimeError("MCP server closed stdout")
            reply = json.loads(line)
            if reply.get("id") == request_id:
                return reply

    def call(self, name, arguments):
        """@param name: tool name. @param arguments: tool arguments. @returns reply text."""
        reply = self.request("tools/call", {"name": name, "arguments": arguments})
        return reply["result"]["content"][0]["text"]

    def rss_kib(self):
        """@returns resident set size of the server process, KiB."""
        for line in Path(f"/proc/{self.proc.pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
        return 0

    def close(self):
        """Ends the server."""
        self.proc.stdin.close()
        self.proc.wait(timeout=10)


def mcp_lane(mcp, command, rounds, samples):
    """@param mcp: warm server. @param command: shell line. @param rounds: rounds. @param samples: per round. @returns summary."""
    for _ in range(5):
        mcp.call("run", {"command": command})
    all_rounds = []
    for _ in range(rounds):
        round_samples = []
        for _ in range(samples):
            start = time.perf_counter()
            mcp.call("run", {"command": command})
            round_samples.append((time.perf_counter() - start) * 1000)
        all_rounds.append(round_samples)
    return summarise(all_rounds)


def batch_lanes(lajush, mcp, cwd, rounds, samples):
    """@param lajush: binary. @param mcp: warm server. @param cwd: folder. @param rounds: rounds. @param samples: per round. @returns batch summaries."""
    commands = ["echo x"] * 20
    mcp_rounds, cli_rounds, native_rounds = [], [], []
    for _ in range(rounds):
        mcp_samples, cli_samples, native_samples = [], [], []
        for _ in range(samples):
            start = time.perf_counter()
            mcp.call("run_batch", {"commands": commands})
            mcp_samples.append((time.perf_counter() - start) * 1000)
            cli_samples.append(timed([lajush, "run_batch", *commands], cwd)[0])
            start = time.perf_counter()
            for command in commands:
                subprocess.run(["bash", "-c", command], cwd=cwd, capture_output=True, timeout=60)
            native_samples.append((time.perf_counter() - start) * 1000)
        mcp_rounds.append(mcp_samples)
        cli_rounds.append(cli_samples)
        native_rounds.append(native_samples)
    return summarise(mcp_rounds), summarise(cli_rounds), summarise(native_rounds)


def run_status(argv, cwd, env=None, timeout=15):
    """@param argv: command. @param cwd: folder. @param env: environment or None. @param timeout: seconds. @returns (status, stdout, stderr, ms)."""
    start = time.perf_counter()
    try:
        done = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, timeout=timeout)
        return done.returncode, done.stdout, done.stderr, (time.perf_counter() - start) * 1000
    except subprocess.TimeoutExpired:
        return None, b"", b"timed out in harness", (time.perf_counter() - start) * 1000


def trace_lane(lajush, cwd, samples=20):
    """@param lajush: binary. @param cwd: folder. @param samples: traced runs. @returns median stage offsets in ms from main."""
    env = dict(os.environ, LAJUSH_STARTUP_TRACE="1")
    offsets = {}
    for _ in range(samples):
        _, _, stderr, _ = run_status([lajush, "run", "true"], cwd, env=env)
        marks = {}
        for line in stderr.decode(errors="replace").splitlines():
            fields = line.split()
            if len(fields) == 5 and fields[0] == "lajush-trace" and fields[3].startswith("epoch_ms="):
                marks.setdefault(fields[4], float(fields[3].split("=", 1)[1]))
        if "main" in marks:
            for stage, epoch in marks.items():
                offsets.setdefault(stage, []).append(epoch - marks["main"])
    return {stage: round(median(values), 3) for stage, values in sorted(offsets.items())}


def fault_checks(lajush, cwd):
    """@param lajush: binary. @param cwd: folder. @returns fault-injection results by name."""
    checks = {}

    def record(name, ok, detail):
        """@param name: check name. @param ok: passed. @param detail: evidence text."""
        checks[name] = {"ok": bool(ok), "detail": detail}

    code, _, _, ms = run_status(
        [lajush, "run", "--timeout-ms", "300", "sleep 5; echo late > timeout-marker.txt"], cwd)
    time.sleep(0.8)
    record("timeout-containment", code == 124 and ms < 3000
           and not Path(cwd, "timeout-marker.txt").exists(), f"status {code}, {ms:.0f} ms")
    code, out, _, _ = run_status(
        [lajush, "run", "(sleep 1; echo late > bg-marker.txt) & echo done"], cwd)
    time.sleep(1.7)
    record("background-containment", code == 0 and b"done" in out
           and not Path(cwd, "bg-marker.txt").exists(), f"status {code}")
    env = dict(os.environ, LAJUSH_OUTPUT_CAP="zzz")
    code, _, err, _ = run_status([lajush, "run", "true"], cwd, env=env)
    record("bad-config", code == 2 and b"LAJUSH_OUTPUT_CAP" in err, f"status {code}")
    proc = subprocess.Popen([lajush, "run", "--cap=0", "seq 1 100000"], cwd=cwd,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    first = proc.stdout.readline()
    proc.stdout.close()
    try:
        code = proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        code = None
    record("broken-pipe", first == b"1\n" and code == 141, f"first {first!r}, status {code}")
    code, out, _, _ = run_status([lajush, "run_batch", "echo ok", "false", "echo after"], cwd)
    record("batch-mixed-status", code == 1 and b"ok" in out and b"after" in out
           and b"[batch:" in out, f"status {code}")
    code, _, _, _ = run_status(
        [lajush, "run_batch", "--after=", "--after=1", "false", "echo ran > dep-marker.txt"], cwd)
    record("batch-after-dependency", code == 1
           and not Path(cwd, "dep-marker.txt").exists(), f"status {code}")
    if shutil.which("awk") is None:
        record("awk-matches-native", True, "native awk not installed; skipped, not compared")
    else:
        ours = run_status([lajush, "run", AWK_COMMAND], cwd)
        native = run_status(["bash", "-c", AWK_COMMAND], cwd)
        record("awk-matches-native", ours[0] == native[0] == 0 and ours[1] == native[1],
               f"lajush {ours[1]!r} vs native {native[1]!r}")
    return checks



def evaluate(report):
    """@param report: measured lanes. @returns list of gate failures (empty is pass)."""
    failures = []

    def check(name, ok, detail):
        """@param name: gate name. @param ok: passed. @param detail: measured values."""
        if not ok:
            failures.append(f"{name}: {detail}")

    for lane in ("cold_cli_true", "cold_cli_echo"):
        cold = report[lane]["lajush"]["p50_ms"]
        native = report[lane]["native_bash"]["p50_ms"]
        check(lane.replace("_", "-"), cold <= native + 4.0 and cold <= 10.0,
              f"lajush {cold} ms vs bash {native} ms")
    native = report["cold_cli_true"]["native_bash"]["p50_ms"]
    warm = report["mcp_warm_true"]["p50_ms"]
    check("mcp-warm-true", warm <= 2.0, f"{warm} ms")
    check("mcp-warm-beats-cold-native", warm <= native, f"warm {warm} ms vs bash {native} ms")
    check("mcp-warm-echo", report["mcp_warm_echo"]["p50_ms"] <= 2.0,
          f"{report['mcp_warm_echo']['p50_ms']} ms")
    batch_mcp = report["batch20"]["mcp"]["p50_ms"]
    batch_native = report["batch20"]["native_sequential"]["p50_ms"]
    check("batch20-mcp", batch_mcp <= batch_native,
          f"mcp {batch_mcp} ms vs sequential bash {batch_native} ms")
    check("batch20-cli-per-command", report["batch20"]["cli"]["p50_ms"] / 20 <= 3.0,
          f"{report['batch20']['cli']['p50_ms']} ms for 20")
    check("mcp-rss", report["rss"]["mcp_idle_kib"] <= 32 * 1024,
          f"{report['rss']['mcp_idle_kib']} KiB")
    check("output-cap", report["output"]["mcp_seq_100000_bytes"] <= 8192,
          f"{report['output']['mcp_seq_100000_bytes']} bytes")
    if "cold_cli_awk" in report:
        cold = report["cold_cli_awk"]["lajush"]["p50_ms"]
        native = report["cold_cli_awk"]["native_bash"]["p50_ms"]
        check("cold-cli-awk", cold <= native + 6.0 and cold <= 20.0,
              f"lajush {cold} ms vs bash+awk {native} ms")
    for name, fault in report.get("faults", {}).items():
        check(f"fault-{name}", fault["ok"], fault["detail"])
    if "startup_trace_ms" in report:
        missing = [stage for stage in TRACE_STAGES if stage not in report["startup_trace_ms"]]
        check("startup-trace", not missing, f"missing stages {missing}")
    return failures


def render(report, failures):
    """@param report: measured lanes. @param failures: gate failures. @returns markdown table."""
    lines = [
        "## Linux benchmark gate",
        "",
        "Median of per-round medians; lajush and native samples interleave in",
        "each round so both share runner load. Thresholds are regression",
        "tripwires from measured figures; p95 is reported, not gated.",
        "",
        "| Lane | p50 ms | p95 ms | samples |",
        "|---|---:|---:|---:|",
    ]
    rows = [
        ("cold CLI `true` (lajush run)", report["cold_cli_true"]["lajush"]),
        ("cold CLI `true` (bash -c)", report["cold_cli_true"]["native_bash"]),
        ("cold CLI `echo hello` (lajush run)", report["cold_cli_echo"]["lajush"]),
        ("cold CLI `echo hello` (bash -c)", report["cold_cli_echo"]["native_bash"]),
        ("MCP warm `true`", report["mcp_warm_true"]),
        ("MCP warm `echo hello`", report["mcp_warm_echo"]),
        ("run_batch 20x `echo x` (MCP)", report["batch20"]["mcp"]),
        ("run_batch 20x `echo x` (CLI)", report["batch20"]["cli"]),
        ("20x `bash -c` sequential", report["batch20"]["native_sequential"]),
    ]
    if "cold_cli_awk" in report:
        rows += [("cold CLI awk sum (lajush run)", report["cold_cli_awk"]["lajush"]),
                 ("cold CLI awk sum (bash -c, native awk)", report["cold_cli_awk"]["native_bash"])]
    for name, lane in rows:
        lines.append(f"| {name} | {lane['p50_ms']} | {lane['p95_ms']} | {lane['samples']} |")
    rss = report["rss"]
    out = report["output"]
    lines += [
        "",
        f"- MCP idle RSS: {rss['mcp_idle_kib']} KiB; largest cold child RSS: {rss['cold_child_max_kib']} KiB",
        f"- `seq 1 100000` reply bytes: MCP {out['mcp_seq_100000_bytes']}, "
        f"CLI {out['cli_seq_100000_bytes']}, native bash {out['native_seq_100000_bytes']} "
        f"(token proxy bytes/4: MCP {out['mcp_seq_100000_bytes'] // 4} vs native {out['native_seq_100000_bytes'] // 4})",
        f"- Binary size: {report['binary_bytes']} bytes",
    ]
    for name, fault in report.get("faults", {}).items():
        lines.append(f"- Fault {name}: {'PASS' if fault['ok'] else 'FAIL'} ({fault['detail']})")
    if report.get("startup_trace_ms"):
        stages = ", ".join(f"{stage} {ms}" for stage, ms in report["startup_trace_ms"].items())
        lines.append(f"- Startup trace median ms from main: {stages}")
    lines += [
        "",
        "Gate: " + ("PASS" if not failures else "FAIL"),
    ]
    lines += [f"- FAIL {failure}" for failure in failures]
    return "\n".join(lines) + "\n"


def main(argv=None):
    """@param argv: arguments or None for sys.argv. @returns exit status."""
    parser = argparse.ArgumentParser(description="Linux benchmark gate for lajush")
    parser.add_argument("--lajush", required=True)
    parser.add_argument("--out", default="bench-linux-out")
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--cold-samples", type=int, default=20)
    parser.add_argument("--warm-samples", type=int, default=50)
    parser.add_argument("--batch-samples", type=int, default=10)
    args = parser.parse_args(argv)
    lajush = str(Path(args.lajush).resolve())
    with tempfile.TemporaryDirectory() as cwd:
        Path(cwd, "awk-data.txt").write_text("".join(f"{i} x\n" for i in range(1, AWK_ROWS + 1)))
        for _ in range(3):
            timed([lajush, "run", "true"], cwd)
            timed(["bash", "-c", "true"], cwd)
        cold_true = cold_lane(lajush, "true", cwd, args.rounds, args.cold_samples,
                              expected_stdout=b"")
        cold_echo = cold_lane(lajush, "echo hello", cwd, args.rounds, args.cold_samples,
                              expected_stdout=b"hello\n")
        awk_total = AWK_ROWS * (AWK_ROWS + 1) // 2
        cold_awk = cold_lane(lajush, AWK_COMMAND, cwd, args.rounds, args.cold_samples,
                             expected_stdout=f"{awk_total}\n".encode("ascii"))
        mcp = Mcp(lajush, cwd)
        try:
            warm_true = mcp_lane(mcp, "true", args.rounds, args.warm_samples)
            warm_echo = mcp_lane(mcp, "echo hello", args.rounds, args.warm_samples)
            batch = batch_lanes(lajush, mcp, cwd, args.rounds, args.batch_samples)
            mcp_bytes = len(mcp.call("run", {"command": "seq 1 100000"}).encode())
            rss_idle = mcp.rss_kib()
        finally:
            mcp.close()
        faults = fault_checks(lajush, cwd)
        trace = trace_lane(lajush, cwd)
        _, cli_bytes, _ = timed([lajush, "run", "seq 1 100000"], cwd)
        _, native_bytes, _ = timed(["bash", "-c", "seq 1 100000"], cwd)
    report = {
        "cold_cli_true": {"lajush": cold_true[0], "native_bash": cold_true[1]},
        "cold_cli_echo": {"lajush": cold_echo[0], "native_bash": cold_echo[1]},
        "cold_cli_awk": {"lajush": cold_awk[0], "native_bash": cold_awk[1]},
        "faults": faults,
        "startup_trace_ms": trace,
        "mcp_warm_true": warm_true,
        "mcp_warm_echo": warm_echo,
        "batch20": {"mcp": batch[0], "cli": batch[1], "native_sequential": batch[2]},
        "rss": {
            "mcp_idle_kib": rss_idle,
            "cold_child_max_kib": resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss,
        },
        "output": {
            "mcp_seq_100000_bytes": mcp_bytes,
            "cli_seq_100000_bytes": cli_bytes,
            "native_seq_100000_bytes": native_bytes,
        },
        "binary_bytes": Path(lajush).stat().st_size,
    }
    failures = evaluate(report)
    report["gate_failures"] = failures
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "bench-linux.json").write_text(json.dumps(report, indent=2) + "\n")
    markdown = render(report, failures)
    (out_dir / "bench-linux.md").write_text(markdown)
    print(markdown)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
