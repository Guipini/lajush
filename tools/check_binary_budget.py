#!/usr/bin/env python3
"""Binary size and peak-RSS budget gate; see docs for the budget table.
@param argv - command-line arguments; @returns process exit code.
"""
import argparse
import gzip
import json
import os
import resource
import statistics
import subprocess
import sys
import tempfile
import time


def measure_one(command, cwd):
    """@param command - argv list to run; @param cwd - working directory.
    @returns dict with exit code, wall seconds and peak child RSS in KiB.
    """
    start = time.time()
    proc = subprocess.run(command, cwd=cwd, capture_output=True, text=True, timeout=900)
    rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    return {"exit": proc.returncode, "wall_s": round(time.time() - start, 3),
            "peak_rss_kib": int(rss), "stdout_tail": proc.stdout[-500:],
            "stderr_tail": proc.stderr[-500:]}


def measure_repeated(command, cwd, runs):
    """@param command - argv list; @param cwd - working directory; @param runs - repetitions.
    @returns list of per-run measurements, each from a fresh wrapper process.
    """
    results = []
    for _ in range(runs):
        wrapper = [sys.executable, os.path.abspath(__file__), "--measure-one", "--cwd", cwd, "--"] + command
        out = subprocess.run(wrapper, capture_output=True, text=True, timeout=960)
        results.append(json.loads(out.stdout.strip().splitlines()[-1]))
    return results


def generate_fixture(root, files):
    """@param root - fixture directory; @param files - number of source files.
    @returns total bytes written across the deterministic corpus-v1 fixture.
    """
    langs = ["py", "ts", "rs", "go"]
    total = 0
    for i in range(files):
        lang = langs[i % 4]
        folder = os.path.join(root, f"pkg{i % 25:02d}")
        os.makedirs(folder, exist_ok=True)
        lines = ["package corpus", ""] if lang == "go" else []
        for j in range(20):
            nxt = f"process_{i}_{j + 1}" if j < 19 else f"process_{(i + 1) % files}_0"
            call = f"{nxt}(value + {j})" if j < 19 else f"value + {j}"
            if lang == "py":
                lines += [f"def process_{i}_{j}(value):", f"    # handler service flow step {j}",
                          f"    return {call}", ""]
            elif lang == "ts":
                lines += [f"export function process_{i}_{j}(value: number): number {{",
                          f"  // handler service flow step {j}", f"  return {call};", "}"]
            elif lang == "rs":
                lines += [f"pub fn process_{i}_{j}(value: i64) -> i64 {{",
                          f"    // handler service flow step {j}", f"    {call}", "}"]
            else:
                lines += [f"func process_{i}_{j}(value int) int {{",
                          f"\t// handler service flow step {j}", f"\treturn {call}", "}"]
        data = ("\n".join(lines) + "\n").encode()
        with open(os.path.join(folder, f"mod{i:03d}.{lang}"), "wb") as handle:
            handle.write(data)
        total += len(data)
    return total


def check(report, name, value, ceiling):
    """@param report - report dict; @param name - check name; @param value - measured value.
    @param ceiling - maximum allowed value; @returns True when within budget.
    """
    ok = ceiling is None or value <= ceiling
    report["checks"][name] = {"value": value, "ceiling": ceiling, "ok": ok}
    return ok


def main(argv=None):
    """@param argv - optional argument list; @returns 0 pass, 1 budget failure, 2 usage error.
    """
    parser = argparse.ArgumentParser(description="Binary size and peak-RSS budget gate")
    parser.add_argument("binary", nargs="?")
    parser.add_argument("--max-bytes", type=int)
    parser.add_argument("--max-gzip-bytes", type=int)
    parser.add_argument("--max-rss-kib", type=int)
    parser.add_argument("--index-fixture", action="store_true")
    parser.add_argument("--fixture-files", type=int, default=500)
    parser.add_argument("--max-index-rss-kib", type=int)
    parser.add_argument("--max-explore-rss-kib", type=int)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--measure-one", action="store_true")
    parser.add_argument("--cwd", default=".")
    argv = list(sys.argv[1:] if argv is None else argv)
    smoke = argv[argv.index("--") + 1:] if "--" in argv else []
    if "--" in argv:
        argv = argv[:argv.index("--")]
    args = parser.parse_args(argv)
    if args.measure_one:
        print(json.dumps(measure_one(smoke, args.cwd)))
        return 0
    if not args.binary or not os.path.isfile(args.binary):
        parser.error("binary path is required and must exist")
    binary = os.path.abspath(args.binary)
    with open(binary, "rb") as handle:
        data = handle.read()
    report = {"binary": binary, "checks": {}}
    ok = check(report, "size_bytes", len(data), args.max_bytes)
    ok = check(report, "gzip9_bytes", len(gzip.compress(data, compresslevel=9, mtime=0)),
               args.max_gzip_bytes) and ok
    if smoke:
        command = [binary if part == "{bin}" else part for part in smoke]
        runs = measure_repeated(command, ".", args.runs)
        report["smoke_runs"] = runs
        median = int(statistics.median(run["peak_rss_kib"] for run in runs))
        ok = all(run["exit"] == 0 for run in runs) and ok
        ok = check(report, "smoke_median_peak_rss_kib", median, args.max_rss_kib) and ok
    if args.index_fixture:
        with tempfile.TemporaryDirectory(prefix="binary-budget-fixture-") as root:
            report["fixture"] = {"files": args.fixture_files,
                                 "bytes": generate_fixture(root, args.fixture_files)}
            index = measure_repeated([binary, "init", "-y", "."], root, 1)[0]
            explore = measure_repeated(
                [binary, "explore", "process handler service flow"], root, args.runs)
            report["index_run"] = index
            report["explore_runs"] = explore
            ok = index["exit"] == 0 and all(run["exit"] == 0 for run in explore) and ok
            ok = check(report, "index_peak_rss_kib", index["peak_rss_kib"],
                       args.max_index_rss_kib) and ok
            median = int(statistics.median(run["peak_rss_kib"] for run in explore))
            ok = check(report, "explore_median_peak_rss_kib", median,
                       args.max_explore_rss_kib) and ok
    report["ok"] = bool(ok)
    print(json.dumps(report, indent=2))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
