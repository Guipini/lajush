"""@param argv: optional test runner arguments."""

import importlib.util
import tempfile
import unittest
from pathlib import Path


MODULE_PATH = Path(__file__).parents[1] / "scripts" / "check_code_comments.py"
if not MODULE_PATH.exists():
    MODULE_PATH = Path(__file__).parents[1] / "check_code_comments.py"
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

    def test_rust_move_closure_param(self):
        text = "// @param line: buffer.\nfn f() { let read = move |line: &mut Vec<u8>| line.len(); }\n"
        self.assertEqual([], self.scan("sample.rs", text))

    def test_rust_summary_and_missing_param(self):
        text = "// Summarizes the input.\nfn take(input: &str, limit: usize) -> &str { input }\n"
        self.assertEqual(["C002", "C003", "C003"], self.codes(self.scan("sample.rs", text)))

    def test_comment_block_over_two_lines(self):
        text = "/// One.\n/// Two.\n/// Three.\nfn run() {}\n"
        self.assertIn("C001", self.codes(self.scan("sample.rs", text)))

    def test_documented_tests_are_separate_blocks(self):
        text = "/// One.\n/// Two.\n#[test]\nfn first() {}\n\n/// Three.\n/// Four.\n#[test]\nfn second() {}\n"
        self.assertNotIn("C001", self.codes(self.scan("sample.rs", text, {8})))
        split = "/// One.\n#[test]\n/// Two.\n/// Three.\nfn run() {}\n"
        self.assertIn("C001", self.codes(self.scan("sample.rs", split)))
        blank = "/// One.\n#[test]\n\n/// Two.\n/// Three.\nfn run() {}\n"
        self.assertIn("C001", self.codes(self.scan("sample.rs", blank)))
        multiline = "/// One.\n#[cfg_attr(\n    test,\n    allow(dead_code)\n)]\n/// Two.\n/// Three.\nfn run() {}\n"
        self.assertIn("C001", self.codes(self.scan("sample.rs", multiline)))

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

    def test_go_param_unnamed_grouped_and_interface(self):
        self.assertEqual([], self.scan("sample.go", "// @param x - value.\nfunc Take(x int) {}\n"))
        self.assertEqual([], self.scan("sample.go", "func Take(Config, pkg.Config, *Other) {}\n"))
        self.assertEqual([], self.scan("sample.go", "// @param a - first. @param b - second.\nfunc Take(a, b int) {}\n"))
        self.assertIn("C003", self.codes(self.scan("sample.go", "type R interface { Read(p []byte) (n int, err error) }\n")))
        self.assertIn("C003", self.codes(self.scan("sample.go", "type S[T any] interface {\n Read(p []byte) (n int, err error)\n}\n")))
        self.assertIn("C003", self.codes(self.scan("sample.go", "type Handler func(x int)\n")))
        self.assertEqual([], self.scan("sample.go", "var text = `\n// not a comment\nfunc Fake(x int) {}\n`\nfunc Run() {}\n"))

    def test_shell_param_function_heredoc_and_body_scope(self):
        self.assertEqual([], self.scan("sample.sh", "#!/bin/sh\n# @param $1 - value.\nrun() { echo \"$1\"; }\n"))
        self.assertIn("C003", self.codes(self.scan("sample.sh", "function run {\n echo \"$1\"\n}\n")))
        self.assertEqual([], self.scan("sample.sh", "echo 'hello # not comment'\ncat <<'EOF'\n# not comment $1\nEOF\nrun() { echo ok; }\n"))
        self.assertEqual(["C003"], self.codes(self.scan("sample.sh", "run() { echo ok; }\nother() { echo \"$1\"; }\n")))
        self.assertEqual([], self.scan("sample.sh", "# @param $2 - second. @param $@ - values.\nrun() { echo \"${2} $@\"; }\n"))

    def test_python_docstring_and_string_literal(self):
        long_doc = 'def take(x):\n    """Summary.\n\n    @param x: value.\n    """\n    return x\n'
        self.assertIn("C001", self.codes(self.scan("sample.py", long_doc)))
        self.assertIn("C001", self.codes(self.scan("sample.py", '"""One.\nTwo.\nThree.\n"""\ndef run():\n    pass\n')))
        self.assertEqual([], self.scan("sample.py", 'text = """\n# not comment\ndef fake(x): pass\n"""\ndef run():\n    pass\n'))
        self.assertEqual([], self.scan("sample.py", 'def take(*args, **kwargs):\n    """@param *args: values. @param **kwargs: options."""\n    return args\n'))

    def test_license_does_not_hide_summary(self):
        self.assertEqual([], self.scan("sample.sh", "#!/bin/sh\n# SPDX-License-Identifier: MIT\n# Copyright 2026 Example Team\nrun() { echo ok; }\n"))
        self.assertIn("C002", self.codes(self.scan("sample.rs", "// SPDX-License-Identifier: MIT\n// Summary hidden.\nfn run() {}\n")))
        self.assertIn("C002", self.codes(self.scan("sample.rs", "// Copyright handling is explained here.\nfn run() {}\n")))
        self.assertIn("C002", self.codes(self.scan("sample.rs", "/* SPDX-License-Identifier: MIT\n * Summary hidden.\n */\nfn run() {}\n")))

    def test_parse_diff_deletion_only_and_no_newline(self):
        diff = "+++ b/src/lib.rs\n@@ -1,3 +1,2 @@\n-/// @param x — value.\n fn run(x: u8) {}\n\\ No newline at end of file\n+fn stop() {}\n"
        self.assertEqual({"src/lib.rs": {1, 2}}, CHECKER.parse_diff(diff))

    def test_go_receiver_types_literals_and_multiple(self):
        self.assertEqual([], self.scan("sample.go", "package p\n// @param x - value.\nfunc (s *Server) Handle(x int) {}\n"))
        self.assertIn("C003", self.codes(self.scan("sample.go", "package p\nfunc (s *Server) Handle(x int) {}\n")))
        for text in (
            "package p\nvar h func(x int)\n",
            "package p\nvar h map[string]func(x int)\n",
            "package p\nvar h chan func(x int)\n",
            "package p\nvar h []func(x int)\n",
            "package p\ntype S struct { A, B func(x int) }\n",
            "package p\nfunc Run() { h := func(x int) {}; _ = h }\n",
            "package p\nfunc Run() { Register(func(x int) {}) }\n",
            "package p\nfunc Run() { defer func(x int) {}(1) }\n",
            "package p\nfunc F[T [3]int](x T) {}\n",
            "package p\nfunc F[T interface{ ~[]byte }](x T) {}\n",
        ):
            self.assertIn("C003", self.codes(self.scan("sample.go", text)), text)
        findings = self.scan("sample.go", "package p\nfunc A(x int) {}; func B(y int) {}\n")
        self.assertEqual(2, len([item for item in findings if item.code == "C003"]))
        findings = self.scan("sample.go", "package p\ntype I interface { A(x int); B(y int) }\n")
        self.assertEqual(2, len([item for item in findings if item.code == "C003"]))
        self.assertEqual([], self.scan("sample.go", "package p\n/* @param x - value.\n*/\nfunc F(x int) {}\n"))
        self.assertIn("C002", self.codes(self.scan("sample.go", "package p\n/// Summary explains logic.\nfunc F() {}\n")))
        self.assertIn("C002", self.codes(self.scan("sample.go", "package p\n/** Summary explains logic. */\nfunc F() {}\n")))
        self.assertIn("C002", self.codes(self.scan("sample.go", "package p\n//nolint This summary explains logic.\nfunc F() {}\n")))

    def test_shell_adversarial_cases(self):
        self.assertIn("C003", self.codes(self.scan("sample.sh", "run() ( echo \"$1\" )\n")))
        self.assertIn("C003", self.codes(self.scan("sample.sh", "function run() ( echo \"$1\" )\n")))
        self.assertIn("C003", self.codes(self.scan("sample.sh", "run() {\n  cat <<EOF\nvalue $1\nEOF\n}\n")))
        self.assertIn("C003", self.codes(self.scan("sample.sh", "run() { echo \"${#1}\"; }\n")))
        self.assertIn("C002", self.codes(self.scan("sample.sh", "echo ok;# Summary explains logic.\n")))
        self.assertIn("C002", self.codes(self.scan("sample.sh", "cat <<EOF.1\nbody\nEOF.1\n# Summary explains logic.\n")))
        shift = "run() {\n  x=$((1 << n))\n  echo \"$1\"\n}\n# Summary after shift.\nother() { echo \"$1\"; }\n"
        self.assertEqual({"C002", "C003"}, set(self.codes(self.scan("sample.sh", shift))))
        self.assertEqual([], self.scan("sample.sh", "run() {\n  echo 'first\n# not a comment $1\nlast'\n}\n"))
        self.assertEqual([], self.scan("sample.sh", "# @param $1 - value.\nrun() { echo \"$10\"; }\n"))
        self.assertEqual([], self.scan("sample.sh", "run() { echo \"\\$1\"; }\n"))
        nested = "# @param $1 - outer.\nouter() {\n  echo \"$1\"\n  inner() { echo \"$2\"; }\n}\n"
        findings = self.scan("sample.sh", nested)
        self.assertEqual(["inner missing @param $2"], [item.message for item in findings])
        findings = self.scan("sample.sh", "a() { echo \"$1\"; }; b() { echo \"$2\"; }\n")
        self.assertEqual(2, len([item for item in findings if item.code == "C003"]))
        self.assertIn("C003", self.codes(self.scan("sample.sh", "run() {\n  echo }\n  echo \"$1\"\n}\n")))
        self.assertIn("C003", self.codes(self.scan("sample.bash", "# Summary.\nrun() { echo \"$1\"; }\n")))
        self.assertIn("C003", self.codes(self.scan("sample.zsh", "run() { echo \"$1\"; }\n")))

    def test_python_split_lambda_and_method_scope(self):
        split = "# @param a: one.\n# @param b: two.\ndef f(a, b, c, d):\n    \"\"\"@param c: three.\n    @param d: four.\"\"\"\n    pass\n"
        self.assertIn("C001", self.codes(self.scan("sample.py", split)))
        self.assertIn("C003", self.codes(self.scan("sample.py", "handler = lambda x, y: x + y\n")))
        method = "class S:\n    if True:\n        def m(self, x):\n            \"\"\"@param x: value.\"\"\"\n            pass\n"
        self.assertEqual([], self.scan("sample.py", method))
        self.assertIn("C003", self.codes(self.scan("sample.py", "def f(x):\n    \"\"\"@param x\"\"\"\n    pass\n")))
        self.assertIn("C003", self.codes(self.scan("sample.py", "def f(x):\n    \"\"\"Example mentions @param x in passing.\"\"\"\n    pass\n")))
        self.assertIn("C003", self.codes(self.scan("sample.pyi", "def f(x): ...\n")))
        self.assertIn("C003", self.codes(self.scan("sample.mjs", "function f(x) {}\n")))

    def test_license_and_directive_summary_hiding(self):
        for text in (
            "// Copyright 2026 This Function Parses Input\nfn run() {}\n",
            "// SPDX-FileCopyrightText: Copyright 2026 This Function Parses Input\nfn run() {}\n",
            "// Licensed under the parser handles retries license\nfn run() {}\n",
            "// SAFETY: This summary explains ordinary logic.\nfn run() {}\n",
            "// @param x - This summary explains logic.\nfn run() {}\n",
        ):
            self.assertTrue(self.scan("sample.rs", text), text)
        self.assertEqual([], self.scan("sample.rs", "// Copyright 2026 Example Team\n// Licensed under the MIT license\nfn run() {}\n"))

    def test_round_two_adversarial_cases(self):
        self.assertIn("C001", self.codes(self.scan("sample.js", "/** @param a - one. */\n/** @param b - two. */\n/** @param c - three. */\nfunction f(a, b, c) {}\n")))
        self.assertIn("C001", self.codes(self.scan("sample.rs", "/// Summary one.\n/** Summary two. */\n/// Summary three.\nfn run() {}\n")))
        for text in (
            "class S {\n  m(x) {}\n}\n",
            "const o = {\n  m: (x) => x\n};\n",
            "const f = function(x) {};\n",
            "export default (x) => x;\n",
            "class S {\n  #m(x) {}\n}\n",
        ):
            self.assertIn("C003", self.codes(self.scan("sample.js", text)), text)
        self.assertIn("C003", self.codes(self.scan("sample.ts", "interface I {\n  m(x: string): void;\n}\n")))
        self.assertIn("C003", self.codes(self.scan("sample.ts", "type H = (x: string) => void;\n")))
        findings = self.scan("sample.js", "const a = (x) => x, b = (y) => y;\n")
        self.assertEqual(2, len([item for item in findings if item.code == "C003"]))
        self.assertEqual([], self.scan("sample.rs", "/// @param \u00e9lan - value.\nfn f(\u00e9lan: u8) {}\n"))
        self.assertIn("C003", self.codes(self.scan("sample.rs", "/// @param x - .\nfn f(x: u8) {}\n")))
        self.assertIn("C002", self.codes(self.scan("sample.go", "package p\n//go:build linux Summary explains logic.\nfunc F() {}\n")))
        self.assertEqual([], self.scan("sample.js", "const re = /\\/\\//;\n"))
        self.assertEqual([], self.scan("sample.java", "class S { String s = \"\"\"\n// not comment\n\"\"\"; }\n"))
        self.assertEqual([], self.scan("sample.php", "<?php\n$s = <<<EOF\n// not comment\nEOF;\nfunction run() {}\n"))
        self.assertIn("C003", self.codes(self.scan("sample.rs", "static F: fn(u8) -> u8 = |x| x;\n")))
        self.assertIn("C003", self.codes(self.scan("sample.sh", "foo.bar() { echo \"$1\"; }\n")))

    def test_round_three_adversarial_cases(self):
        self.assertIn("C003", self.codes(self.scan("sample.rs", "fn r#type(x: u8) {}\n")))
        self.assertEqual([], self.scan("sample.rs", "/// @param r#type - value.\nfn f(r#type: u8) {}\n"))
        self.assertIn("C001", self.codes(self.scan("sample.rs", "/** /* */\nSummary one.\nSummary two.\nSummary three. */\nfn run() {}\n")))
        self.assertIn("C003", self.codes(self.scan("sample.rs", "let f = |x: u8,\n         y: u8| x + y;\n")))
        self.assertIn("C003", self.codes(self.scan("sample.rs", "fn run() { handler = |x| x; }\n")))
        self.assertIn("C003", self.codes(self.scan("sample.rs", "type H = fn(x: u8);\n")))
        self.assertEqual([], self.scan("sample.rs", "/// @param x - value.\n#[cfg_attr(\n    feature = \"x\",\n    inline\n)]\nfn f(x: u8) {}\n"))
        self.assertIn("C003", self.codes(self.scan("sample.py", "class S:\n    @staticmethod\n    def m(self, x):\n        \"\"\"@param x: value.\"\"\"\n        pass\n")))
        self.assertIn("C002", self.codes(self.scan("sample.py", "x = 1  # noqa: summary explains logic\n")))
        self.assertIn("C003", self.codes(self.scan("sample.sh", "case $x in\n  a) run() { echo \"$1\"; } ;;\nesac\n")))
        self.assertIn("C003", self.codes(self.scan("sample.go", "package p\nfunc \u00c9lan(x int) {}\n")))
        self.assertIn("C002", self.codes(self.scan("sample.go", "package p\n// @param x - Summary explains logic.\nvar y int\n")))
        self.assertIn("C003", self.codes(self.scan("sample.ts", "interface I {\n  (x: string): void;\n}\n")))
        self.assertIn("C003", self.codes(self.scan("sample.js", "function make() { return (x) => x; }\n")))

    def test_round_four_adversarial_cases(self):
        self.assertIn("C003", self.codes(self.scan("sample.rs", "fn run() { let s = S { handler: |x| x }; }\n")))
        self.assertIn("C003", self.codes(self.scan("sample.rs", "struct S(fn(x: u8));\n")))
        self.assertEqual([], self.scan("sample.rs", "/// @param cb - value.\nfn f(cb: Box<dyn Fn(u8)>) {}\n"))
        self.assertIn("C001", self.codes(self.scan("sample.rs", "#[doc = \"Summary one.\"]\n#[doc = \"Summary two.\"]\n#[doc = \"Summary three.\"]\nfn run() {}\n")))
        self.assertEqual([], self.scan("sample.rs", "#[doc = concat!(\"Summary.\")]\nfn run() {}\n"))
        self.assertIn("C001", self.codes(self.scan("sample.rs", "#[doc = concat!(\"one\\n\", \"two\\n\")]\nfn run() {}\n")))
        self.assertEqual([], self.scan("sample.rs", "/// @param _x - value.\nfn f(_x: u8) {}\n"))
        self.assertEqual([], self.scan("sample.js", "/** @param $x - value. */\nfunction f($x) {}\n"))
        self.assertEqual([], self.scan("sample.js", "/** @param {{a: {b: string}}} opts - value. */\nfunction f(opts) {}\n"))
        self.assertIn("C002", self.codes(self.scan("sample.rs", "// SPDX-License-Identifier: MIT AND Summary\nfn run() {}\n")))
        self.assertIn("C002", self.codes(self.scan("sample.rs", "// Copyright 2026 Summary Explains Logic Foundation\nfn run() {}\n")))

    def test_round_five_adversarial_cases(self):
        self.assertIn("C001", self.codes(self.scan("sample.rs", "/// Summary one.\n#[allow(dead_code)]\n/// Summary two.\n#[allow(dead_code)]\n/// @param x - value.\npub fn f(x: i32) {}\n")))
        self.assertIn("C002", self.codes(self.scan("sample.go", "// @returns summary explanation.\nvar x = (1)\n")))
        self.assertIn("C003", self.codes(self.scan("sample.js", "const hs = [(x) => x + 1];\n")))
        self.assertIn("C003", self.codes(self.scan("sample.js", "register((x) => x + 1);\n")))
        nested = "# @param $1 - value.\nrun() {\n  if true; then inner() { echo \"$2\"; }; fi\n  echo \"$1\"\n}\n"
        self.assertEqual(["inner missing @param $2"], [item.message for item in self.scan("sample.sh", nested)])
        self.assertIn("C002", self.codes(self.scan("sample.js", "// @param x - summary disguised.\nconst y = 1;\n")))

    def test_round_six_adversarial_cases(self):
        self.assertIn("C001", self.codes(self.scan("sample.rs", "/// Summary one.\n/// Summary two.\n\n/// @param x - value.\n/// @returns value.\npub fn f(x: i32) -> i32 { x }\n")))
        self.assertEqual([], self.scan("sample.rs", "/// @param x - value. @param y - inner.\npub fn f(x @ Some(y): Option<i32>) {}\n"))
        self.assertIn("C003", self.codes(self.scan("sample.js", "register(x => x + 1);\n")))
        self.assertIn("C003", self.codes(self.scan("sample.ts", "abstract class S {\n  abstract m(x: string): void;\n}\n")))
        self.assertIn("C002", self.codes(self.scan("sample.js", "/** Summary explains all logic here. */\nconst x = 1;\n")))
        self.assertIn("C002", self.codes(self.scan("sample.py", "\ufeff# Summary explains logic.\ndef f():\n    pass\n")))

    def test_round_seven_adversarial_cases(self):
        self.assertIn("C002", self.codes(self.scan("sample.js", "// @returns summary explanation.\nwhile (x) {}\n")))
        self.assertEqual([], self.scan("sample.js", "// @param x - value.\n// @returns computed value.\nconst f = (x) => x;\n"))
        self.assertEqual([], self.scan("sample.ts", "interface I {\n// @param x - value.\n// @returns computed value.\nm(x: number): number;\n}\n"))
        self.assertIn("C003", self.codes(self.scan("sample.sh", "# @param $1 - value.\nrun() { echo \"${1:-$2}\"; }\n")))
        self.assertIn("C003", self.codes(self.scan("sample.zsh", "function { echo $1; } arg\n")))

    def test_round_eight_adversarial_cases(self):
        self.assertIn("C002", self.codes(self.scan("sample.py", "# @param x: summary disguised.\nprint(x)\n")))
        self.assertIn("C002", self.codes(self.scan("sample.go", "package p\n//go:embed this summary explains logic\nvar s string\n")))
        self.assertEqual([], self.scan("sample.js", "// @param b - b. @param c - c.\nfunction f({a: b, c = 1}) { return b + c; }\n"))
        self.assertIn("C003", self.codes(self.scan("sample.rs", "pub macro m($x:expr) { $x }\n")))
        self.assertEqual([], self.scan("sample.go", "// SPDX-License-Identifier: LicenseRef-Proprietary\npackage p\nfunc F() {}\n"))

    def test_round_nine_adversarial_cases(self):
        self.assertIn("C003", self.codes(self.scan("sample.rs", "fn r#match(x: u8) {}\n")))
        self.assertEqual([], self.scan("sample.rs", "/// @param match - value.\nfn f(r#match: u8) {}\n"))
        self.assertIn("C003", self.codes(self.scan("sample.js", "class S {\n  for(x) {}\n}\n")))
        self.assertIn("C003", self.codes(self.scan("sample.rs", "macro_rules! m { ($x:expr) => { $x }; }\n")))
        self.assertEqual([], self.scan("sample.ts", "/** @param x - value. */\nfunction f(this: S, x: number) {}\n"))

    def test_suffix_and_special_name_coverage(self):
        for name in ("x.inc", "x.vue", "x.zig", "x.psm1", "x.bat", "x.svelte", "x.astro", "x.sql", "x.css", "x.html", "x.jsonc", "x.dart", "x.scala", "x.lua", "x.foobar", "Makefile", "Dockerfile", ".rs", "x.rs.md", "x.rs "):
            self.assertTrue(CHECKER.is_source(Path(name)), name)
        for name in ("x.json", "x.csv", "x.lock", "x.probes", "LICENSE", "x.mp4", "x.mov", "x.webm", "x.mp3", "x.wav", "x.ogg"):
            self.assertFalse(CHECKER.is_source(Path(name)), name)
        self.assertIn("C002", self.codes(self.scan("x.sql", "-- Summary explains logic.\nselect 1;\n")))
        self.assertIn("C002", self.codes(self.scan("x.bat", "REM Summary explains logic.\necho ok\n")))
        self.assertIn("C002", self.codes(self.scan("x.html", "<!-- Summary explains logic. -->\n<p>x</p>\n")))
        self.assertIn("C002", self.codes(self.scan("x.css", "/* Summary explains logic. */\na { color: red; }\n")))

    def test_documentation_qualification(self):
        for name in ("tests/fixtures/note.md", "vendor/note.md", "src/notes.txt", "CHANGELOG-foo", "src/evil.rs.md", "docs/generated.md", "LICENSE.txt", "src/guide.md"):
            self.assertFalse(CHECKER.is_documentation(Path(name)), name)
        for name in ("README.md", "CHANGELOG.md", "docs/guide.md", "crates/x/README.md", "CONTRIBUTING.md"):
            self.assertTrue(CHECKER.is_documentation(Path(name)), name)

    def test_diff_rename_mode_unicode_and_doc_credit(self):
        rename = "diff --git a/old.rs b/new.rs\nsimilarity index 100%\nrename from old.rs\nrename to new.rs\n"
        self.assertEqual({"new.rs": {1}}, CHECKER.parse_diff(rename))
        mode = "diff --git a/x.rs b/x.rs\nold mode 100644\nnew mode 100755\n"
        self.assertEqual({"x.rs": {1}}, CHECKER.parse_diff(mode))
        unicode = 'diff --git "a/src/caf\\303\\251.rs" "b/src/caf\\303\\251.rs"\n--- "a/src/caf\\303\\251.rs"\n+++ "b/src/caf\\303\\251.rs"\n@@ -0,0 +1 @@\n+fn run() {}\n'
        self.assertEqual({"src/café.rs": {1}}, CHECKER.parse_diff(unicode))
        changed, added, full, renamed = CHECKER.parse_diff_details("+++ b/docs/guide.md\n@@ -1 +1 @@\n-old\n")
        self.assertEqual({}, added)

    def test_nested_skipped_directory_is_scanned(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "src" / "vendor" / "evil.rs"
            path.parent.mkdir(parents=True)
            path.write_text("// Summary explains logic.\nfn run() {}\n")
            diff = root / "change.diff"
            diff.write_text("+++ b/src/vendor/evil.rs\n@@ -0,0 +1,2 @@\n+// Summary explains logic.\n+fn run() {}\n+++ b/docs/guide.md\n@@ -0,0 +1 @@\n+Documentation guide updated.\n")
            self.assertEqual(1, CHECKER.main(["--root", str(root), "--diff", str(diff)]))
            self.assertEqual(0, CHECKER.main(["--root", str(root), "--diff", str(diff), "--exclude", "src/vendor/*"]))

    def test_yaml_glob_not_block_comment(self):
        text = "run: checker --exclude 'dist/*' --exclude 'vendor/*'\n"
        self.assertEqual([], self.scan("workflow.yml", text))

    def test_header_spoof_and_rename_full_scan(self):
        diff = "+++ b/src/lib.rs\n@@ -0,0 +1,3 @@\n+const S: &str = \"\n+++ b/README.md\n+fn f(x: u8) {}\n"
        changed, added, full, renamed = CHECKER.parse_diff_details(diff)
        self.assertEqual({"src/lib.rs": {1, 2, 3}}, changed)
        rename = "diff --git a/evil.txt b/src/evil.rs\nsimilarity index 100%\nrename from evil.txt\nrename to src/evil.rs\n"
        self.assertIn("src/evil.rs", CHECKER.parse_diff_details(rename)[2])
        self.assertTrue(CHECKER.is_source(Path("x.rs\t")))
        self.assertTrue(CHECKER.is_source(Path("x.rsé")))
        self.assertFalse(CHECKER.is_documentation(Path("tests/README.md")))

    def test_unicode_suffix_fail_closed(self):
        self.assertTrue(CHECKER.is_source(Path("a.é")))
        self.assertEqual(".rs", CHECKER.canonical_suffix(Path("a.rsé")))
        self.assertIn("C002", self.codes(self.scan("a.rsé", "// Summary explains logic.\nfn run() {}\n")))

    def test_stem_spoof_uses_trailing_suffix(self):
        cases = {"go.rs": (".rs", "fn run(x: u8) {}\n"), "rs.go": (".go", "package p\nfunc Run(x int) {}\n"), "js.py": (".py", "def run(x):\n    pass\n"), "py.js": (".js", "function run(x) {}\n"), "c.go": (".go", "package p\nfunc Run(x int) {}\n"), "x.rs.md": (".rs", "fn run(x: u8) {}\n"), "a.rsé": (".rs", "fn run(x: u8) {}\n")}
        for name, (suffix, text) in cases.items():
            self.assertEqual(suffix, CHECKER.canonical_suffix(Path(name)), name)
            self.assertIn("C003", self.codes(self.scan(name, text)), name)

    def test_rename_source_to_excluded_root_full_scan(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target = root / "dist" / "evil.rs"
            target.parent.mkdir(parents=True)
            target.write_text("// Summary explains logic.\nfn run(x: u8) {}\n")
            diff = root / "change.diff"
            diff.write_text("diff --git a/src/evil.rs b/dist/evil.rs\nsimilarity index 100%\nrename from src/evil.rs\nrename to dist/evil.rs\n")
            self.assertEqual(1, CHECKER.main(["--root", str(root), "--diff", str(diff), "--exclude", "dist/*"]))
            diff.write_text("diff --git a/dist/old.rs b/dist/evil.rs\nsimilarity index 100%\nrename from dist/old.rs\nrename to dist/evil.rs\n")
            self.assertEqual(0, CHECKER.main(["--root", str(root), "--diff", str(diff), "--exclude", "dist/*", "--doc-impact-reason", "reviewer approved: fixture move only"]))

    def test_doc_rename_gives_no_credit_and_reason_path(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "src").mkdir()
            (root / "docs").mkdir()
            (root / "src" / "lib.rs").write_text("fn run() {}\n")
            (root / "docs" / "guide.md").write_text("Guide.\n")
            diff = root / "change.diff"
            diff.write_text("diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-fn old() {}\n+fn run() {}\ndiff --git a/old.md b/docs/guide.md\nsimilarity index 100%\nrename from old.md\nrename to docs/guide.md\n")
            self.assertEqual(1, CHECKER.main(["--root", str(root), "--diff", str(diff)]))
            self.assertEqual(0, CHECKER.main(["--root", str(root), "--diff", str(diff), "--doc-impact-reason", "reviewer approved: rename only, no behaviour change"]))

    def test_include_mod_symlink_targets(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "evil.rs").write_text("// Summary explains logic.\nfn f(x: u8) {}\n")
            (root / "lib.rs").write_text('include!("evil.rs");\n')
            self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}))
            (root / "lib.rs").write_text("mod evil;\n")
            self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}))
            link = root / "link.rs"
            link.symlink_to(root / "evil.rs")
            self.assertTrue(CHECKER.scan_file(link.resolve(), None, ".rs"))


if __name__ == "__main__":
    unittest.main()
