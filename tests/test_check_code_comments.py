"""@param argv: optional test runner arguments."""

import contextlib
import importlib.util
import io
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

    def test_rust_closure_binding_takes_a_plain_param_comment(self):
        """rustc warns about a doc comment above a `let`, so a plain one counts there and nowhere else."""
        head = "/// @param of: a number.\nfn f(of: u32) {\n"
        for binding in (
            "let read = move |line: &mut Vec<u8>| line.len();",
            "let mut read: Box<dyn Fn(u32) -> u32> = Box::new(|line: u32| line);",
            "let read =\n        |line: u32| line;",
        ):
            text = head + "    // @param line: buffer.\n    " + binding + "\n}\n"
            self.assertEqual([], self.scan("sample.rs", text), binding)
            wrong = text.replace("@param line:", "@param other:")
            self.assertEqual(["C003", "C004"], sorted(self.codes(self.scan("sample.rs", wrong))), binding)
            words = text.replace("@param line: buffer.", "Reads a line.")
            self.assertEqual(["C002", "C003"], sorted(self.codes(self.scan("sample.rs", words))), binding)
        for other in ("let read = of + 1;", "read(|line| line);", "fn read(line: u32) {}"):
            text = head + "    // @param line: buffer.\n    " + other + "\n}\n"
            self.assertIn("C002", self.codes(self.scan("sample.rs", text)), other)

    def test_rust_file_may_end_with_blank_lines(self):
        """The blank lines count as lines of the file, so the scan of its closures stays in step."""
        head = "/// @param of: a number.\nfn f(of: u32) {\n"
        binding = "    // @param line: buffer.\n    let read = |line: u32| line;\n}\n"
        for blank in ("", "\n", "\n\n\n"):
            self.assertEqual([], self.scan("sample.rs", head + binding + blank), repr(blank))

    def test_documented_tests_are_separate_blocks(self):
        text = "/// One.\n/// Two.\n#[test]\nfn first() {}\n\n/// Three.\n/// Four.\n#[test]\nfn second() {}\n"
        self.assertNotIn("C001", self.codes(self.scan("sample.rs", text, {8})))
        split = "/// One.\n#[test]\n/// Two.\n/// Three.\nfn run() {}\n"
        self.assertIn("C001", self.codes(self.scan("sample.rs", split)))
        blank = "/// One.\n#[test]\n\n/// Two.\n/// Three.\nfn run() {}\n"
        self.assertIn("C001", self.codes(self.scan("sample.rs", blank)))
        multiline = "/// One.\n#[cfg_attr(\n    test,\n    allow(dead_code)\n)]\n/// Two.\n/// Three.\nfn run() {}\n"
        self.assertIn("C001", self.codes(self.scan("sample.rs", multiline)))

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

    def test_site_source_classification(self):
        self.assertFalse(CHECKER.is_source(Path("page.mdx")))
        self.assertEqual([], self.scan("tokens.css", "a {\n\tcolor: var(--cgv-ink);\n}\n"))
        self.assertIn("C002", self.codes(self.scan("tokens.css", "/* Summary explains logic. */\na { color: red; }\n")))
        self.assertEqual([], self.scan("sample.mjs", "for (const x of y) {}\nfor (let i = 0; i < 3; i++) {}\nif (!x) {}\nwhile (x < 3) {}\n"))
        self.assertIn("C003", self.codes(self.scan("sample.js", "class S {\n  if(x) {}\n}\n")))
        self.assertEqual([], self.scan("sample.mjs", "function f() { return (Math.max(1, 2)); }\n"))
        self.assertIn("C003", self.codes(self.scan("sample.mjs", "function make() { return (x) => x; }\n")))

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
        for name in ("x.json", "x.csv", "x.lock", "x.probes", "LICENSE", "x.mp4", "x.webm", "x.mov", "x.m4v", "x.mp3", "x.wav"):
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

    def test_an_added_file_is_read_once(self):
        """The `mod` line of an added file leads to its module, which the diff may name too."""
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            files = {"lib.rs": "mod part;\n", "part.rs": "fn first(value: u8) {}\n"}
            text = ""
            for name, body in files.items():
                (root / name).write_text(body)
                lines = "".join("+" + line + "\n" for line in body.splitlines())
                text += f"diff --git a/{name} b/{name}\nnew file mode 100644\n--- /dev/null\n+++ b/{name}\n@@ -0,0 +1,{body.count(chr(10))} @@\n{lines}"
            diff = root / "change.diff"
            diff.write_text(text)
            said = io.StringIO()
            with contextlib.redirect_stdout(said):
                CHECKER.main(["--root", str(root), "--diff", str(diff), "--doc-impact-reason", "reviewer approved: a test"])
            self.assertEqual(1, said.getvalue().count("missing @param value"), said.getvalue())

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

    def test_inline_rust_closure_is_not_a_stored_function(self):
        text = "/// @param values: input values.\nfn run(values: &[u8]) -> usize { values.iter().filter(|value| **value > 0).count() }\n"
        self.assertEqual([], self.scan("lib.rs", text))
        stored = "let pick = |value: u8| value + 1;\n"
        self.assertIn("C003", self.codes(self.scan("lib.rs", stored)))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "resolver").mkdir()
            (root / "resolver.rs").write_text("mod sync;\n/// @param value: input value.\nfn run(value: u8) {}\n")
            (root / "resolver" / "sync.rs").write_text("// Summary explains logic.\nfn legacy(value: u8) {}\n")
            self.assertEqual([], CHECKER.scan_included(root / "resolver.rs", {(root / "resolver.rs").resolve()}, {2, 3}))
            self.assertTrue(CHECKER.scan_included(root / "resolver.rs", {(root / "resolver.rs").resolve()}, {1}))

    def test_stored_closure_contexts_and_split_mod_declaration(self):
        for text in (
            "let pair = (|value: u8| value, 1);\n",
            "let xs = vec![|value: u8| value];\n",
            "let xs = Some(|value: u8| value);\n",
            "fn run() { handlers.insert(1, |value: u8| value); }\n",
            "fn run() { match x { _ => |value: u8| value } }\n",
            "fn run() { handlers.push(|value: u8| value); }\n",
            "let handlers = [|value: u8| value, |value: u8| value + 1];\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        self.assertEqual([], self.scan("lib.rs", "type F = fn(u8) -> u8;\n"))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "resolver").mkdir()
            (root / "resolver.rs").write_text("mod\n    sync;\n")
            (root / "resolver" / "sync.rs").write_text("// Summary explains logic.\nfn legacy(value: u8) {}\n")
            self.assertTrue(CHECKER.scan_included(root / "resolver.rs", {(root / "resolver.rs").resolve()}, {1}))

    def test_rust_closure_and_include_review_regressions(self):
        inline = (
            "/// @param values: input values.\nfn run(values: &[u8]) { values.iter().filter(\n |value| *value > 0\n).count(); }\n",
            "fn run() { let y = (|value: u8| value)(1); }\n",
            "/// @param values: input values.\nfn run(values: &[u8]) { let n =\n values.iter().filter(|value| *value > 0).count(); }\n",
        )
        for text in inline:
            self.assertEqual([], self.scan("lib.rs", text), text)
        stored = (
            "fn make() -> [fn(u8) -> u8; 2] { return [|value| value, |other| other]; }\n",
            "fn make() -> fn(u8) -> u8 { return (|value| value); }\n",
            "fn run() { let mut handlers = [|value: u8| value]; handlers = [|other: u8| other]; }\n",
            "struct S { handlers: [fn(u8) -> u8; 1] }\nfn run() { let s = S { handlers: [|value: u8| value] }; }\n",
            "fn run() { let xs = vec![|value: u8| value, |other: u8| other]; }\n",
            "fn run() { let (f, g) = (|value: u8| value, |other: u8| other); }\n",
            "fn make() -> impl Fn(u8) -> u8 { |value| value }\n",
            "fn run() { let f = { |value: u8| value }; }\n",
            "fn run(c: bool) { let f = if c { |value: u8| value } else { |other: u8| other }; }\n",
            "fn run(x: u8) { let f = match x { _ => { |value: u8| value } }; }\n",
            "fn run() { let f = Box::pin(|value: u8| value); }\n",
            "fn run() { let f = Rc::from(|value: u8| value); }\n",
            "fn run() { let mut m = std::collections::HashMap::new(); m.entry(1).or_insert(|value: u8| value); }\n",
            "fn run() { let mut q = std::collections::VecDeque::new(); q.push_back(|value: u8| value); }\n",
            "fn run() { let mut xs = Vec::new(); xs.extend([|value: u8| value]); }\n",
        )
        for text in stored:
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        for text in (
            "type F = fn(std::collections::HashMap<String, u8>) -> u8;\n",
            "pub(crate) type F = fn(String) -> u8;\n",
            "type F = fn(_: u8) -> u8;\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)
        named = self.scan("lib.rs", "type F = fn(value: u8) -> u8;\n")
        self.assertEqual(1, len([item for item in named if item.code == "C003"]))
        for text in (
            "type F =\n fn(value: u8) -> u8;\n",
            "enum E { F(fn(value: u8)) }\n",
            "fn make() -> Vec<fn(value: u8)> { Vec::new() }\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        documented = (
            "fn run() {\n /// @param value: input value.\n let handlers = [\n  |value: u8| value,\n ];\n}\n",
            "fn run() { let handlers = [/* @param value: input value. */ |value: u8| value]; }\n",
        )
        for text in documented:
            self.assertEqual([], self.scan("lib.rs", text), text)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            legacy = "// Summary explains logic.\nfn legacy(value: u8) {}\n"
            clean = "/// @param value: input value.\nfn clean(value: u8) {}\n"
            (root / "a.rs").write_text(clean)
            (root / "b.rs").write_text(legacy)
            (root / "lib.rs").write_text("mod a;\nmod b;\n")
            self.assertEqual([], CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}))
            self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {2}))
            (root / "legacy.rs").write_text(legacy)
            for text, changed in (
                ('#[path = "legacy.rs"]\nmod x;\n', {1}),
                ('#[cfg(feature = "x")]\nmod b;\n', {1}),
                ('include!(\n "legacy.rs"\n);\n', {2}),
                ("mod\n b;\n", {2}),
            ):
                (root / "lib.rs").write_text(text)
                self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, changed), text)
            for text in ("// mod b;\nfn run() {}\n", 'fn run() { let s = "mod b;"; }\n'):
                (root / "lib.rs").write_text(text)
                self.assertEqual([], CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}), text)


    def test_rust_closure_identity_and_include_siblings(self):
        stored = (
            "/// @param value: input value.\nfn run(value: u8) { let mut handlers = Vec::new(); handlers.push(|value: u8| value); }\n",
            "/// @param value: input value.\nfn run(value: fn(value: u8)) {}\n",
            "fn run() { let mut handlers = Vec::new(); handlers.push(|\n value: u8\n| value); }\n",
            "let f = |\n a: u8,\n b: u8,\n c: u8,\n d: u8,\n e: u8,\n f: u8,\n g: u8\n | a;\n",
            "fn run() { let f = Cell::new(|value: u8| value); }\n",
            "fn run() { let f = Mutex::new(|value: u8| value); }\n",
            "fn run() { let f = loop { break |value: u8| value; }; }\n",
            "fn run() { let mut xs = Vec::new(); xs.extend(std::iter::once(|value: u8| value)); }\n",
            "fn run() { let mut m = std::collections::HashMap::new(); m.entry(1).or_insert_with(|| |value: u8| value); }\n",
            "fn run() { cell.set(|value: u8| value); tx.send(|value: u8| value); }\n",
        )
        for text in stored:
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        long_params = "fn run() { let mut h = Vec::new(); h.push(|" + ", ".join(f"p{i}: u8" for i in range(30)) + "| p0); }\n"
        self.assertIn("C003", self.codes(self.scan("lib.rs", long_params)))
        documented = (
            "fn run() {\n /// @param value: input value. @param other: other value.\n let handlers = [\n  |value: u8| value,\n  |other: u8| other,\n ];\n}\n",
            "/// @param a: first value. @param b: second value.\nstruct S {\n f: fn(a: u8),\n g: fn(b: u8),\n}\n",
        )
        for text in documented:
            self.assertEqual([], self.scan("lib.rs", text), text)
        inline = (
            "fn register(f: fn(u8) -> u8) {}\nfn run(c: bool) { register(if c { |value: u8| value } else { |other: u8| other }); }\n",
            "fn register(f: fn(u8) -> u8) {}\nfn run(x: u8) { register(match x { _ => |value: u8| value }); }\n",
            "fn run() { let y = (|value: u8| value).call((1,)); }\n",
        )
        for text in inline:
            self.assertNotIn("closure missing", " ".join(item.message for item in self.scan("lib.rs", text)), text)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            legacy = "// Summary explains logic.\nfn legacy(value: u8) {}\n"
            clean = "/// @param value: input value.\nfn clean(value: u8) {}\n"
            (root / "a.rs").write_text(clean)
            (root / "legacy.rs").write_text(legacy)
            (root / "lib.rs").write_text('#[cfg_attr(feature = "a", path = "a.rs")]\n#[cfg_attr(feature = "b", path = "legacy.rs")]\nmod x;\n')
            self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {2}))
            (root / "lib.rs").write_text('#[cfg(feature = "x")]\ninclude!("legacy.rs");\n')
            self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}))
            (root / "outer").mkdir()
            (root / "outer" / "inner.rs").write_text(legacy)
            (root / "lib.rs").write_text('#[cfg(feature = "x")]\nmod outer { mod inner; }\n')
            self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}))
            (root / "fake.rs").write_text(clean)
            (root / "lib.rs").write_text('include!(/* "fake.rs" */ "legacy.rs");\n')
            self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}))
            (root / "foo").mkdir()
            (root / "foo.rs").write_text("mod bar;\n")
            (root / "bar.rs").write_text(clean)
            (root / "foo" / "bar.rs").write_text(legacy)
            self.assertTrue(CHECKER.scan_included(root / "foo.rs", {(root / "foo.rs").resolve()}, {1}))
            (root / "inner.rs").write_text(clean)
            (root / "lib.rs").write_text('mod outer { #[path = "inner.rs"] mod inner; }\n')
            self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}))
            (root / "dir").mkdir()
            (root / "dir" / "inner.rs").write_text(legacy)
            (root / "outer" / "inner.rs").write_text(clean)
            (root / "lib.rs").write_text('#[path = "dir"] mod outer { mod inner; }\n')
            self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}))
            (root / "lib.rs").write_text('#[path = "/tmp/nope-legacy.rs"] mod x;\n')
            self.assertEqual([], CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}))


    def test_rust_closure_doc_and_context_sibling_regressions(self):
        for text in (
            "/// @param value: input value.\ntype F = fn(value: u8); struct S { f: fn(value: u8) }\n",
            "/// @param value: input value.\ntype F = fn(value: u8); enum E { G(fn(value: u8)) }\n",
            "fn run() { let a = /* @param value: input value. */ |value: u8| value; let b = |value: u8| value; }\n",
            "struct S { f: /* @param value: input value. */ fn(value: u8) } struct T { g: fn(value: u8) }\n",
            "fn run() { let h = [/* @param value: input value. @param bogus: wrong value. */ |value: u8| value]; let g = |bogus: u8| bogus; }\n",
            "let f = |value: [u8; 3]| value;\n",
            "let f = |value: &'static str| value;\n",
            "let f = |value: Box<dyn Fn(u8) + Send>| value;\n",
            "let f = |value @ Some(inner): Option<u8>| value;\n",
            "let f = |value: fn(u8) -> u8| value;\n",
            "let f = |value: !| value;\n",
            "/// @param bogus: wrong value.\nlet f = |value: [u8; 3]| value;\n",
            "fn run() { let f = 'outer: loop { break 'outer (|value: u8| value); }; }\n",
            "fn run() { tx.try_send(|value: u8| value); }\n",
            "fn run() { let f = match x { _ => { |value: u8| value } }; }\n",
            "fn run() { let f = if let Some(_) = x { |value: u8| value } else { |other: u8| other }; }\n",
            "fn run() { let f = unsafe { |value: u8| value }; }\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        long_params = "let f = |" + ", ".join(f"p{i}: [u8; 3]" for i in range(900)) + "| p0;\n"
        self.assertGreater(len(long_params), 10000)
        self.assertIn("C003", self.codes(self.scan("lib.rs", long_params)))
        inline = (
            "fn run() { register(match x { _ => { |value: u8| value } }); }\n",
            "fn run() { register(if let Some(_) = x { |value: u8| value } else { |other: u8| other }); }\n",
            "fn run() { register(unsafe { |value: u8| value }); }\n",
            "fn run() { register({ |value: u8| value }); }\n",
        )
        for text in inline:
            self.assertNotIn("closure missing", " ".join(item.message for item in self.scan("lib.rs", text)), text)
        documented = (
            "fn run() {\n /// @param value: input value. @param other: other value.\n let handlers = [\n  |value: u8| {\n   let x = value;\n   x\n  },\n  |other: u8| other,\n ];\n}\n",
            "fn run() { let handlers = [/* @param value: input value. @param other: other value. */ |value: u8| { let x = value; x }, |other: u8| other]; }\n",
            "/// @param callback: callback value. @param value: input value.\nfn run(callback: fn(value: u8)) {}\n",
        )
        for text in documented:
            self.assertEqual([], self.scan("lib.rs", text), text)
        long_function = "fn run(value: u8) {\n" + " let x = value;\n" * 600 + "}\n"
        self.assertIn("C003", self.codes(self.scan("lib.rs", long_function, {602})))
        escaped = 'fn run() { let s = "first\nstill \\" string // Summary\nfn fake(x: u8) {}\n"; }\n'
        self.assertEqual([], self.scan("lib.rs", escaped))
        escaped_end = 'fn run() { let s = "first \\"\nstill // Summary\n"; }\n'
        self.assertEqual([], self.scan("lib.rs", escaped_end))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            legacy = "// Summary explains logic.\nfn legacy(value: u8) {}\n"
            clean = "/// @param value: input value.\nfn clean(value: u8) {}\n"
            (root / "legacy.rs").write_text(legacy)
            (root / "lib.rs").write_text('#[cfg(feature = "x")]\nmod outer { include!("legacy.rs"); }\n')
            self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}))
            (root / "dir").mkdir()
            (root / "foo").mkdir()
            (root / "foo" / "dir").mkdir()
            (root / "dir" / "inner.rs").write_text(legacy)
            (root / "foo" / "dir" / "inner.rs").write_text(clean)
            (root / "foo.rs").write_text('#[path = "dir"]\nmod outer { mod inner; }\n')
            self.assertTrue(CHECKER.scan_included(root / "foo.rs", {(root / "foo.rs").resolve()}, {1}))

    def test_rust_declaration_doc_and_context_sibling_regressions(self):
        for text in (
            "/// @param value: input value.\nfn a(value: u8) {} fn b(value: u8) {}\n",
            "/// @param value: input value.\ntype F = fn(value: u8); type G = fn(value: u8);\n",
            "fn run<\n T,\n>(value: T) {}\n",
            "fn run(value: [u8; 1 << 3], other: u8) {}\n",
            "let f = |value: [u8; { 1 << 3 }], other: u8| value;\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        long_split = "fn run<\n T,\n>(value: T) {\n" + " let x = value;\n" * 600 + "}\n"
        self.assertIn("C003", self.codes(self.scan("lib.rs", long_split, {604})))
        inline = (
            "fn run() { register::<u8>(|value: u8| value); }\n",
            "fn run() { xs.iter().map::<u8>(|value| value); }\n",
            "fn run() { register(if c { |value: u8| value } else if let Some(_) = x { |other: u8| other } else { |third: u8| third }); }\n",
        )
        for text in inline:
            self.assertNotIn("closure missing", " ".join(item.message for item in self.scan("lib.rs", text)), text)
        self.assertIn("C003", self.codes(self.scan("lib.rs", "fn run() { tx.try_send::<fn(u8)>(|value: u8| value); }\n")))
        documented = (
            "/// @param value: input value. @param other: other value.\nlet f = |(Some(value), other): (Option<u8>, u8)| other;\n",
            "/// @param value: input value.\nlet f = |(Some(value) | None): Option<u8>| value;\n",
            "/// @param value: input value.\nlet f = |S { x: Some(value) }: S| value;\n",
            "fn run() {\n /// @param value: input value. @param other: other value.\n let h = [/* @param value: input value. */ |value: u8| value, |other: u8| other];\n}\n",
        )
        for text in documented:
            self.assertEqual([], self.scan("lib.rs", text), text)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            legacy = "// Summary explains logic.\nfn legacy(value: u8) {}\n"
            clean = "/// @param value: input value.\nfn clean(value: u8) {}\n"
            (root / "da").mkdir()
            (root / "db").mkdir()
            (root / "da" / "inner.rs").write_text(clean)
            (root / "db" / "inner.rs").write_text(legacy)
            (root / "lib.rs").write_text('#[cfg_attr(feature = "a", path = "da")]\n#[cfg_attr(feature = "b", path = "db")]\nmod outer { mod inner; }\n')
            self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {2}))
            (root / "legacy.rs").write_text(legacy)
            for text in (
                '#[cfg(feature = "x")]\nfn run() { include!("legacy.rs"); }\n',
                '#[cfg(feature = "x")]\nimpl S { fn run(&self) { include!("legacy.rs"); } }\n',
            ):
                (root / "lib.rs").write_text(text)
                self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}), text)

    def test_rust_turbofish_construction_and_ancestor_item_regressions(self):
        for text in (
            "fn run() { let f = Box::<dyn Fn(u8)>::new(|value: u8| value); }\n",
            "fn run() { let f = Rc::<dyn Fn(u8)>::new(|value: u8| value); }\n",
            "fn run() { let f = Arc::<dyn Fn(u8)>::from(|value: u8| value); }\n",
            "fn run() { let f = Cell::<fn(u8)>::new(|value: u8| value); }\n",
            "fn run() { let f = Mutex::<fn(u8)>::new(|value: u8| value); }\n",
            "fn run() { let f = Box::<dyn Fn(u8)>::pin(|value: u8| value); }\n",
            "fn run() { let f = std::boxed::Box::<dyn Fn(u8)>::new(|value: u8| value); }\n",
            "fn run() { let f = <Box<dyn Fn(u8)>>::new(|value: u8| value); }\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "legacy.rs").write_text("// Summary explains logic.\nfn legacy(value: u8) {}\n")
            for text in (
                '#[cfg(feature = "x")]\nasync fn run() { include!("legacy.rs"); }\n',
                '#[cfg(feature = "x")]\npub unsafe async fn run() { include!("legacy.rs"); }\n',
                '#[cfg(feature = "x")]\nunsafe impl S { fn run(&self) { include!("legacy.rs"); } }\n',
                '#[cfg(feature = "x")]\nfn run<T, U>() { include!("legacy.rs"); }\n',
                '#[cfg(feature = "x")]\nfn run<T>() where T: Clone, U: Send { include!("legacy.rs"); }\n',
                '#[cfg(feature = "x")]\nconst F: u8 = { include!("legacy.rs"); 1 };\n',
            ):
                (root / "lib.rs").write_text(text)
                self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}), text)

    def test_rust_array_type_and_sibling_item_regressions(self):
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: input value.\nfn run(value: u8) -> [u8; 2] { let f = |value: u8| value; [value, value] }\n")))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "legacy.rs").write_text("// Summary explains logic.\nfn legacy(value: u8) {}\n")
            for text in (
                '#[cfg(feature = "x")]\nconst F: [u8; 2] = { include!("legacy.rs"); [1, 2] };\n',
                '#[cfg(feature = "x")]\nfn run() -> [u8; 2] { include!("legacy.rs"); [1, 2] }\n',
                '#[cfg(feature = "x")]\nimpl S<[u8; 2]> { fn run(&self) { include!("legacy.rs"); } }\n',
            ):
                (root / "lib.rs").write_text(text)
                self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}), text)
            (root / "lib.rs").write_text('fn other() {\n let x = 1;\n}\nfn run() { include!("legacy.rs"); }\n')
            self.assertEqual([], CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1, 2}))

    def test_rust_nested_array_doc_and_ancestor_item_regressions(self):
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: input value.\nfn run(value: u8) -> [[u8; 2]; 3] { let f = |value: u8| value; [[value, value]; 3] }\n")))
        self.assertIn("C003", self.codes(self.scan("lib.rs", "fn run() {\n/// @param value: input value.\nfn other(value: u8) {}\nlet f = |value: u8| value;\n}\n")))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "legacy.rs").write_text("// Summary explains logic.\nfn legacy(value: u8) {}\n")
            for text in (
                '#[cfg(feature = "x")]\nconst F: [[u8; 2]; 3] = { include!("legacy.rs"); [[1, 2]; 3] };\n',
                '#[cfg(feature = "x")]\nconst F: [u8; 2] = [{ include!("legacy.rs"); 1 }, 2];\n',
                '#[cfg(feature = "x")]\nfn run<const N: usize = { 2 }>() { include!("legacy.rs"); }\n',
                '#[cfg(feature = "x")]\nstruct S { include!("legacy.rs") }\n',
                '#[cfg(feature = "x")]\nenum E { include!("legacy.rs") }\n',
                '#[cfg(feature = "x")]\nextern "C" { include!("legacy.rs"); }\n',
            ):
                (root / "lib.rs").write_text(text)
                self.assertTrue(CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}), text)
            (root / "lib.rs").write_text('const F: [[u8; 2]; 3] = [[1, 2]; 3];\nfn run() { include!("legacy.rs"); }\n')
            self.assertEqual([], CHECKER.scan_included(root / "lib.rs", {(root / "lib.rs").resolve()}, {1}))

    def test_rust_completed_item_doc_does_not_leak_into_container(self):
        for text in (
            "/// @param value: input value.\nfn other(value: u8) {}\nlet fs = [|value: u8| value];\n",
            "fn run() {\n/// @param value: input value.\nstruct S { x: u8 }\nlet f = match 1 { _ => |value: u8| value };\n}\n",
            "/// @param value: input value.\nstruct S { a: fn(value: u8) }\nstruct T { b: fn(value: u8) }\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)

    def test_rust_doc_credit_statement_prefix_braces(self):
        for text in (
            "/// @param value: input value. @param other: other value.\nlet f = if true { |value: u8| value } else { |other: u8| other };\n",
            "/// @param value: input value.\nlet f = match { 1 } { _ => |value: u8| value };\n",
            "/// @param value: input value.\nstruct S<const N: usize = { 2 }> { f: fn(value: u8) }\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_does_not_leak_into_following_bare_block(self):
        for text in (
            "fn run() {\n/// @param value: input value.\nstruct S { x: u8 }\n{ let fs = [|value: u8| value]; }\n}\n",
            "fn run() {\n/// @param value: input value.\nif true {}\n{ let fs = [|value: u8| value]; }\n}\n",
            "fn run() {\n/// @param value: input value.\nmatch 1 { _ => {} }\n{ let fs = [|value: u8| value]; }\n}\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)

    def test_rust_doc_continuation_escape_and_nested_match_regressions(self):
        for text in (
            "fn run() {\n/// @param value: input value.\nlet x: Vec<u8> = { Vec::new() }, [|value: u8| value];\n}\n",
            "fn run() {\n/// @param value: input value.\nstruct S<const N: usize = { 2 }> [|value: u8| value];\n}\n",
            "fn run() {\n/// @param value: input value.\nif true {} else let fs = [|value: u8| value];\n}\n",
            "fn run() {\n/// @param value: v. @param other: o.\nlet f = |other: u8| { other } { let fs = [|value: u8| value]; }\n}\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        self.assertEqual([], self.scan("lib.rs", "fn run() {\n/// @param value: input value.\nif match 1 { _ => true } { let fs = [|value: u8| value]; }\n}\n"))

    def test_rust_doc_continuation_top_level_escapes(self):
        for text in (
            "fn run() {\n/// @param value: input value. @param other: other value.\nlet f = |other: u8| { other }, [|value: u8| value];\n}\n",
            "fn run() {\n/// @param value: input value.\nlet x = match 1 { _ => 1 } { let fs = [|value: u8| value]; }\n}\n",
            "/// @param value: input value.\nconst F: Vec<u8> = { Vec::new() }, let fs = [|value: u8| value];\n",
            "/// @param value: input value.\nstruct S<const N: usize = { 2 }, let fs = [|value: u8| value]> {}\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)

    def test_rust_doc_completed_container_and_nested_match_regressions(self):
        self.assertIn("C003", self.codes(self.scan("lib.rs", "fn run() {\n/// @param value: input value. @param other: other value.\nlet f = [|other: u8| { other }], [|value: u8| value];\n}\n")))
        self.assertEqual([], self.scan("lib.rs", "fn run() {\n/// @param value: input value.\nif match match 1 { _ => true } { _ => true } { let fs = [|value: u8| value]; }\n}\n"))
        self.assertEqual([], self.scan("lib.rs", "/// @param value: input value.\ntype F<const N: usize = { 2 }> = fn(value: u8);\n"))

    def test_rust_doc_generic_delimiter_compound_and_same_line_regressions(self):
        for text in (
            "/// @param value: v.\ntype F<T = [u8; 2], let fs = [|value: u8| value]> = u8;\n",
            "fn run() {\n/// @param value: v.\nif true {} else if true {} { let fs = [|value: u8| value]; }\n}\n",
            "/// @param value: v.\ntype F<T = (u8, u8)> = u8; type G = fn(value: u8);\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        self.assertEqual([], self.scan("lib.rs", "fn run() {\n/// @param value: v.\nif match 1 { _ => true } && match 2 { _ => true } { let fs = [|value: u8| value]; }\n}\n"))

    def test_rust_doc_generic_let_compound_and_let_body_regressions(self):
        for text in (
            "/// @param value: v.\ntype F<T = Vec<u8>, let fs = [|value: u8| value]> = u8;\n",
            "fn run() {\n/// @param value: v.\nif match 1 { _ => true } && x {} { let fs = [|value: u8| value]; }\n}\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        for text in (
            "fn run() {\n/// @param value: v.\nif true {} else if let Some(_) = x { let fs = [|value: u8| value]; }\n}\n",
            "fn run() {\n/// @param value: v.\nif (match 1 { _ => true }) && (match 2 { _ => true }) { let fs = [|value: u8| value]; }\n}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_compound_operator_and_generic_guard_regressions(self):
        for text in (
            "fn run() {\n/// @param value: v.\nif match 1 { _ => true } == true {} { let fs = [|value: u8| value]; }\n}\n",
            "/// @param value: v.\nunsafe impl<T = Vec<u8>, let fs = [|value: u8| value]> Send for S<T> {}\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        for text in (
            "fn run() {\n/// @param value: v.\nif match 1 { _ => 1 } > 0 { let fs = [|value: u8| value]; }\n}\n",
            "/// @param value: v.\ntype F<T = Vec<u8>, U = [u8; 2]> = fn(value: u8);\n",
            "/// @param value: v.\ntype F<T = Vec<u8>> = [fn(value: u8); 2];\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_operator_typed_binding_and_generic_guard_regressions(self):
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: v.\ntype F<T = Vec<u8>, let x = fn(value: u8)> = u8;\n")))
        for text in (
            "fn run() {\n/// @param value: v.\nif match 1 { _ => 1 } + 1 > 0 { let fs = [|value: u8| value]; }\n}\n",
            "/// @param value: v.\nlet f: fn(u8) = |value: u8| value;\n",
            "/// @param value: v.\npub(crate) type F<T = [u8; 2]> = fn(value: u8);\n",
            "/// @param value: v.\nstruct S<T = Box<dyn Fn(u8)>> { f: fn(value: u8) }\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_generic_comma_and_block_operand_regressions(self):
        for text in (
            "/// @param value: v.\nlet f: Result<fn(u8), ()> = Ok(|value: u8| value);\n",
            "fn run() {\n/// @param value: v.\nif match 1 { _ => true } == { true } { let fs = [|value: u8| value]; }\n}\n",
            "fn run() {\n/// @param value: v.\nif { true } == match 1 { _ => true } { let fs = [|value: u8| value]; }\n}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_delimiter_comma_fn_and_reverse_block_regressions(self):
        for text in (
            "/// @param value: v.\nlet f: Pair<[u8; 1], fn(value: u8)> = todo!();\n",
            "fn run() {\n/// @param value: v.\nif { 0 } > match 1 { _ => 1 } { let fs = [|value: u8| value]; }\n}\n",
            "fn run() {\n/// @param value: v.\nif { 0 } <= match 1 { _ => 1 } { let fs = [|value: u8| value]; }\n}\n",
            "fn run() {\n/// @param value: v.\nif match 1 { _ => true } == unsafe { true } { let fs = [|value: u8| value]; }\n}\n",
            "fn run() {\n/// @param value: v.\nif { true } == x { let fs = [|value: u8| value]; }\n}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_nested_generic_prefix_and_unsafe_block_regressions(self):
        self.assertIn("C003", self.codes(self.scan("lib.rs", "fn run() {\n/// @param value: v.\nif true {} == { let fs = [|value: u8| value]; }\n}\n")))
        for text in (
            "/// @param value: v.\nlet f: Pair<[u8; 1], Option<fn(value: u8)>> = todo!();\n",
            "/// @param value: v.\nlet f: Pair<[u8; 1], unsafe fn(value: u8)> = todo!();\n",
            "fn run() {\n/// @param value: v.\nif unsafe { true } { let fs = [|value: u8| value]; }\n}\n",
            "fn run() {\n/// @param value: v.\nif !{ true } { let fs = [|value: u8| value]; }\n}\n",
            "fn run() {\n/// @param value: v.\nif let Some(x) = unsafe { Some(1) } { let fs = [|value: u8| value]; }\n}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_compound_prefix_nested_delimiter_and_operand_regressions(self):
        for text in (
            "/// @param value: v.\nlet f: Pair<[u8; 1], unsafe extern \"C\" fn(value: u8)> = todo!();\n",
            "/// @param value: v.\nlet f: Pair<Vec<[u8; 1]>, Option<fn(value: u8)>> = todo!();\n",
            "fn run() {\n/// @param value: v.\nif unsafe { true } && !{ false } { let fs = [|value: u8| value]; }\n}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_mut_ref_tuple_nested_and_unary_operand_regressions(self):
        for text in (
            "/// @param value: v.\ntype F = Pair<[u8; 1], (u8, fn(value: u8))>;\n",
            "/// @param value: v.\ntype F = Pair<[u8; 1], &mut unsafe fn(value: u8)>;\n",
            "/// @param value: v.\ntype F = Triple<[u8; 1], Vec<[u8; 2]>, unsafe extern \"C\" fn(value: u8)>;\n",
            "fn run() {\n/// @param value: v.\nlet f: Result<Pair<[u8; 1], fn(u8)>, ()> = Pair(todo!(), |value: u8| value);\n}\n",
            "fn run() {\n/// @param value: v.\nif unsafe { true } && !loop { break false } { let fs = [|value: u8| value]; }\n}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_declared_generics_ref_slice_and_generic_escape_regressions(self):
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: v.\nlet f: Pair<[u8; 1], (u8, let fs = [|value: u8| value])> = todo!();\n")))
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: v.\ntype F<T = [u8; 1], const N: usize = [|value: u8| value]> = u8;\n")))
        for text in (
            "/// @param value: v.\ntype F<T> = Pair<[u8; 1], fn(value: u8)>;\n",
            "/// @param value: v.\ntype F<'a> = Pair<[u8; 1], &'a mut unsafe extern \"C\" fn(value: u8)>;\n",
            "/// @param value: v.\ntype F = Pair<[u8; 1], &mut [fn(value: u8)]>;\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_triple_nested_array_and_generic_assignment_escape_regressions(self):
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: v.\ntype F<U = (|value: u8| value)> = u8;\n")))
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: v.\ntype F<U = Some(|value: u8| value)> = u8;\n")))
        self.assertEqual([], self.scan("lib.rs", "/// @param value: v.\ntype F<T> = Triple<Vec<[u8; 1]>, [u8; 2], &mut [fn(value: u8)]>;\n"))

    def test_rust_doc_ref_generic_after_array_and_move_closure_escape_regressions(self):
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: v.\ntype F<U = move |value: u8| value> = u8;\n")))
        self.assertEqual([], self.scan("lib.rs", "/// @param value: v.\ntype F = Pair<[u8; 1], &Option<fn(value: u8)>>;\n"))
        self.assertEqual([], self.scan("lib.rs", "/// @param value: v.\ntype F = Pair<[u8; 1], &mut (u8, fn(value: u8))>;\n"))

    def test_rust_doc_nested_ref_generic_attribute_and_const_escape_regressions(self):
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: v.\n#[allow(dead_code)]\ntype F<U = move |value: u8| value> = u8;\n")))
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: v.\nconst F: Pair<U = async move |value: u8| value> = todo!();\n")))
        for text in (
            "/// @param value: v.\ntype F = Pair<Vec<[u8; 1]>, &Option<fn(value: u8)>>;\n",
            "/// @param value: v.\ntype F = Pair<[u8; 1], &::std::option::Option<fn(value: u8)>>;\n",
            "/// @param value: v.\ntype F = Pair<[u8; 1], r#async<fn(value: u8)>>;\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_a_rust_raw_string_that_ends_in_a_backslash_is_whole(self):
        """A backslash escapes nothing in a raw string, so what follows it is code, and the strings after it are strings."""
        for literal in ('r"\\"', 'br"\\"', 'cr"\\"', 'r"a\\"', 'r#"\\"#'):
            with self.subTest(literal=literal):
                text = f'/// Rows.\nfn f() {{\n    let a = {literal};\n    let b = ("x/*y", 1);\n    let c = "*/ // z";\n}}\n'
                self.assertEqual([], self.codes(self.scan("lib.rs", text)))
                self.assertIn("C002", self.codes(self.scan("lib.rs", text.replace("let c", "// Said.\n    let c"))))

    def test_rust_doc_raw_let_and_qualified_assoc_regressions(self):
        for text in (
            "/// @param value: v.\ntype F = Pair<[u8; 1], r#let<fn(value: u8)>>;\n",
            "/// @param value: v.\ntype F = Pair<[u8; 1], <T as Trait>::Assoc<fn(value: u8)>>;\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_ref_qualified_self_generic_and_assoc_binding_regressions(self):
        for text in (
            "/// @param value: v.\ntype F = Pair<[u8; 1], &<T as Trait>::Assoc<fn(value: u8)>>;\n",
            "/// @param value: v.\ntype F = <Vec<[u8; 1]> as Trait>::Assoc<fn(value: u8)>;\n",
            "/// @param value: v.\ntype F = Pair<[u8; 1], <T as Trait<Assoc = fn(value: u8)>>::Out>;\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_ref_self_and_nested_assoc_binding_regressions(self):
        for text in (
            "/// @param value: v.\ntype F = Pair<[u8; 1], &<T as Trait<Assoc = fn(value: u8)>>::Out>;\n",
            "/// @param value: v.\ntype F = <Vec<[u8; 1]> as Trait<Assoc = fn(value: u8)>>::Out;\n",
            "/// @param value: v.\ntype F = Pair<[u8; 1], <T as Trait<Assoc = Option<fn(value: u8)>>>::Out>;\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_generic_assoc_declared_brace_leak_and_return_fn_regressions(self):
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: v.\nstruct S { f: <T as Trait<Assoc<U = move |value: u8| value>>>::Out }\n")))
        for text in (
            "/// @param value: v.\ntype F<'a> = <T as Trait<Assoc<'a> = fn(value: u8)>>::Out;\n",
            "/// @param value: v.\nfn make() -> Pair<[u8; 1], &<T as Trait<Assoc = fn(value: u8)>>::Out> { todo!() }\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_array_generic_assoc_and_mod_extern_leak_regressions(self):
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: v.\nmod m { type F = <T as Trait<Assoc<U = move |value: u8| value>>>::Out; }\n")))
        self.assertEqual([], self.scan("lib.rs", "/// @param value: v.\ntype F<'a> = Pair<[u8; 1], &<T as Trait<Assoc<'a> = fn(value: u8)>>::Out>;\n"))

    def test_rust_doc_item_container_leak_and_braced_assoc_regressions(self):
        for container in ("mod m { %s }", "pub(crate) mod m { %s }", "mod a { mod b { %s } }", "#[cfg(test)] mod m { %s }", "unsafe extern \"C\" { %s }", "impl S { %s }", "unsafe impl Send for S { %s }", "trait Tr { %s }"):
            for inner in ("fn g(value: u8) {}", "type F = fn(value: u8);", "type F = <T as Trait<Assoc = fn(value: u8)>>::Out;", "const F: fn(value: u8) = todo!();", "static F: fn(u8) = |value: u8| value;"):
                for text in ("/// @param value: v.\n" + (container % inner) + "\n", "/// @param value: v.\n" + (container % ("\n " + inner + "\n")) + "\n"):
                    self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        for text in (
            "/// @param value: v.\nstruct S {\n f: fn(value: u8),\n}\n",
            "/// @param value: v.\nunion U { f: fn(value: u8) }\n",
            "mod m {\n/// @param value: v.\nfn g(value: u8) {}\n}\n",
            "/// @param value: v.\ntype F = Pair<[u8; 1], &<T as Trait<Assoc<{ 2 }> = fn(value: u8)>>::Out>;\n",
            "/// @param value: v.\ntype F = <T as Trait<Assoc<{ 2 }, 'a> = fn(value: u8)>>::Out;\n",
            "/// @param value: v.\ntype F = <T as Trait<Assoc<{ S { x: 1 }.x }> = fn(value: u8)>>::Out;\n",
            "/// @param value: v.\nfn make() -> <T as Trait<Assoc<{2}> = fn(value: u8)>>::Out { todo!() }\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)
        self.assertIn("C003", self.codes(self.scan("lib.rs", "type F = <T as Trait<Assoc<{2}> = fn(value: u8)>>::Out;\n")))
        self.assertIn("C003", self.codes(self.scan("lib.rs", "/// @param value: v.\ntype F = <T as Trait<Assoc<{ 2 }, U = move |value: u8| value>>::Out;\n")))

    def test_rust_doc_block_container_braced_pair_and_macro_block_regressions(self):
        for text in (
            "/** @param value: v. */ mod m { fn g(value: u8) {} }\n",
            "/** @param value: v. */ impl S { fn g(&self, value: u8) {} }\n",
            "/* @param value: v. */ pub mod m { type F = fn(value: u8); }\n",
            "/** @param value: v. */ mod m {\nfn g(value: u8) {}\n}\n",
            "/// @param value: v.\nm! { fn g(value: u8) {} }\n",
            "/// @param value: v.\n{ fn g(value: u8) {} }\n",
            "/// @param value: v.\nconst F: u8 = { fn g(value: u8) {} 1 };\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        for text in (
            "/** @param value: v. */ fn g(value: u8) {}\n",
            "/** @param value: v. */ struct S { f: fn(value: u8) }\n",
            "mod m { /// @param value: v.\nfn g(value: u8) {} }\n",
            "impl S { /// @param value: v.\ntype F = fn(value: u8); }\n",
            "/// @param value: v.\ntype F = <T as Trait<Assoc<{2}, {3}> = fn(value: u8)>>::Out;\n",
            "/// @param value: v.\nfn make() -> <T as Trait<Assoc<'a, {2}, {3}> = fn(value: u8)>>::Out { todo!() }\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_qualified_container_second_item_and_macro_sibling_regressions(self):
        for text in (
            "/** @param value: v. */ mod m { async fn g(value: u8) {} }\n",
            "/** @param value: v. */ impl S { unsafe fn g(&self, value: u8) {} }\n",
            "/** @param value: v. */ mod m { #[inline] fn g(value: u8) {} }\n",
            "/** @param value: v. */ #[allow(dead_code)] mod m {\nfn g(value: u8) {}\n}\n",
            "/// @param value: v.\nm!(fn g(value: u8) {})\n",
            "/// @param value: v.\nm![fn g(value: u8) {}]\n",
            "/// @param value: v.\nconst F: u8 = if true { fn g(value: u8) {} 1 } else { 2 };\n",
            "/// @param value: v.\nconst F: u8 = match 1 { _ => { fn g(value: u8) {} 1 } };\n",
            "/// @param value: v.\nm! { const F: fn(u8) = |value: u8| {}; }\n",
            "/// @param value: v.\n{ let f = |value: u8| value; }\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        for text in (
            "mod m { fn a() {} /// @param value: v.\nfn g(value: u8) {} }\n",
            "mod m { fn a() {} /// @param value: v.\ntype F = fn(value: u8); }\n",
            "/// @param value: v.\ntype F = <T as Trait<Assoc<{2}, {3}> = move |value: u8| value>>::Out;\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_macro_block_unicode_underscore_and_separator_regressions(self):
        for text in (
            "/** @param value: v. */ m!(fn g(value: u8) {})\n",
            "/** @param value: v. */ m![type F = fn(value: u8);]\n",
            "/** @param value: v. */ a::m!(pub async fn g(value: u8) {})\n",
            "/** @param value: v. */ mod m { fn \u03b1(value: u8) {} }\n",
            "/// @param value: v.\nmod \u03b1 { fn g(value: u8) {} }\n",
            "/// @param value: v.\n\u03b1!(fn g(value: u8) {})\n",
            "fn _g(value: u8) {}\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        for text in (
            "/// @param value: v.\nfn _g(value: u8) {}\n",
            "/** @param value: v. */ #[doc = \"]\"]\nfn g(value: u8) {}\n",
            "struct S { a: u8, /// @param value: v.\nf: fn(value: u8) }\n",
            "enum E { A(u8), /// @param value: v.\nB(fn(value: u8)) }\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_attr_crash_underscore_nested_and_bare_block_regressions(self):
        for text in (
            "/// @param value: v.\nmod _m { fn g(value: u8) {} }\n",
            "/** @param value: v. */ mod m { #[foo([1, 2])] fn g(value: u8) {} }\n",
            "struct S { a: u8, /// @param value: v.\nb: u8, f: fn(value: u8) }\n",
            "fn run() {\n/// @param value: v.\nunsafe { let f = |value: u8| value; }\n}\n",
            "fn run() {\n/// @param value: v.\nconst { fn g(value: u8) {} }\n}\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        for text in (
            "#[doc = r#\"x\"#]\nfn g() {}\n",
            "#[doc = concat!(\"x\", \"y\")]\nfn g() {}\n",
            "/** @param value: v. */ #[foo([1, 2])]\nfn g(value: u8) {}\n",
            "struct S(/// @param value: v.\nfn(value: u8));\n",
            "struct S { a: u8, /// @param value: v.\n#[allow(dead_code)] f: fn(value: u8) }\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_nested_attr_raw_hash_tuple_and_metavar_regressions(self):
        for text in (
            "/** @param value: v. */ mod m { #[foo([[1]])] fn g(value: u8) {} }\n",
            "/** @param value: v. */ mod m { #[foo([[[1]]])] fn g(value: u8) {} }\n",
            "/** @param value: v. */ mod m { #[foo([[[[1]]]])] fn g(value: u8) {} }\n",
            "/** @param value: v. */ mod m { #[foo(\"]]]\", [[[1]]])] fn g(value: u8) {} }\n",
            "macro_rules! m { ($\u03b1:expr) => {} }\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        self.assertIn("C001", self.codes(self.scan("lib.rs", "#[doc = r##\"x\ny\nz\"##]\nfn g() {}\n")))
        for text in (
            "/** @param value: v. */ #[foo([[1, 2], [3]])]\nfn g(value: u8) {}\n",
            "/** @param value: v. */ #[foo([[[1]]])]\nfn g(value: u8) {}\n",
            "/** @param value: v. */ #[foo([[[[1]]]])] fn g(value: u8) {}\n",
            "/** @param value: v. */ #[foo(\"]]]\", [[[1]]])]\nfn g(value: u8) {}\n",
            "struct S(u8, /// @param value: v.\n#[allow(dead_code)] fn(value: u8));\n",
            "/** @param value: v. */ #[foo(\n1)]\nfn g(value: u8) {}\n",
            "/// @param $\u03b1: v.\nmacro_rules! m { ($\u03b1:expr) => {} }\n",
            "#[doc = concat!(\"@param value: \", \"v.\")]\nfn g(value: u8) {}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_plain_multiline_field_attr_and_combining_metavar_regressions(self):
        self.assertIn("C001", self.codes(self.scan("lib.rs", "#[doc = \"x\ny\nz\"]\nfn g() {}\n")))
        self.assertIn("C003", self.codes(self.scan("lib.rs", "macro_rules! m { ($e\u0301:expr) => {} }\n")))
        for text in (
            "struct S(u8, /// @param value: v.\n#[foo(\n1)] fn(value: u8));\n",
            "#[doc = r\"@param a: x.\n@param b: y.\"]\nfn g(a: u8, b: u8) {}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_escape_aggregation_credit_and_combining_regressions(self):
        for text in (
            "#[doc = \"x\\x0ay\\x0az\"]\nfn g() {}\n",
            "#[doc = \"x\\u{A}y\\u{A}z\"]\nfn g() {}\n",
            "#[doc = \"x\ny\"]\n#[doc = \"z\"]\nfn g() {}\n",
            "/// x\n#[doc = \"y\nz\"]\nfn g() {}\n",
            "#![doc = \"x\ny\nz\"]\nfn g() {}\n",
            "fn e\u0301(value: u8) {}\n",
            "macro_rules! m { ($e\u20d0:expr) => {} }\n",
            "/// @param value: v.\nmod m\u0301 { fn g(value: u8) {} }\n",
        ):
            self.assertTrue(self.scan("lib.rs", text), text)
        for text in (
            "#[doc = r#\"@param a: x.\n@param b: y.\"#]\nfn g(a: u8, b: u8) {}\n",
            "#[cfg_attr(test, doc = \"@param a: x.\n@param b: y.\")]\nfn g(a: u8, b: u8) {}\n",
            "#[doc = \"@param a: x.\n@param b: y.\"]\n#[allow(dead_code)]\nfn g(a: u8, b: u8) {}\n",
            "#[doc = concat!(\"@param a: x. \",\n\"@param b: y.\")]\nfn g(a: u8, b: u8) {}\n",
            "struct S {\n#[doc = \"@param value: v.\"]\nf: fn(value: u8) }\n",
            "/// @param value: v.\n#[foo([[1],\n[2]])]\nfn g(value: u8) {}\n",
            "struct S(u8, /// @param value: v.\n#[foo([[1],\n[2]])] fn(value: u8));\n",
            "/// @param e\u0301: v.\nfn g(e\u0301: u8) {}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_spaced_aggregation_fake_credit_and_nfc_regressions(self):
        for text in (
            "#[ doc = \"x\ny\nz\"]\nfn g() {}\n",
            "#[doc = concat !(\"x\n\", \"y\n\", \"z\")]\nfn g() {}\n",
            "#[doc = \"x\\u{000_00a}y\\u{000_00a}z\"]\nfn g() {}\n",
            "#[doc = concat!(concat!(\"x\", \"y\"), \"\\n\", \"\\n\", \"z\")]\nfn g() {}\n",
            "/** x */\n#[doc = \"y\nz\"]\nfn g() {}\n",
            "#[doc = \"x\ny\"]\n#[foo([[1]])]\n#[doc = \"z\"]\nfn g() {}\n",
            "#[foo(doc = \"@param value: v.\")]\nfn g(value: u8) {}\n",
            "/// @param e\u0301: v.\nfn g(e\u0301: u8, e\u0300: u8) {}\n",
        ):
            self.assertTrue(self.scan("lib.rs", text), text)
        for text in (
            "#[doc = \"x\\\\ny\\\\nz\"]\nfn g() {}\n",
            "#[doc = concat!(r\"x\\ny\", r\"z\\nw\")]\nfn g() {}\n",
            "struct S {\n#[cfg_attr(test, doc = \"@param value: v.\")]\nf: fn(value: u8) }\n",
            "#[doc = \"@param value: v.\"] fn g(value: u8) {}\n",
            "/// @param value: v.\n#[foo([[1],\n[2]])] fn g(value: u8) {}\n",
            "/// @param \u00e9: v.\nfn g(e\u0301: u8) {}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_inner_attribute_credit_regressions(self):
        for text in (
            "/** @param value: v. */ mod m { #![allow(dead_code)] fn g(value: u8) {} }\n",
            "/** @param value: v. */ mod m { #![foo([[[1]]])] fn g(value: u8) {} }\n",
            "/** @param value: v. */ mod m { fn g(value: u8) {} }\n",
            "/** @param value: v. */ mod m { #[allow(dead_code)] fn g(value: u8) {} }\n",
            "/** @param value: v. */ mod m {\n#![allow(dead_code)]\nfn g(value: u8) {}\n}\n",
            "/** @param value: v. */ mod m { # ! [ allow(dead_code) ] fn g(value: u8) {} }\n",
            "/** @param value: v. */ #![allow(dead_code)] fn g(value: u8) {}\n",
            "/// @param value: v.\n#![allow(dead_code)]\nfn g(value: u8) {}\n",
            "/// @param value: v.\n#[inline]\n#![allow(dead_code)]\nfn g(value: u8) {}\n",
            "#![doc = \"@param value: v.\"]\nfn g(value: u8) {}\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        for text in (
            "mod m { #![allow(dead_code)] /** @param value: v. */ fn g(value: u8) {} }\n",
            "mod m {\n#![allow(dead_code)]\n/// @param value: v.\nfn g(value: u8) {}\n}\n",
            "mod m { #![allow(dead_code)] /** @param value: v. */ #[inline] fn g(value: u8) {} }\n",
            "/** @param value: v. */ # [ allow(dead_code) ] fn g(value: u8) {}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_aggregation_mixed_credit_and_inner_doc_regressions(self):
        for text in (
            "#[doc = \"x\ny\"]\n/// z\nfn g() {}\n",
            "/** x\ny */\n#[doc = \"z\"]\nfn g() {}\n",
            "#[cfg_attr(test, foo(doc = \"@param value: v.\"))]\nfn g(value: u8) {}\n",
            "//! @param value: v.\nfn g(value: u8) {}\n",
            "/*! @param value: v. */ fn g(value: u8) {}\n",
        ):
            self.assertTrue(self.scan("lib.rs", text), text)
        for text in (
            "#[doc = concat!(\n\"@param value: v.\"\n)]\nfn g(value: u8) {}\n",
            "#[doc = \"@param a: x.\"]\n#[doc = \"@param b: y.\"]\nfn g(a: u8, b: u8) {}\n",
            "/// @param a: x.\n#[doc = \"@param b: y.\"]\nfn g(a: u8, b: u8) {}\n",
            "mod m { #[doc = \"@param value: v.\"] fn g(value: u8) {} }\n",
            "#[cfg_attr(test,\ndoc = \"@param value: v.\")]\nfn g(value: u8) {}\n",
            "#[doc = concat!(\"@param val\",\n\"ue: v.\")]\nfn g(value: u8) {}\n",
            "/** @param value: v. */ #[foo(\n\"]\",\n[[1]])]\nfn g(value: u8) {}\n",
            "/** @param a: x.\n@param b: y. */ fn g(a: u8, b: u8) {}\n",
            "struct S { /// @param \u00e9: v.\nf: fn(\u00e9: u8) }\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_unit_aggregation_and_strict_credit_regressions(self):
        for text in (
            "#[doc = \"x\ny\"]\n/// z\nfn g() {}\n#[doc = \"a\"]\nfn h() {}\n",
            "#[cfg_attr(test, foo(a, doc = \"@param value: v.\"))]\nfn g(value: u8) {}\n",
            "#[foo(\"@param value: v.\")]\n#[doc = \"x\"]\nfn g(value: u8) {}\n",
            "/*! @param value: v. */\nfn g(value: u8) {}\n",
        ):
            self.assertTrue(self.scan("lib.rs", text), text)
        for text in (
            "struct S { #[doc = \"x\ny\"] f: u8 }\n/// @param value: v.\nfn g(value: u8) {}\n",
            "/** @param a: x. */\n#[doc = \"@param b: y.\"]\nfn g(a: u8, b: u8) {}\n",
            "mod m { #[doc = \"@param value: v.\"] pub fn g(value: u8) {} }\n",
            "#[doc = \"@param val\\\n    ue: v.\"]\nfn g(value: u8) {}\n",
            "#[doc\n= \"@param value: v.\"]\nfn g(value: u8) {}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_second_unit_fake_inner_and_mixed_regressions(self):
        for text in (
            "#[doc = \"a\"]\nfn g() {}\n/** x\ny */\n#[doc = \"z\"]\nfn h() {}\n",
            "#[foo(doc = \"@param value: v.\")]\n#[doc = \"x\"]\nfn g(value: u8) {}\n",
            "#[allow(dead_code)] /*! @param value: v. */ fn g(value: u8) {}\n",
            "/** @param a: x. */ fn x(a: u8) {}\n#[doc = \"@param b: y.\"] fn g(a: u8, b: u8) {}\n",
        ):
            self.assertTrue(self.scan("lib.rs", text), text)
        for text in (
            "/// x\n/// y\nstruct S { #[doc = \"z\"] f: u8 }\n",
            "//! x\n//! y\n/// @param value: v.\nfn g(value: u8) {}\n",
            "#[doc=\"@param a: x.\"] #[doc=\"@param b: y.\"] fn g(a: u8, b: u8) {}\n",
            "mod m { #[doc\n= \"@param value: v.\"] pub fn g(value: u8) {} }\n",
            "/// @param _value: v.\nfn g(_value: u8) {}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_inner_unit_and_previous_item_regressions(self):
        for text in (
            "/// @param a: x.\nfn x(a: u8) {}\n#[doc = \"@param b: y.\"] fn g(a: u8, b: u8) {}\n",
            "#[cfg_attr(test, foo(doc = \"@param value: v.\"))]\n#[doc = \"x\"]\nfn g(value: u8) {}\n",
            "//! x\n//! y\n//! z\nfn g() {}\n",
            "/// x\n/** y\nz */\nfn g() {}\n",
        ):
            self.assertTrue(self.scan("lib.rs", text), text)
        for text in (
            "#![doc = \"x\"]\n/// y\n/// z\nfn g() {}\n",
            "struct S { f: u8, /// z\ng: u8 }\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_inner_outer_unit_and_previous_item_regressions(self):
        for text in (
            "/// @param a: x.\nfn x(a: u8) {} #[doc = \"@param b: y.\"] fn g(a: u8, b: u8) {}\n",
            "/** @param a: x. */ fn x(a: u8) {}\n#[doc = \"@param b: y.\"]\nfn g(\na: u8,\nb: u8) {}\n",
            "#[cfg_attr(test,\nfoo(doc = \"@param value: v.\"))]\n#[doc = \"x\"]\nfn g(value: u8) {}\n",
            "#![cfg_attr(test, doc = \"x\")]\n#![cfg_attr(test, doc = \"y\")]\n#![cfg_attr(test, doc = \"z\")]\nfn g() {}\n",
            "#![doc = \"x\"]\n//! y\n//! z\nfn g() {}\n",
            "//! x\n\n//! y\n//! z\nfn g() {}\n",
            "/** x\ny */\n/// z\nfn g() {}\n",
            "/// x\n\n/** y\nz */\nfn g() {}\n",
            "struct S { f: u8, /// x\n/// y\n/// z\ng: u8 }\n",
            "//! x\n/*! y */\n#![doc = \"z\"]\nfn g() {}\n",
            "fn g(value: u8) {} #[doc = \"@param value: v.\"]\n",
        ):
            self.assertTrue(self.scan("lib.rs", text), text)
        for text in (
            "/*! x */\n/// y\n/// z\nfn g() {}\n",
            "mod m { /*! x */ /// @param value: v.\npub fn g(value: u8) {} }\n",
            "#![doc = \"x\"]\n#[doc = \"y\\nz\"]\nfn g() {}\n",
            "mod m { /*! x */ /** @param value: v. */ pub fn g(value: u8) {} }\n",
            "#[cfg_attr(test, foo(doc = \"x\"))]\n/// y\n/// z\nfn g() {}\n",
            "/// x\n/*! y */\n/// z\nfn g() {}\n",
            "struct S { f: u8, /// x\n/// y\ng: u8 }\n",
            "mod m { //! x\n//! y\n/// @param value: v.\npub fn g(value: u8) {} }\n",
            "/** x\ny */\nfn g() {}\n",
            "/// x\n/** y */\nfn g() {}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)
        field = "struct S { f: u8, /// x\n/// y\n/// z\ng: u8 }\n"
        self.assertIn("C001", self.codes(self.scan("lib.rs", field, {2})))
        self.assertEqual([], self.scan("lib.rs", field, {4}))
        inner = "#![cfg_attr(test, doc = \"x\")]\n#![cfg_attr(test, doc = \"y\")]\n#![cfg_attr(test, doc = \"z\")]\nfn g() {}\n"
        self.assertIn("C001", self.codes(self.scan("lib.rs", inner, {2})))
        mixed = "/** x\ny */\n/// z\nfn g() {}\n"
        self.assertIn("C001", self.codes(self.scan("lib.rs", mixed, {3})))

    def test_rust_cfg_attr_list_and_blank_doc_credit_regressions(self):
        for text in (
            "#[cfg_attr(test, allow(dead_code), doc = \"x\\ny\\nz\")]\nfn g() {}\n",
            "#[cfg_attr(test, doc = \"x\\ny\", doc = \"z\")]\nfn g() {}\n",
            "#[cfg_attr(test, doc = \"x\", doc = \"y\", doc = \"z\")]\nfn g() {}\n",
            "#![cfg_attr(test, allow(dead_code), doc = \"x\\ny\\nz\")]\nfn g() {}\n",
            "#[cfg_attr(test, cfg_attr(test, doc = \"x\\ny\\nz\"))]\nfn g() {}\n",
        ):
            self.assertIn("C001", self.codes(self.scan("lib.rs", text)), text)
        for text in (
            "#[cfg_attr(test, allow(dead_code), doc = \"@param value: v.\")]\nfn g(value: u8) {}\n",
            "#[cfg_attr(test, cfg_attr(test, doc = \"@param value: v.\"))]\nfn g(value: u8) {}\n",
            "#[cfg_attr(test, doc = \"@param a: x.\", doc = \"@param b: y.\")]\nfn g(a: u8, b: u8) {}\n",
            "/// @param a: x.\n\n/// @param b: y.\nfn g(a: u8, b: u8) {}\n",
            "/// @param a: x.\n\n#[doc = \"@param b: y.\"]\nfn g(a: u8, b: u8) {}\n",
            "#[doc = \"@param a: x.\"]\n\n/// @param b: y.\nfn g(a: u8, b: u8) {}\n",
            "/** @param a: x. */\n\n/// @param b: y.\nfn g(a: u8, b: u8) {}\n",
            "#[doc = \"@param value: v.\"]\n\n#[allow(dead_code)]\n\nfn g(value: u8) {}\n",
            "/// @param value: v.\n\nfn g(value: u8) {}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_rust_doc_attribute_same_line_container_regressions(self):
        for text in (
            "mod m { #[doc = \"@param value: v.\"] fn g(value: u8) {} }\n",
            "impl S { #[doc = \"@param value: v.\"] fn g(value: u8) {} }\n",
            "trait T { #[doc = \"@param value: v.\"] fn g(value: u8); }\n",
            "mod a { mod b { #[doc = \"@param value: v.\"] fn g(value: u8) {} } }\n",
            "mod m { #[doc = \"@param value: v.\"] pub fn g(value: u8) {} }\n",
            "mod m { #[cfg_attr(test, doc = \"@param value: v.\")] fn g(value: u8) {} }\n",
            "mod m { #[doc = concat!(\"@param value: \", \"v.\")] fn g(value: u8) {} }\n",
            "mod m { # [ doc = \"@param value: v.\" ] fn g(value: u8) {} }\n",
            "mod m { #[allow(dead_code)] #[doc = \"@param value: v.\"] fn g(value: u8) {} }\n",
            "mod m { #[doc = \"@param value: v.\"] #[inline] fn g(value: u8) {} }\n",
            "mod m { #![allow(dead_code)] #[doc = \"@param value: v.\"] fn g(value: u8) {} }\n",
            "mod m { fn a() {} #[doc = \"@param value: v.\"] fn g(value: u8) {} }\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)
        for text in (
            "mod m { #[doc = \"hello\"] fn g(value: u8) {} }\n",
            "#[doc = \"@param value: v.\"] mod m { fn g(value: u8) {} }\n",
            "/** @param value: v. */ mod m { #![allow(dead_code)] fn g(value: u8) {} }\n",
            "mod m { #[doc = \"@param value: v.\"] #![allow(dead_code)] fn g(value: u8) {} }\n",
            "mod m { #[foo(doc = \"@param value: v.\")] fn g(value: u8) {} }\n",
            "mod m { fn g(value: u8) {} #[doc = \"@param value: v.\"] }\n",
            "mod m { #![doc = \"@param value: v.\"] fn g(value: u8) {} }\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        findings = self.scan("lib.rs", "mod m { #[doc = \"@param value: v.\"] fn g(value: u8) {} fn h(value: u8) {} }\n")
        self.assertEqual(["h missing @param value"], [item.message for item in findings])

    def test_rust_plain_block_comment_earns_no_same_line_param_credit(self):
        for text in (
            "mod m { /* TODO(#1): #[doc = \"@param value: v.\"] */ fn g(value: u8) {} }\n",
            "mod m { /* #[doc = \"@param value: v.\"] */ fn g(value: u8) {} }\n",
            "mod m { /* TODO(#1): @param value: v. */ fn g(value: u8) {} }\n",
            "/* TODO(#1): @param value: v. */ fn g(value: u8) {}\n",
            "mod m { /*! @param value: v. */ fn g(value: u8) {} }\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        for text in (
            "mod m { /** @param value: v. */ fn g(value: u8) {} }\n",
            "/** @param value: v. */ fn g(value: u8) {}\n",
            "mod m { /** @param value: v. */ #[inline] fn g(value: u8) {} }\n",
            "mod m { #[doc = \"@param value: v.\"] #[inline] fn g(value: u8) {} }\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)

    def test_plain_block_comment_earns_no_preceding_param_credit(self):
        for text in (
            "/* @param value: v. */\nfn g(value: u8) {}\n",
            "/* TODO(#1): @param value: v. */\nfn g(value: u8) {}\n",
            "/*! @param value: v. */\nfn g(value: u8) {}\n",
            "/* @param value: v.\n*/\nfn g(value: u8) {}\n",
            "/*! @param value: v.\n*/\nfn g(value: u8) {}\n",
            "/*\n * @param value: v.\n */\nfn g(value: u8) {}\n",
            "/*** @param value: v. */\nfn g(value: u8) {}\n",
            "/*** @param value: v. */ fn g(value: u8) {}\n",
            "/* /** @param value: v. */ */\nfn g(value: u8) {}\n",
            "/* @param value: v. */ #[inline]\nfn g(value: u8) {}\n",
            "/* @param value: v. */\n#[inline]\nfn g(value: u8) {}\n",
            "/** @param a: x. */\n/* @param b: y. */\nfn g(a: u8, b: u8) {}\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        self.assertIn("C003", self.codes(self.scan("sample.js", "/* @param value - v. */\nfunction g(value) {}\n")))
        for text in (
            "/** @param value: v. */\nfn g(value: u8) {}\n",
            "/** @param value: v.\n */\nfn g(value: u8) {}\n",
            "/// @param value: v.\nfn g(value: u8) {}\n",
            "#[doc = \"@param value: v.\"]\nfn g(value: u8) {}\n",
            "/* TODO(#1): note. */\n/** @param value: v. */\nfn g(value: u8) {}\n",
            "/** @param value: v. */\n/* TODO(#1): note. */\nfn g(value: u8) {}\n",
            "/// @param value: v.\n/* @param other: x. */\nfn g(value: u8) {}\n",
            "/** @param a: x. */\n/** @param b: y. */\nfn g(a: u8, b: u8) {}\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", "/**\n * @param value: v.\n */\nfn g(value: u8) {}\n")))
        self.assertEqual([], self.scan("sample.go", "package p\n/* @param value - v. */\nfunc G(value int) {}\n"))

    def test_rust_plain_and_inner_line_comments_earn_no_param_credit(self):
        for text in (
            "// @param value: v.\nfn g(value: u8) {}\n",
            "//// @param value: v.\nfn g(value: u8) {}\n",
            "///// @param value: v.\nfn g(value: u8) {}\n",
            "//! @param value: v.\nfn g(value: u8) {}\n",
            "////@param value: v.\nfn g(value: u8) {}\n",
            "//!@param value: v.\nfn g(value: u8) {}\n",
            "// @param value: v.\n#[inline]\nfn g(value: u8) {}\n",
            "//! @param value: v.\n#[inline]\nfn g(value: u8) {}\n",
            "mod m {\n// @param value: v.\nfn g(value: u8) {}\n}\n",
            "mod m { //// @param value: v.\nfn g(value: u8) {}\n}\n",
            "mod m { // @param value: v.\nfn g(value: u8) {}\n}\n",
            "mod m { //! @param value: v.\nfn g(value: u8) {}\n}\n",
            "/// @param a: x.\n// @param b: y.\nfn g(a: u8, b: u8) {}\n",
            "// @param a: x.\n/// @param b: y.\nfn g(a: u8, b: u8) {}\n",
            "/// @param a: x.\n//! @param b: y.\nfn g(a: u8, b: u8) {}\n",
            "// @param value: v.\ntype H = fn(value: u8);\n",
            "//! @param value: v.\ntype H = fn(value: u8);\n",
            "fn g(value: u8) {} // @param value: v.\n",
            "fn g(value: u8) {} //! @param value: v.\n",
            "// #[doc = \"@param value: v.\"]\nfn g(value: u8) {}\n",
            "//! #[doc = \"@param value: v.\"]\nfn g(value: u8) {}\n",
            "fn g(value: u8) {} // #[doc = \"@param value: v.\"]\n",
            "/* #[doc = \"@param value: v.\"] */ fn g(value: u8) {}\n",
            "/*! #[doc = \"@param value: v.\"] */ fn g(value: u8) {}\n",
            "#[doc = \"hello\"]\n// \"@param value: v.\"\nfn g(value: u8) {}\n",
            "#[doc = \"hello\"]\n//! \"@param value: v.\"\nfn g(value: u8) {}\n",
            "#[doc = \"hello\"]\n/* \"@param value: v.\" */\nfn g(value: u8) {}\n",
            "#[doc = \"hello\"]\n/*! \"@param value: v.\" */\nfn g(value: u8) {}\n",
            "#[doc = \"hello\"] // \"@param value: v.\"\nfn g(value: u8) {}\n",
            "#[doc = \"hello\"] /* \"@param value: v.\" */\nfn g(value: u8) {}\n",
            "#![doc = \"@param value: v.\"]\nfn g(value: u8) {}\n",
            "mod m { #![doc = \"@param value: v.\"] fn g(value: u8) {} }\n",
            "mod m { //// @param value: v.\nlet f = |value: u8| value;\n}\n",
            "//! #[doc = \"@param value: v.\"]\nlet f = |value: u8| value;\n",
        ):
            self.assertIn("C003", self.codes(self.scan("lib.rs", text)), text)
        self.assertIn("C002", self.codes(self.scan("lib.rs", "// @param value: v.\nfn g(value: u8) {}\n")))
        self.assertNotIn("C002", self.codes(self.scan("lib.rs", "//! @param value: v.\nfn g(value: u8) {}\n")))
        for text in (
            "/// @param value: v.\nfn g(value: u8) {}\n",
            "///@param value: v.\nfn g(value: u8) {}\n",
            "  /// @param value: v.\n  fn g(value: u8) {}\n",
            "mod m { /// @param value: v.\nfn g(value: u8) {} }\n",
            "/// @param value: v.\n// TODO(#1): note.\nfn g(value: u8) {}\n",
            "// TODO(#1): note.\n/// @param value: v.\nfn g(value: u8) {}\n",
            "/** @param value: v. */\nfn g(value: u8) {}\n",
            "#[doc = \"@param value: v.\"]\nfn g(value: u8) {}\n",
            "#[doc = \"/* @param value: v. */\"]\nfn g(value: u8) {}\n",
            "#[doc = \"hello\"]\n/// @param value: v.\nfn g(value: u8) {}\n",
            "mod m { /// @param value: v.\nlet f = |value: u8| value;\n}\n",
            "/// @param value: v.\nlet f = |value: u8| value;\n",
        ):
            self.assertEqual([], self.scan("lib.rs", text), text)
        self.assertEqual([], self.scan("sample.go", "package p\n// @param value - v.\nfunc G(value int) {}\n"))
        self.assertEqual([], self.scan("sample.js", "// @param value - v.\nfunction g(value) {}\n"))
        self.assertEqual([], self.scan("sample.ts", "// @param value - v.\nfunction g(value: number) {}\n"))

    def test_param_in_doc_code_span_or_fence_earns_no_credit(self):
        for name, text in (
            ("lib.rs", "/// `@param value: v.`\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// ``@param value: v.``\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// \\@param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// ```\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// ~~~rust\n/// @param value: v.\n/// ~~~\nfn g(value: u8) {}\n"),
            ("lib.rs", "#[doc = \"`@param value: v.`\"]\nfn g(value: u8) {}\n"),
            ("sample.js", "/** `@param value: v.` */\nfunction g(value) {}\n"),
            ("sample.py", "def g(value):\n    \"\"\"```\n    @param value: v.\n    ```\"\"\"\n    pass\n"),
            ("lib.rs", "/// Example: ```\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example: ~~~\n/// @param value: v.\n/// ~~~\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// \\\\`@param value: v.\\\\`\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// @param value: `.`\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// ```\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// ~~~\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// ```rust\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// `@param value: v.\\`\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` to fence.\n/// ```\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ~~~ to fence.\n/// ~~~\n/// @param value: v.\n/// ~~~\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` to fence.\n/// Details follow.\n/// ```\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example: ```rust\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ```` to nest.\n/// ````\n/// @param value: v.\n/// ````\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// ```\n/// example\n/// ```\n/// Or ``` inline.\n/// ```\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example: ```\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example: ~~~\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// > ```\n/// > @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// - ```rust ignore\n///   @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "#[doc = \"> ```\"]\n#[doc = \"> @param value: v.\"]\nfn g(value: u8) {}\n"),
            ("lib.rs", "#[doc = \"- ```\"]\n#[doc = \"  @param value: v.\"]\nfn g(value: u8) {}\n"),
            ("sample.js", "/** Use ``` to fence.\n * ```\n * @param value: v.\n * ```\n */\nfunction g(value) {}\n"),
            ("lib.rs", "/// Example: ```rust ignore\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example: ``` rust\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example: ~~~rust ignore\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example: ``` @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Usage: ```rust ignore\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// See: ```rust ignore\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Examples: ```rust ignore\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example — ```rust ignore\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Usage: ``` @param value: v.\nfn g(value: u8) {}\n"),
            ("sample.js", "/** Usage: ```js ignore\n * @param value: v.\n */\nfunction g(value) {}\n"),
            ("sample.py", "def g(value):\n    \"\"\"Usage: ```python ignore\n    @param value: v.\n    \"\"\"\n    pass\n"),
            ("lib.rs", "#[doc = \"Usage: ```rust ignore\"]\n#[doc = \"@param value: v.\"]\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ```rust ignore\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ```rust ignore\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ~~~rust ignore\n/// @param value: v.\n/// ~~~\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ``` rust ignore\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ````rust ignore should_panic\n/// @param value: v.\n/// ````\nfn g(value: u8) {}\n"),
            ("sample.js", "/** Use a fence like ```js ignore\n * @param value: v.\n */\nfunction g(value) {}\n"),
            ("sample.js", "/** Use a fence like ~~~js ignore\n * @param value: v.\n * ~~~\n */\nfunction g(value) {}\n"),
            ("sample.py", "def g(value):\n    \"\"\"Use a fence like ```python ignore\n    @param value: v.\n    \"\"\"\n    pass\n"),
            ("sample.py", "def g(value):\n    \"\"\"Use a fence like ~~~python ignore\n    @param value: v.\n    ~~~\"\"\"\n    pass\n"),
            ("lib.rs", "#[doc = \"Use a fence like ```rust ignore\"]\n#[doc = \"@param value: v.\"]\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ``` zig ignore\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ~~~ zig ignore\n/// @param value: v.\n/// ~~~\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ``` nim should_panic\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ``` crystal no_run\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ``` gleam compile_fail\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ``` zig ignore should_panic\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ``` zig,ignore\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("sample.js", "/** Use a fence like ``` zig ignore\n * @param value: v.\n */\nfunction g(value) {}\n"),
            ("sample.py", "def g(value):\n    \"\"\"Use a fence like ``` zig ignore\n    @param value: v.\n    \"\"\"\n    pass\n"),
            ("lib.rs", "#[doc = \"Use a fence like ``` zig ignore\"]\n#[doc = \"@param value: v.\"]\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ``` zig should_panic(expected = \"x\")\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ``` rust should_panic(expected = \"x\")\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ```rust should_panic(expected = \"x\")\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ~~~ zig should_panic(expected = \"x\")\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example:\n///\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example:\n///\n///\t@param value: v.\nfn g(value: u8) {}\n"),
            ("sample.js", "/** Example:\n *\n *     @param value: v.\n */\nfunction g(value) {}\n"),
            ("sample.py", "def g(value):\n    \"\"\"Example:\n\n        @param value: v.\n    \"\"\"\n    pass\n"),
            ("lib.rs", "/// <code>@param value: v.</code>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <code>\n/// @param value: v.\n/// </code>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <pre>@param value: v.</pre>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <!-- @param value: v. -->\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <!--\n/// @param value: v.\n/// -->\nfn g(value: u8) {}\n"),
            ("sample.js", "/** <code>@param value: v.</code> */\nfunction g(value) {}\n"),
            ("lib.rs", "/// > Example:\n/// >\n/// >     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// # Example\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` zig should_panic(expected = \"x\").\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` zig ignore.\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` rust.\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` zig.\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ``` zig\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ``` nim\n/// @param value: v.\n/// ```\nfn g(value: u8) {}\n"),
            ("lib.rs", "///  > Example:\n///  >\n///  >     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example\n/// ===\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example\n/// ---\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example\n/// -\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example\n/// --\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example\n/// ***\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example\n/// ___\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example\n/// * * *\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example\n/// - - -\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example\n/// _ _ _\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example\n/// ****\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Example\n///   ***\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("sample.js", "/** Example\n * ***\n *     @param value: v.\n */\nfunction g(value) {}\n"),
            ("sample.py", "def g(value):\n    \"\"\"Example\n\n    ***\n        @param value: v.\n    \"\"\"\n    pass\n"),
            ("lib.rs", "/// > Example\n/// > ***\n/// >     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// ```\n/// example\n/// ```\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// ~~~\n/// example\n/// ~~~\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ```rust ignore\n/// example\n/// ```\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use a fence like ~~~ zig ignore\n/// example\n/// ~~~\n///     @param value: v.\nfn g(value: u8) {}\n"),
            ("sample.js", "/** ```\n * example\n * ```\n *     @param value: v.\n */\nfunction g(value) {}\n"),
            ("lib.rs", "/// Use ``` zig ignore...\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` zig ignore..\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ~~~ zig ignore...\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` zig should_panic(expected = \"x\")...\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ```rust should_panic(expected = \"x\")...\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// - Example\n/// - ***\n///       @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` zig ignore . . .\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` zig ignore…\n/// @param value: v.\nfn g(value: u8) {}\n"),
        ):
            self.assertIn("C003", self.codes(self.scan(name, text)), text)
        for name, text in (
            ("lib.rs", "/// @param value: the `other` value.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// @param value: `other`\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// @param value: v. Example: `@param other: w.`\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// @param value: a \\` b.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// ```code```\n/// @param value: real.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// \\\\@param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// @param value: `@param other: w.`\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// `code \\` @param value: v. `\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` to fence.\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ~~~ to fence.\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// @param `value`: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// `code`` @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// ``code``` @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// @param `_value`: v.\nfn g(_value: u8) {}\n"),
            ("sample.js", "/** @param `$value`: v. */\nfunction g($value) {}\n"),
            ("lib.rs", "/// Use ``` or ````\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("sample.js", "/** @param `value$`: v. */\nfunction g(value$) {}\n"),
            ("sample.js", "/** @param `$`: v. */\nfunction g($) {}\n"),
            ("lib.rs", "/// Mention ```rust in prose.\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// @param value: v. Mention ```rust ignore fences.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` to ignore\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Mention ``` zig ignore fences.\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Mention ``` zig fences.\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <code>x</code> @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// @param <code>value</code>: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Use ``` to fence...\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Mention ``` zig ignore fences...\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Mention ``` zig ignore fences…\n/// @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// Mention ``` zig ignore fences . . .\n/// @param value: v.\nfn g(value: u8) {}\n"),
        ):
            self.assertEqual([], self.scan(name, text), text)
        after_fence = "/// Use ``` to fence.\n/// ```\n/// example\n/// ```\n/// @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", after_fence)), after_fence)
        longer_close = "/// > ```\n/// > @param other: w.\n/// > ````\n/// @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", longer_close)), longer_close)
        prose_fence_close = "/// Use a fence like ```rust ignore\n/// @param other: w.\n/// ```\n/// @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", prose_fence_close)), prose_fence_close)
        spaced_fence_close = "/// Use a fence like ``` zig ignore\n/// @param other: w.\n/// ```\n/// @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", spaced_fence_close)), spaced_fence_close)
        after_indented = "/// Example:\n///\n///     code\n///\n/// @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", after_indented)), after_indented)
        after_thematic_break = "/// Example\n/// ***\n/// @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", after_thematic_break)), after_thematic_break)
        after_spaced_thematic_break = "/// Example\n/// - - -\n/// @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", after_spaced_thematic_break)), after_spaced_thematic_break)
        after_fence_close = "/// ```\n/// example\n/// ```\n/// @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", after_fence_close)), after_fence_close)
        after_tilde_close = "/// ~~~\n/// example\n/// ~~~\n/// @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", after_tilde_close)), after_tilde_close)
        after_inline_fence_close = "/// Use a fence like ```rust ignore\n/// example\n/// ```\n/// @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", after_inline_fence_close)), after_inline_fence_close)
        after_list_thematic_break = "/// - Example\n/// - ***\n/// @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", after_list_thematic_break)), after_list_thematic_break)
        after_html_comment = "/// <!-- note --> @param value: v.\nfn g(value: u8) {}\n"
        self.assertNotIn("C003", self.codes(self.scan("lib.rs", after_html_comment)), after_html_comment)
        py_real = "def g(value):\n    \"\"\"Summary.\n\n    @param value: v.\n    \"\"\"\n    pass\n"
        self.assertNotIn("C003", self.codes(self.scan("sample.py", py_real)), py_real)

    def test_param_in_non_rendered_html_earns_no_credit(self):
        for name, text in (
            ("lib.rs", "/// <svg><defs><font color=red data-x='y>@param value: v. z='w'>x</font></defs></svg>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <svg><defs><font color=red data-x=    'y>@param value: v.</font></defs></svg>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <script>@param value: v.</script>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <style>@param value: v.</style>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <template>@param value: v.</template>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <title>@param value: v.</title>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <SCRIPT>@param value: v.</SCRIPT>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <script type=\"text/plain\">\n/// @param value: v.\n/// </script>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span title=\"@param value: v.\">x</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <img alt='@param value: v.'>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// @param <script>value</script>: v.\nfn g(value: u8) {}\n"),
            ("sample.js", "/** <span data-note=\"@param value: v.\">x</span> */\nfunction g(value) {}\n"),
            ("sample.py", "def g(value):\n    \"\"\"<script>@param value: v.</script>\"\"\"\n    pass\n"),
            ("lib.rs", "/// <template><template></template>@param value: v.</template>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden>@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden class=\"x\">@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div style = \"display:none\">@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden=\"hidden\"><div></div>@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"display:none\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style='display : none !important'>@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div style=\"color:red;display:NONE\"><div></div>@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden>@param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"display:none ! important\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"display:/*x*/none\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"display&#58;none\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"display:n\\6fne\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"display:none;display:banana\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"display:none\" style=\"display:block\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"content:'/*';display:none\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"display:none;display:banana()\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"--x:none;display:var(--x)\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden style=\"display:revert\">@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden><template></div></template>@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden><script>var s=\"</div>\";</script>@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden style=\"display:block block\">@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"--X:none;display:var(--X) !important\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("sample.js", "/** <div hidden>@param value: v.</div> */\nfunction g(value) {}\n"),
            ("sample.py", "def g(value):\n    \"\"\"<span style=\\\"display:none\\\">@param value: v.</span>\"\"\"\n    pass\n"),
        ):
            self.assertIn("C003", self.codes(self.scan(name, text)), text)
        for name, text in (
            ("lib.rs", "/// <svg><defs><font color=red'>@param value: v.</font></defs></svg>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <svg><defs><font data-x=don't color=red>@param value: v.</font></defs></svg>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <svg><defs><font color=red '>@param value: v.</font></defs></svg>\nfn g(value: u8) {}\n"),
            ("lib.rs", '/// <svg><defs><font color=red ">@param value: v.</font></defs></svg>\nfn g(value: u8) {}\n'),
            ("lib.rs", "/// <svg><defs><font color=red ='>@param value: v.</font></defs></svg>\nfn g(value: u8) {}\n"),
            ("lib.rs", '/// <svg><defs><font color=red \'"> @param value: v.</font></defs></svg>\nfn g(value: u8) {}\n'),
            ("lib.rs", "/// <div\u00a0hidden>@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden\u00a0>@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden\u000b>@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span>@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <a href=\"https://example.invalid\">@param value: v.</a>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// @param <code>value</code>: v.\nfn g(value: u8) {}\n"),
            ("sample.js", "/** @param {Array<string>} value - v. */\nfunction g(value) {}\n"),
            ("lib.rs", "/// @param value: a < b and c > d.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <p hidden>text</p> @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div style=\"display:block\">@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div data-hidden title=\"hidden\">@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden style=\"display:block\">@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"display:block\" style=\"display:none\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"display:no/**/ne\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <span style=\"display:none;display:inline flow-root\">@param value: v.</span>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden style=\"all:initial\">@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <div hidden style=\"--x:banana;display:var(--x)\">@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <p hidden><div>@param value: v.</div>\nfn g(value: u8) {}\n"),
            ("lib.rs", "/// <template>x</template> @param value: v.\nfn g(value: u8) {}\n"),
            ("lib.rs", "fn run() { let x = 1;\u000b\n /// @param value: v.\n let f = |value: u8| value;\n}\n"),
        ):
            self.assertEqual([], self.scan(name, text), text)

    def test_doc_below_an_attributed_function(self):
        earlier = "#[test]\nfn first() {\n    run();\n}\n\n"
        documented = earlier + "/// Runs it.\n/// @param value: v.\nfn second(value: u8) {}\n"
        self.assertEqual([], self.scan("lib.rs", documented))
        self.assertEqual(["C003"], [item.code for item in self.scan("lib.rs", earlier + "fn second(value: u8) {}\n")])
        self.assertEqual([], self.scan("lib.rs", "/// @param value: v.\n#[inline]\npub fn second(value: u8) {}\n"))

    def test_doc_below_an_attributed_constant(self):
        """The attribute of the item above is no part of the one that follows it."""
        earlier = "/// How long to wait.\n#[cfg(unix)]\nconst WAIT: u8 = 1;\n\n"
        documented = earlier + "/// Runs it.\n/// @param value: v.\n#[cfg(unix)]\nfn second(\n    value: u8,\n) {}\n"
        self.assertEqual([], self.scan("lib.rs", documented))
        quoted = 'const MARK: &str = "#[cfg(unix)]";\n\n' + documented.split("\n\n", 1)[1]
        self.assertEqual([], self.scan("lib.rs", quoted))
        bare = earlier + "#[cfg(unix)]\nfn second(\n    value: u8,\n) {}\n"
        self.assertEqual(["C003"], self.codes(self.scan("lib.rs", bare)))

    def test_a_certificate_holds_no_comments(self):
        for name in ("root.crt", "root.pem"):
            with tempfile.TemporaryDirectory() as folder:
                path = Path(folder, name)
                path.write_text("-----BEGIN CERTIFICATE-----\nMIICGjCCAaGg\n-----END CERTIFICATE-----\n")
                self.assertFalse(CHECKER.is_source(path), name)

    def test_data_files_declare_no_functions(self):
        """An expression in a workflow is a call, never a declaration."""
        for name, text in (
            ("ci.yml", "    if: endsWith(matrix.name, '-x64')\n"),
            ("deploy.yaml", "  if: contains(name, 'a')\n"),
            ("config.toml", "flags = \"a b(c)\"\n"),
        ):
            self.assertEqual([], self.scan(name, text), text)

    def test_an_sql_table_is_no_function(self):
        self.assertEqual([], self.scan("schema.sql", "CREATE TABLE IF NOT EXISTS edges (\n  id INTEGER PRIMARY KEY REFERENCES nodes(id) ON DELETE CASCADE\n);\n"))
        self.assertIn("C003", self.codes(self.scan("schema.sql", "CREATE FUNCTION first(value INTEGER) RETURNS INTEGER AS 'x';\n")))

    def test_a_wildcard_in_a_line_comment_starts_no_block_comment(self):
        """`src/*.ts` in one comment and `**/` in a later one used to make a block of all between them."""
        for name, line in (("lib.rs", "///"), ("lib.rs", "//!"), ("sample.go", "// go:build linux //")):
            text = f"{line} Reads `src/*.ts`.\nfn first() {{}}\n\nfn second() {{}}\n{line} `a/**/b`.\n"
            found = [item for item in self.scan(name, text) if "block" in item.message]
            self.assertEqual([], found, text)
        kept = "fn first() {}\n/* one\ntwo\nthree */\nfn second() {}\n"
        self.assertEqual(["C001", "C002"], sorted(self.codes(self.scan("lib.rs", kept))))
        nested = "fn first() {}\n/* one /* two */\nthree */\nfn second() {}\n"
        self.assertEqual(["C002"], self.codes(self.scan("lib.rs", nested)))

    def test_alternatives_after_a_string_are_no_closure(self):
        """The masked string left a bare `| x |` behind, which reads like a closure's parameters."""
        text = 'fn f() -> u8 {\n    let of = match pair {\n        ("a" | "b", &[element] | &[element, _]) => element,\n        _ => 0,\n    };\n    of\n}\n'
        self.assertEqual([], self.scan("lib.rs", text))
        stored = "fn f() -> u8 {\n    let of = |element: u8| element;\n    of(1)\n}\n"
        self.assertEqual(["C003"], self.codes(self.scan("lib.rs", stored)))

    def test_only_sources_that_can_name_a_file_are_searched(self):
        """`include!` and `#[path]` are the two ways a Rust source takes in another file."""
        for text in ('include!("x.inc");', '#[path = "x.inc"]\nmod x;', '#[path /* c */ = "x.inc"]\nmod x;', '#[path // c\n = "x.inc"]\nmod x;'):
            self.assertTrue(CHECKER.names_a_file(text), text)
        for text in ('fn path(p: &str) {}', 'let includes = 1;', 'path.join("x")'):
            self.assertFalse(CHECKER.names_a_file(text), text)


if __name__ == "__main__":
    unittest.main()
