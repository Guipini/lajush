#!/usr/bin/env python3
"""Unit tests for the Linux benchmark gate threshold logic."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import linux_bench_gate as gate


def cell(p50, p95=None, failures=0):
    """Build a summary cell like measure produces. @param p50: median milliseconds. @param p95: 95th percentile milliseconds, defaults to p50. @param failures: failed sample count."""
    return {"n": 50, "p50_ms": p50, "p95_ms": p50 if p95 is None else p95,
            "min_ms": p50, "max_ms": p50, "failures": failures,
            "first_error": "boom" if failures else None,
            "out_bytes": 0, "est_tokens": 0}


class PercentileTest(unittest.TestCase):
    """Nearest-rank percentile behaviour."""

    def test_percentiles(self):
        """p50 and p95 read the expected nearest ranks."""
        samples = list(range(1, 101))
        self.assertEqual(gate.percentile(samples, 50), 50)
        self.assertEqual(gate.percentile(samples, 95), 95)
        self.assertEqual(gate.percentile([7.0], 95), 7.0)


class ThresholdTest(unittest.TestCase):
    """Baseline passes; material regression fails, per lane."""

    def check(self, lane, measured, native):
        """Run check_cell and return its failure list. @param lane: lane name under test. @param measured: summary cell for the lane. @param native: summary cell for cold-native."""
        failures = []
        gate.check_cell(lane, "true", measured, native, failures)
        return failures

    def test_baseline_passes(self):
        """18 Dec 2026 baseline numbers pass both lanes."""
        native = cell(3.14, 4.0)
        self.assertEqual(self.check("cold-cli", cell(6.28, 8.0), native),
                         [])
        self.assertEqual(self.check("warm-mcp", cell(0.15, 1.08), native),
                         [])

    def test_cold_ratio_regression_fails(self):
        """Cold CLI beyond the ratio ceiling fails."""
        failures = self.check("cold-cli", cell(12.0), cell(3.0))
        self.assertTrue(any("ratio" in f for f in failures))

    def test_cold_absolute_regression_fails(self):
        """Cold CLI beyond the absolute p50 ceiling fails."""
        failures = self.check("cold-cli", cell(20.0), cell(10.0))
        self.assertTrue(any("exceeds 15" in f for f in failures))

    def test_warm_regression_fails(self):
        """Warm MCP slower than half of native cold fails."""
        failures = self.check("warm-mcp", cell(1.9, 3.0), cell(3.14))
        self.assertTrue(any("native" in f for f in failures))

    def test_warm_p95_regression_fails(self):
        """Warm MCP p95 beyond the ceiling fails."""
        failures = self.check("warm-mcp", cell(0.2, 20.0), cell(3.14))
        self.assertTrue(any("p95" in f for f in failures))

    def test_failed_samples_fail(self):
        """Any failed sample fails the cell outright."""
        failures = self.check("cold-cli", cell(6.0, failures=2), cell(3.0))
        self.assertTrue(any("failed samples" in f for f in failures))


class FailClosedTest(unittest.TestCase):
    """Broken output and unreadable RSS must fail, never pass."""

    def test_mcp_error_reply_fails(self):
        """A JSON-RPC error reply is a failed sample."""
        server = gate.Mcp.__new__(gate.Mcp)
        server.request = lambda method, params: {
            "error": {"code": -1, "message": "boom"}}
        ms, size, text, error = server.call("true")
        self.assertIsNone(ms)
        self.assertIn("MCP error reply", error)

    def test_sleep_failure_rss_fails(self):
        """A sleep command that errors reports an RSS failure."""
        peak, error = gate.cold_tree_rss_kb(["false"], ".")
        self.assertIsNotNone(error)

    def test_warm_tightened_threshold_fails(self):
        """Warm p50 beyond the tightened ceiling fails."""
        failures = []
        gate.check_cell("warm-mcp", "true", cell(1.9, 3.0),
                        cell(6.0), failures)
        self.assertTrue(failures)


if __name__ == "__main__":
    unittest.main()
