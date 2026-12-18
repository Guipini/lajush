#!/usr/bin/env python3
"""@param argv: unittest arguments. Tests for tools/bench_linux.py."""

import copy
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import bench_linux as bench

GOOD = {
    "cold_cli_true": {"lajush": {"p50_ms": 6.0, "p95_ms": 8.0, "samples": 100}, "native_bash": {"p50_ms": 3.0, "p95_ms": 4.0, "samples": 100}},
    "cold_cli_echo": {"lajush": {"p50_ms": 6.0, "p95_ms": 8.0, "samples": 100}, "native_bash": {"p50_ms": 3.0, "p95_ms": 4.0, "samples": 100}},
    "mcp_warm_true": {"p50_ms": 0.2, "p95_ms": 0.5, "samples": 250},
    "mcp_warm_echo": {"p50_ms": 0.3, "p95_ms": 0.6, "samples": 250},
    "batch20": {
        "mcp": {"p50_ms": 4.0, "p95_ms": 6.0, "samples": 50},
        "cli": {"p50_ms": 40.0, "p95_ms": 48.0, "samples": 50},
        "native_sequential": {"p50_ms": 60.0, "p95_ms": 70.0, "samples": 50},
    },
    "rss": {"mcp_idle_kib": 12000, "cold_child_max_kib": 20000},
    "output": {
        "mcp_seq_100000_bytes": 4200,
        "cli_seq_100000_bytes": 4188,
        "native_seq_100000_bytes": 588895,
    },
    "cold_cli_awk": {"lajush": {"p50_ms": 7.0, "p95_ms": 9.0, "samples": 100}, "native_bash": {"p50_ms": 4.0, "p95_ms": 5.0, "samples": 100}},
    "faults": {"timeout-containment": {"ok": True, "detail": "status 124"}},
    "startup_trace_ms": {stage: 1.0 for stage in bench.TRACE_STAGES},
    "binary_bytes": 26000000,
}


class BenchLinux(unittest.TestCase):
    def test_summarise_uses_median_of_round_medians(self):
        summary = bench.summarise([[1.0, 2.0, 100.0], [3.0, 4.0, 5.0], [9.0, 9.0, 9.0]])
        self.assertEqual(summary["p50_ms"], 4.0)
        self.assertEqual(summary["samples"], 9)

    def test_good_report_passes_gate(self):
        self.assertEqual(bench.evaluate(copy.deepcopy(GOOD)), [])

    def test_warm_regression_fails_gate(self):
        report = copy.deepcopy(GOOD)
        report["mcp_warm_true"]["p50_ms"] = 50.0
        failures = bench.evaluate(report)
        self.assertTrue(any(f.startswith("mcp-warm-true") for f in failures))

    def test_cold_regression_beyond_overhead_fails_gate(self):
        report = copy.deepcopy(GOOD)
        report["cold_cli_true"]["lajush"]["p50_ms"] = 100.0
        failures = bench.evaluate(report)
        self.assertTrue(any(f.startswith("cold-cli-true") for f in failures))

    def test_cold_ratio_noise_within_overhead_passes_gate(self):
        report = copy.deepcopy(GOOD)
        report["cold_cli_true"] = {
            "lajush": {"p50_ms": 3.595, "p95_ms": 4.683, "samples": 100},
            "native_bash": {"p50_ms": 1.127, "p95_ms": 1.589, "samples": 100}}
        self.assertEqual(bench.evaluate(report), [])

    def test_output_cap_regression_fails_gate(self):
        report = copy.deepcopy(GOOD)
        report["output"]["mcp_seq_100000_bytes"] = 588895
        failures = bench.evaluate(report)
        self.assertTrue(any(f.startswith("output-cap") for f in failures))

    def test_awk_regression_fails_gate(self):
        report = copy.deepcopy(GOOD)
        report["cold_cli_awk"]["lajush"]["p50_ms"] = 100.0
        failures = bench.evaluate(report)
        self.assertTrue(any(f.startswith("cold-cli-awk") for f in failures))

    def test_fault_failure_fails_gate(self):
        report = copy.deepcopy(GOOD)
        report["faults"]["timeout-containment"] = {"ok": False, "detail": "status 0"}
        failures = bench.evaluate(report)
        self.assertTrue(any(f.startswith("fault-timeout-containment") for f in failures))

    def test_missing_trace_stage_fails_gate(self):
        report = copy.deepcopy(GOOD)
        del report["startup_trace_ms"]["worker-ready"]
        failures = bench.evaluate(report)
        self.assertTrue(any(f.startswith("startup-trace") for f in failures))

    def test_render_names_lanes_and_verdict(self):
        text = bench.render(copy.deepcopy(GOOD), [])
        self.assertIn("MCP warm `true`", text)
        self.assertIn("cold CLI awk sum", text)
        self.assertIn("Fault timeout-containment: PASS", text)
        self.assertIn("Startup trace median", text)
        self.assertIn("Gate: PASS", text)


if __name__ == "__main__":
    unittest.main()
