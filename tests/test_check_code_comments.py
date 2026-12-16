"""@param argv: optional test runner arguments."""

import importlib.util
import tempfile
import unittest
from pathlib import Path


MODULE_PATH = Path(__file__).parents[1] / "scripts" / "check_code_comments.py"
SPEC = importlib.util.spec_from_file_location("check_code_comments", MODULE_PATH)
CHECKER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECKER)


class CodeCommentGateTests(unittest.TestCase):
    def scan(self, name, text, changed=None):
        """@param name: fixture file name. @param text: fixture source. @param changed: changed lines."""
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / name
            path.write_text(text)
            return CHECKER.scan_file(path, changed)

    def codes(self, findings):
        """@param findings: checker findings."""
        return [finding.code for finding in findings]

    def test_rust_compliant(self):
        text = "/// @param input — source text; @param limit — maximum results.\nfn take(input: &str, limit: usize) -> &str { input }\n"
        self.assertEqual([], self.scan("sample.rs", text))

    def test_rust_summary_and_missing_param(self):
        text = "// Summarizes the input.\nfn take(input: &str, limit: usize) -> &str { input }\n"
        self.assertEqual(["C002", "C003", "C003"], self.codes(self.scan("sample.rs", text)))

    def test_comment_block_over_two_lines(self):
        text = "/// One.\n/// Two.\n/// Three.\nfn run() {}\n"
        self.assertIn("C001", self.codes(self.scan("sample.rs", text)))

    def test_javascript_param(self):
        text = "/** @param {string} input - Source. @param {number} limit - Maximum. */\nfunction take(input, limit) { return input; }\n"
        self.assertEqual([], self.scan("sample.js", text))

    def test_python_param(self):
        text = "def take(input, limit):\n    \"\"\"@param input: source. @param limit: maximum.\"\"\"\n    return input\n"
        self.assertEqual([], self.scan("sample.py", text))

    def test_unknown_param(self):
        text = "/// @param wrong — not a parameter.\nfn take(input: &str) -> &str { input }\n"
        self.assertEqual(["C003", "C004"], self.codes(self.scan("sample.rs", text)))

    def test_diff_limits_legacy_findings(self):
        text = "// Legacy summary.\nfn old(input: &str) {}\n/// @param value — current value.\nfn current(value: u8) {}\n"
        self.assertEqual([], self.scan("sample.rs", text, {3, 4}))

    def test_parse_diff(self):
        diff = "+++ b/src/lib.rs\n@@ -1,0 +2,2 @@\n+fn run() {}\n+fn stop() {}\n"
        self.assertEqual({"src/lib.rs": {2, 3}}, CHECKER.parse_diff(diff))

    def test_block_and_quad_slash_summary(self):
        self.assertIn("C002", self.codes(self.scan("sample.rs", "/* Explains logic. */\nfn run() {}\n")))
        self.assertIn("C002", self.codes(self.scan("sample.rs", "//// Summary.\nfn run() {}\n")))
        self.assertEqual([], self.scan("sample.rs", "/** @param x — value. */\nfunction run(x) {}\n".replace("function run", "fn run")))

    def test_rust_generic_and_lifetime_receiver(self):
        text = "/// @param x — value.\nfn take<T: Iterator<Item = u8>>(x: T) {}\n"
        self.assertEqual([], self.scan("sample.rs", text))
        text = "impl S { fn get(&'a self, x: u8) {} }\n"
        self.assertEqual(["C003"], self.codes(self.scan("sample.rs", text)))

    def test_doc_example_not_phantom(self):
        text = "/// Example: fn fake(x: u8) {}\nfn run() {}\n"
        self.assertEqual([], self.scan("sample.rs", text))

    def test_directive_strictness_and_todo(self):
        self.assertIn("C002", self.codes(self.scan("sample.rs", "// generated summary here\nfn run() {}\n")))
        self.assertEqual([], self.scan("sample.rs", "// TODO(#123): revisit.\nfn run() {}\n"))
        self.assertEqual([], self.scan("sample.rs", "// SPDX-License-Identifier: MIT\n// Copyright 2026 Example\nfn run() {}\n"))

    def test_js_method_and_arrow(self):
        self.assertIn("C003", self.codes(self.scan("sample.js", "class S { constructor(x) {} }\n")))
        self.assertIn("C003", self.codes(self.scan("sample.js", "const run = x => x;\n")))
        self.assertEqual([], self.scan("sample.js", "run(x);\n"))

    def test_yaml_comment(self):
        self.assertIn("C002", self.codes(self.scan("ci.yml", "# Explains the job.\nname: ci\n")))

    def test_parse_diff_deleted_file(self):
        diff = "+++ /dev/null\n@@ -1,2 +0,0 @@\n-fn old() {}\n-fn older() {}\n+++ b/src/lib.rs\n@@ -1,0 +2,1 @@\n+fn run() {}\n"
        self.assertEqual({"src/lib.rs": {2}}, CHECKER.parse_diff(diff))

    def test_parse_diff_deletion_only_and_no_newline(self):
        diff = "+++ b/src/lib.rs\n@@ -1,3 +1,2 @@\n-/// @param x — value.\n fn run(x: u8) {}\n\\ No newline at end of file\n+fn stop() {}\n"
        self.assertEqual({"src/lib.rs": {1, 2}}, CHECKER.parse_diff(diff))


if __name__ == "__main__":
    unittest.main()
