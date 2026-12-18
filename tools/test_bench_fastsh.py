#!/usr/bin/env python3
"""Tests for tools/bench_fastsh.py (stdlib unittest, no build needed).

Regression pinned here (bench run 49515896468, 15 Dec 2026): every pwsh
grep sample failed (1000 warm + 1000 cold) while lajush/fastsh/gitbash
had zero failures. PowerShell 7 Select-String highlights the matched
text with ANSI escape sequences by default, and because the harness
captures pwsh stdout through a pipe outside the PowerShell host, the
escapes survive into the captured text: the line for match 299 arrives
as "f300.txt:299:<ESC>[7mline 29<ESC>[0m9", so the expected substring
"line 299" is never present. The pwsh lane must use -NoEmphasis (the
grep lane emits no colour when piped either), and a failed sample must
record why it failed instead of a bare ok=false.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import bench_fastsh as bench

def bash_path():
    """Git Bash on Windows (never the System32 WSL stub), bash elsewhere."""
    if os.name == "nt":
        git_bash = r"C:\Program Files\Git\bin\bash.exe"
        return git_bash if os.path.exists(git_bash) else None
    return shutil.which("bash")


GREP = bench.COMMANDS[3]
FIXTURE = "".join(f"line {i}\n" for i in range(1, 301))


class CommandTable(unittest.TestCase):
    def test_pwsh_grep_disables_emphasis(self):
        self.assertIn("-NoEmphasis", GREP[1],
                      "pwsh Select-String must not embed ANSI emphasis "
                      "in pipe-captured output")

    def test_expected_substring_is_the_last_match(self):
        self.assertEqual(GREP[2], "line 299")


class CheckSample(unittest.TestCase):
    def test_plain_select_string_output_passes(self):
        ok, error = bench.check_sample(
            "line 299", "f300.txt:299:line 299\n", False, None)
        self.assertTrue(ok)
        self.assertIsNone(error)

    def test_emphasised_output_fails_with_visible_escape_diagnostic(self):
        emphasised = "f300.txt:299:\x1b[7mline 29\x1b[0m9\n"
        ok, error = bench.check_sample("line 299", emphasised, False, None)
        self.assertFalse(ok)
        # The diagnostic must make the escape sequences visible, not
        # swallow them into terminal rendering.
        self.assertIn("\\x1b", error)
        self.assertIn("line 299", error)

    def test_failed_flag_preserves_detail(self):
        ok, error = bench.check_sample(
            "line 299", "", True, "exit 1; stderr='boom'")
        self.assertFalse(ok)
        self.assertIn("boom", error)

    def test_diagnostic_is_truncated(self):
        ok, error = bench.check_sample("needle", "x" * 100000, False, None)
        self.assertFalse(ok)
        self.assertLess(len(error), 1200)


class OutputSizes(unittest.TestCase):
    def test_chars_and_utf8_bytes(self):
        self.assertEqual(bench.output_sizes("abc"), (3, 3))
        self.assertEqual(bench.output_sizes("é"), (1, 2))
        self.assertEqual(bench.output_sizes(""), (0, 0))


class ColdTeardown(unittest.TestCase):
    """Cold MCP timing excludes teardown (the docstring contract).

    Regression: cold_call closed the server in a finally inside the
    timed callable, so kill+wait sat in every cold MCP sample while
    the methodology said teardown was excluded.
    """

    def test_close_happens_after_the_interval_ends(self):
        closed = []

        class FakeMcp:
            def __init__(self, exe, arg, work, env):
                pass

            def call(self, cmd):
                return "hello-agent", False, None

            def close(self):
                time.sleep(0.05)
                closed.append(True)

        text, failed, detail, ms, error = bench.measure(
            lambda: bench.cold_mcp("exe", "command", ".", {}, "true",
                                   factory=FakeMcp))
        self.assertEqual((text, failed, detail, error),
                         ("hello-agent", False, None, None))
        self.assertEqual(closed, [True], "teardown still happens")
        self.assertLess(ms, 40, "the 50 ms close is outside the interval")

    def test_a_failed_cold_attempt_still_excludes_close(self):
        class FakeMcp:
            def __init__(self, exe, arg, work, env):
                pass

            def call(self, cmd):
                raise RuntimeError("server ended")

            def close(self):
                time.sleep(0.05)

        text, failed, detail, ms, error = bench.measure(
            lambda: bench.cold_mcp("exe", "command", ".", {}, "true",
                                   factory=FakeMcp))
        self.assertTrue(failed)
        self.assertIn("server ended", error)
        self.assertLess(ms, 40)

    def test_relayoff_lane_environment(self):
        base = {"LAJUSH_CACHE": "off", "LAJUSH_SAME_MIN": "off"}
        self.assertEqual(bench.lane_env("lajush", base), base)
        env = bench.lane_env("lajush-relayoff", base)
        self.assertEqual(env["LAJUSH_RELAY"], "off")
        self.assertEqual(env["LAJUSH_SHARED"], "off")
        self.assertEqual(env["LAJUSH_CACHE"], "off")
        self.assertNotIn("LAJUSH_RELAY", base, "the base is not mutated")
        self.assertIn("lajush-relayoff", bench.LANES)


class BatchArgument(unittest.TestCase):
    def test_discovers_advertised_list_argument(self):
        tools = [{"name": "run_batch", "inputSchema": {
            "properties": {"cmds": {"type": "array"}}}}]
        self.assertEqual(bench.batch_argument(tools), "cmds")
        tools[0]["inputSchema"]["properties"] = {"commands": {}}
        self.assertEqual(bench.batch_argument(tools), "commands")
        with self.assertRaises(RuntimeError):
            bench.batch_argument([])


class ExtraValidators(unittest.TestCase):
    def test_batch_requires_every_unique_result(self):
        full = "\n".join(str(1000 + i) for i in range(1, 21))
        self.assertTrue(bench.check_batch(full, False, None)[0])
        self.assertFalse(bench.check_batch(full.rsplit("\n", 1)[0],
                                           False, None)[0])

    def test_output_native_complete_and_mcp_capped(self):
        native = "\n".join(str(i) for i in range(1, 100001))
        self.assertTrue(bench.check_output(native, False, None, True)[0])
        self.assertFalse(bench.check_output("1\n2", False, None, True)[0])
        self.assertTrue(bench.check_output(
            "1\n[summary: cut]", False, None, False)[0])


class FreshNative(unittest.TestCase):
    def test_failure_detail_carries_exit_and_stderr(self):
        with tempfile.TemporaryDirectory() as work:
            text, failed, detail = bench.fresh_native(
                [sys.executable, "-c"],
                "import sys; sys.stderr.write('boom\\n'); sys.exit(3)",
                work)
        self.assertTrue(failed)
        self.assertIn("exit 3", detail)
        self.assertIn("boom", detail)

    def test_success_detail_is_none(self):
        with tempfile.TemporaryDirectory() as work:
            text, failed, detail = bench.fresh_native(
                [sys.executable, "-c"], "print('hello-agent')", work)
        self.assertFalse(failed)
        self.assertIsNone(detail)
        self.assertIn("hello-agent", text)


@unittest.skipUnless(bash_path(), "bash not available")
class WarmBash(unittest.TestCase):
    def test_marker_status_and_detail(self):
        with tempfile.TemporaryDirectory() as work:
            shell = bench.WarmShell(
                [bash_path(), "--noprofile", "--norc"],
                work, "bash")
            try:
                text, failed, detail = shell.call("echo hello-agent")
                self.assertFalse(failed)
                self.assertIsNone(detail)
                self.assertIn("hello-agent", text)
                text, failed, detail = shell.call("false")
                self.assertTrue(failed)
                self.assertIn("exit status 1", detail)
            finally:
                shell.close()


# Windows only: the pwsh lane is a Windows benchmark lane, and pwsh on
# Linux does not emit the warm-shell marker for "-Command -" stdin
# input (hung the ubuntu CI job on PR #69's first head). The ubuntu
# runner image ships pwsh, so which("pwsh") alone is not enough.
@unittest.skipUnless(os.name == "nt" and shutil.which("pwsh"),
                     "pwsh lane tests are Windows-only")
class PwshGrepLane(unittest.TestCase):
    """The real lane, warm and cold, against the real fixture."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        Path(self.tmp.name, "f300.txt").write_text(FIXTURE)

    def tearDown(self):
        self.tmp.cleanup()

    def test_cold_pwsh_grep_passes_without_ansi(self):
        text, failed, detail = bench.fresh_native(
            ["pwsh", "-NoProfile", "-NonInteractive", "-Command"],
            GREP[1], self.tmp.name)
        self.assertFalse(failed, detail)
        self.assertNotIn("\x1b", text)
        ok, error = bench.check_sample(GREP[2], text, failed, detail)
        self.assertTrue(ok, error)

    def test_warm_pwsh_grep_passes_without_ansi(self):
        shell = bench.WarmShell(
            ["pwsh", "-NoProfile", "-NonInteractive", "-Command", "-"],
            self.tmp.name, "pwsh")
        try:
            text, failed, detail = shell.call(GREP[1])
        finally:
            shell.close()
        self.assertFalse(failed, detail)
        self.assertNotIn("\x1b", text)
        ok, error = bench.check_sample(GREP[2], text, failed, detail)
        self.assertTrue(ok, error)

    def test_emphasis_variant_is_the_failure_mode(self):
        # Without -NoEmphasis the captured text either carries ANSI
        # escapes splitting "line 299" (the observed failure) or, on a
        # future pwsh that strips them for redirected output, passes.
        # Either way the diagnostic path must explain a failure.
        text, failed, detail = bench.fresh_native(
            ["pwsh", "-NoProfile", "-NonInteractive", "-Command"],
            "Select-String 'line 29' f300.txt", self.tmp.name)
        if "\x1b" in text:
            ok, error = bench.check_sample(GREP[2], text, failed, detail)
            self.assertFalse(ok)
            self.assertIn("\\x1b", error)


class EndToEnd(unittest.TestCase):
    def run_harness(self, lanes, extra):
        with tempfile.TemporaryDirectory() as out:
            proc = subprocess.run(
                [sys.executable,
                 str(Path(__file__).with_name("bench_fastsh.py")),
                 "--lajush", "unused", "--lanes", lanes, "--n", "2",
                 "--out", out] + extra,
                capture_output=True, text=True, timeout=300)
            raw = [json.loads(line) for line in
                   Path(out, "bench-raw.jsonl").read_text().splitlines()]
            summary = json.loads(
                Path(out, "bench-summary.json").read_text())
        return proc, raw, summary

    @unittest.skipUnless(bash_path(), "bash not available")
    def test_gitbash_lane_rows_carry_output_sizes(self):
        proc, raw, summary = self.run_harness(
            "gitbash", ["--git-bash", bash_path()])
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(len(raw), 2 * 4 * 2 + 4)
        for row in raw:
            self.assertTrue(row["ok"], row)
            self.assertIn("out_chars", row)
            self.assertIn("out_bytes", row)
            self.assertNotIn("error", row)
        grep_rows = [r for r in raw if r["command"] == GREP[0]]
        self.assertTrue(all(r["out_chars"] > 0 for r in grep_rows))
        cell = summary["summary"][f"gitbash|warm|{GREP[0]}"]
        self.assertGreater(cell["out_chars_p50"], 0)
        batch = summary["summary"]["gitbash|batch|20x echo result"]
        self.assertEqual((batch["scheduled"], batch["attempted"]), (2, 2))
        self.assertGreater(batch["token_proxy_p50"], 0)

    @unittest.skipUnless(os.name == "nt" and shutil.which("pwsh"),
                         "pwsh lane tests are Windows-only")
    def test_pwsh_lane_all_commands_pass(self):
        proc, raw, summary = self.run_harness("pwsh", [])
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        failures = [r for r in raw if not r["ok"]]
        self.assertEqual(failures, [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
