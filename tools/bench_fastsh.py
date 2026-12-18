#!/usr/bin/env python3
"""Pinned shell comparison harness; method in docs/benchmark.md.
"""

import argparse
import json
import os
import platform
import re
import statistics
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

MARKER = "@@LAJUSH-BENCH-END@@"
CALL_TIMEOUT_S = 30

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


def check_batch(text, failed, detail):
    """@param text: returned text. @param failed: failure flag. @param detail: detail."""
    if failed:
        return False, detail or f"batch failed; output={snippet(text)}"
    missing = [str(1000 + i) for i in range(1, 21)
               if not re.search(rf"(?<!\d){1000 + i}(?!\d)", text)]
    if missing:
        return False, f"batch results missing {missing}; output={snippet(text)}"
    return True, None


def check_output(text, failed, detail, native):
    """@param text: returned text. @param failed: flag. @param detail: detail. @param native: native lane."""
    if failed:
        return False, detail or f"output failed; output={snippet(text)}"
    if native:
        lines = text.splitlines()
        if len(lines) != 100000 or lines[0] != "1" or lines[-1] != "100000":
            return False, f"native output lines={len(lines)}"
        return True, None
    capped = any(word in text.lower() for word in
                 ("cut:", "cap", "truncat", "spill", "summary:"))
    if "1" not in text or ("100000" not in text and not capped):
        return False, f"capped output lacks bounds/marker; output={snippet(text)}"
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
        """@param bash_cmd: command line."""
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


def summarize(samples, failures, out_chars=(), out_bytes=()):
    """@param samples: times. @param failures: count. @param out_chars: chars. @param out_bytes: bytes."""
    s = sorted(samples)
    sizes = sorted(out_chars)
    return {
        "n": len(samples), "failures": failures,
        "p50_ms": percentile(s, 50), "p95_ms": percentile(s, 95),
        "p99_ms": percentile(s, 99), "max_ms": s[-1],
        "mean_ms": statistics.fmean(s),
        "out_chars_p50": percentile(sizes, 50) if sizes else None,
        "out_chars_max": sizes[-1] if sizes else None,
        "out_bytes_p50": (percentile(sorted(out_bytes), 50)
                          if out_bytes else None),
        "token_proxy_p50": (percentile(sorted(out_bytes), 50) / 4
                            if out_bytes else None),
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
        """@param lane: lane name."""
        if lane in ("lajush", "lajush-relayoff", "fastsh"):
            m = (Mcp(args.lajush, "command", work,
                     lane_env(lane, lajush_env))
                 if lane != "fastsh" else Mcp(args.fastsh, "cmd", work, {}))

            def call(cmd):
                """@param cmd: command tuple."""
                return m.call(cmd[0])

            def batch():
                return m.batch([f"echo $((1000+{i}))" for i in range(1, 21)])

            def output():
                return m.call("seq 1 100000")

            return {"call": call, "close": m.close, "batch": batch,
                    "output": output}
        if lane == "gitbash":
            w = WarmShell([args.git_bash, "--noprofile", "--norc"], work,
                          "bash")
            index, output_cmd = 0, "seq 1 100000"
        else:
            w = WarmShell([args.pwsh, "-NoProfile", "-NonInteractive",
                           "-Command", "-"], work, "pwsh")
            index, output_cmd = 1, "1..100000"

        def call(cmd):
            """@param cmd: command tuple."""
            return w.call(cmd[index])

        def batch():
            texts, failed, detail = [], False, None
            for i in range(1, 21):
                command = (f"echo $((1000+{i}))" if lane == "gitbash"
                           else f"Write-Output (1000+{i})")
                text, one_failed, one_detail = w.call(command)
                texts.append(text)
                failed = failed or one_failed
                detail = detail or one_detail
            return "".join(texts), failed, detail

        def output():
            return w.call(output_cmd)

        return {"call": call, "close": w.close, "batch": batch,
                "output": output}

    def cold_call(lane, cmd):
        """@param lane: lane name. @param cmd: command tuple."""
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
    raw, failures, reported = [], {}, set()
    checkpoint = open(out_dir / "bench-raw.jsonl", "w")

    def record(lane, temperature, cmd, fn, validator=None):
        """@param lane: lane. @param temperature: cell. @param cmd: command. @param fn: call. @param validator: checker."""
        text, failed, detail, ms, error = measure(fn)
        if error is None and validator is not None:
            ok, error = validator(text, failed, detail)
        elif error is None:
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

    started_at = datetime.now(timezone.utc).isoformat()
    runners = {lane: warm_runner(lane) for lane in lanes}
    try:
        for lane in lanes:
            for cmd in COMMANDS:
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
                    def warm_call(lane=lane, cmd=cmd):
                        """@param lane: lane. @param cmd: command."""
                        return runners[lane]["call"](cmd)

                    for _ in range(take):
                        record(lane, "warm", cmd, warm_call)
                    done[lane] += take
                batch_no += 1
        extra = (
            ("batch", "20x echo result", min(50, max(2, args.n // 2))),
            ("output", "seq 1 100000", min(20, max(2, args.n // 10))),
        )
        for temperature, label, count in extra:
            cmd = (label, label, "")
            for lane in lanes:
                try:
                    text, failed, detail = runners[lane][temperature]()
                    def validator(text, failed, detail, lane=lane,
                                  temperature=temperature):
                        """@param text: text. @param failed: flag. @param detail: detail. @param lane: lane. @param temperature: cell."""
                        if temperature == "batch":
                            return check_batch(text, failed, detail)
                        return check_output(
                            text, failed, detail,
                            lane in ("gitbash", "pwsh"))
                    ok, error = validator(text, failed, detail)
                except Exception as exc:
                    ok, error = False, f"{type(exc).__name__}: {exc}"[:500]
                if not ok:
                    print(f"WARM-UP FAILURE {lane} {label}: {error}",
                          flush=True)
            for turn in range(count):
                order = lanes[turn % len(lanes):] + lanes[:turn % len(lanes)]
                for lane in order:
                    def extra_call(lane=lane, temperature=temperature):
                        """@param lane: lane. @param temperature: cell."""
                        return runners[lane][temperature]()

                    def extra_check(text, failed, detail, lane=lane,
                                    temperature=temperature):
                        """@param text: text. @param failed: flag. @param detail: detail. @param lane: lane. @param temperature: cell."""
                        if temperature == "batch":
                            return check_batch(text, failed, detail)
                        return check_output(
                            text, failed, detail,
                            lane in ("gitbash", "pwsh"))

                    record(lane, temperature, cmd, extra_call, extra_check)
    finally:
        for runner in runners.values():
            runner["close"]()

    for cmd in COMMANDS:
        done = {lane: 0 for lane in lanes}
        batch_no = 0
        while any(done[lane] < args.n for lane in lanes):
            order = lanes[batch_no % len(lanes):] + lanes[:batch_no % len(lanes)]
            for lane in order:
                take = min(args.batch, args.n - done[lane])
                for _ in range(take):
                    def cold_sample(lane=lane, cmd=cmd):
                        """@param lane: lane. @param cmd: command."""
                        return cold_call(lane, cmd)

                    record(lane, "cold", cmd, cold_sample)
                done[lane] += take
            batch_no += 1

    summary = {}
    cells = [(temperature, cmd) for temperature in ("warm", "cold")
             for cmd in COMMANDS]
    cells += [("batch", ("20x echo result",) * 2),
              ("output", ("seq 1 100000",) * 2)]
    scheduled_by_temp = {"warm": args.n, "cold": args.n,
                         "batch": min(50, max(2, args.n // 2)),
                         "output": min(20, max(2, args.n // 10))}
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
                                   [r["out_chars"] for r in ok_rows],
                                   [r["out_bytes"] for r in ok_rows])
                         if samples
                         else {"n": 0, "failures": fails,
                               "out_chars_p50": None,
                               "out_chars_max": None,
                               "out_bytes_p50": None,
                               "token_proxy_p50": None})
                scheduled = scheduled_by_temp[temperature]
                entry.update(scheduled=scheduled, attempted=attempted,
                             successful=len(samples),
                             unattempted=scheduled - attempted)
                summary[key] = entry

    env_info = {
        "started_at_utc": started_at,
        "finished_at_utc": datetime.now(timezone.utc).isoformat(),
        "lajush_source_sha": args.lajush_sha,
        "versions": {
            "lajush": version_probe([args.lajush, "--version"]),
            "fastsh": "v1.5.0 pinned release",
            "git_bash": version_probe([args.git_bash, "--version"]),
            "pwsh": version_probe(
                [args.pwsh, "-NoProfile", "-NonInteractive", "-Command",
                 "$PSVersionTable.PSVersion.ToString()"]),
        },
        "scheduled_by_temperature": scheduled_by_temp,
        "extra_lanes": "batch: 20 unique echo results; lajush/fastsh "
                       "one MCP run_batch call, gitbash/pwsh 20 "
                       "sequential warm-shell calls with marker each; "
                       "output: seq 1 100000 (pwsh 1..100000), MCP "
                       "returned text may be capped by each server, "
                       "native returns full stdout; token proxy is "
                       "returned bytes/4, not a tokenizer",
        "fastsh_pin": "v1.5.0",
        "fastsh_sha256": "046610d0efe44779a141b7a0841a88f02cd82d963743ce61c731a7d918d3d89d",
        "platform": platform.platform(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
        "n_warm_cold_per_lane_command": args.n,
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

    lines = ["| lane | temp | command | scheduled | attempted | failures | p50 ms | p95 ms | p99 ms | max ms | returned bytes p50 | token proxy p50 |",
             "|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|"]
    for key in sorted(summary):
        lane, temperature, command = key.split("|", 2)
        s = summary[key]
        if s["n"]:
            lines.append(
                f"| {lane} | {temperature} | `{command}` | "
                f"{s['scheduled']} | {s['attempted']} | {s['failures']} | "
                f"{s['p50_ms']:.3f} | {s['p95_ms']:.3f} | "
                f"{s['p99_ms']:.3f} | {s['max_ms']:.3f} | "
                f"{s['out_bytes_p50']} | {s['token_proxy_p50']:.1f} |")
        else:
            lines.append(f"| {lane} | {temperature} | `{command}` | 0 | "
                         f"{s['failures']} | - | - | - | - |")
    table = "\n".join(lines) + "\n"
    (out / "bench-summary.md").write_text(
        f"lajush dev source SHA: {args.lajush_sha}; "
        f"started {env_info['started_at_utc']}; "
        f"finished {env_info['finished_at_utc']}; "
        f"versions {env_info['versions']}; fastsh sha256 "
        f"{env_info['fastsh_sha256']}; scheduled per lane "
        f"{scheduled_by_temp}; percentiles nearest-rank over "
        f"successful samples. Batch interface: lajush/fastsh one MCP "
        f"run_batch call, Git Bash/pwsh 20 sequential warm-shell calls. "
        f"Output is returned text; MCP servers may cap it, native "
        f"shells return full stdout. Token proxy is returned bytes/4, "
        f"not a tokenizer count.\n\n{table}")
    print(table)
    total_failures = sum(failures.values())
    print(f"total failures: {total_failures} of {len(raw)} samples")
    return 1 if total_failures else 0


if __name__ == "__main__":
    sys.exit(main())
