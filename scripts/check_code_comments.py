#!/usr/bin/env python3
"""@param argv: optional command-line arguments."""

import argparse
import fnmatch
import json
import re
import sys
from dataclasses import asdict, dataclass
from pathlib import Path


SOURCE_SUFFIXES = {
    ".c", ".cc", ".cpp", ".cs", ".go", ".h", ".hpp", ".java", ".js",
    ".jsx", ".kt", ".php", ".ps1", ".py", ".rb", ".rs", ".sh", ".swift",
    ".ts", ".tsx",
}
DOC_SUFFIXES = {".adoc", ".md", ".rst", ".txt"}
SKIP_DIRS = {".git", "build", "dist", "node_modules", "target", "vendor"}
ALLOWED_DIRECTIVES = (
    "spdx-license-identifier", "copyright", "safety:", "go:", "nolint",
    "eslint-", "@ts-", "ruff:", "type:", "noqa", "shellcheck", "generated",
    "code generated", "encoding:", "coding:",
)
KEYWORDS = {
    "async", "catch", "else", "for", "if", "match", "return", "switch",
    "while", "with",
}
TYPE_WORDS = {
    "bool", "byte", "char", "double", "float", "int", "long", "short",
    "string", "void", "u8", "u16", "u32", "u64", "usize", "i8", "i16",
    "i32", "i64", "isize", "f32", "f64",
}


@dataclass(frozen=True)
class Finding:
    path: str
    line: int
    code: str
    message: str


def parse_args(argv):
    """@param argv: command-line arguments without the program name."""
    parser = argparse.ArgumentParser(description="Check code comment rules.")
    parser.add_argument("paths", nargs="*", help="Files or directories to scan.")
    parser.add_argument("--root", default=".", help="Root for diff paths.")
    parser.add_argument("--diff", help="Unified diff file to limit findings.")
    parser.add_argument("--exclude", action="append", default=[], help="Glob to exclude.")
    parser.add_argument("--doc-impact-reason", help="Approved no-documentation reason.")
    parser.add_argument("--json", action="store_true", help="Emit JSON findings.")
    return parser.parse_args(argv)


def is_source(path):
    """@param path: candidate file path."""
    return path.suffix.lower() in SOURCE_SUFFIXES


def is_documentation(path):
    """@param path: changed file path."""
    name = path.name.lower()
    return path.suffix.lower() in DOC_SUFFIXES or name.startswith("changelog")


def excluded(path, patterns):
    """@param path: candidate path. @param patterns: exclusion globs."""
    text = path.as_posix()
    return any(fnmatch.fnmatch(text, pattern) for pattern in patterns)


def collect_paths(paths, patterns):
    """@param paths: input files or directories. @param patterns: exclusion globs."""
    found = []
    for raw in paths:
        path = Path(raw)
        if path.is_dir():
            for child in sorted(path.rglob("*")):
                if child.is_file() and is_source(child):
                    if not SKIP_DIRS.intersection(child.parts):
                        if not excluded(child, patterns):
                            found.append(child)
        elif path.is_file() and is_source(path) and not excluded(path, patterns):
            found.append(path)
    return found


def mask_strings(line):
    """@param line: source line whose quoted text must not look like comments."""
    chars = list(line)
    quote = None
    escaped = False
    for index, char in enumerate(chars):
        if quote:
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == quote:
                quote = None
            chars[index] = " "
        elif char in {"'", '"', "`"}:
            quote = char
            chars[index] = " "
    return "".join(chars)


def line_comment(line, suffix):
    """@param line: source line. @param suffix: lowercase file suffix."""
    masked = mask_strings(line)
    markers = ["//"]
    if suffix in {".py", ".rb", ".sh", ".ps1"}:
        markers = ["#"]
    elif suffix in {".php"}:
        markers = ["//", "#"]
    for marker in markers:
        start = masked.find(marker)
        while start >= 0:
            before = masked[:start]
            if marker == "#" and before.strip() and not before.endswith((" ", "\t")):
                start = masked.find(marker, start + len(marker))
                continue
            if marker == "//" and start > 0 and masked[start - 1] == ":":
                start = masked.find(marker, start + len(marker))
                continue
            content = line[start + len(marker):].strip()
            kind = "plain"
            if marker == "//" and content.startswith("/"):
                kind = "doc"
            elif marker == "//" and content.startswith("!"):
                kind = "doc"
            return start, marker, kind, content
    return None


def allowed_directive(content):
    """@param content: comment text after its marker."""
    lowered = content.lower().lstrip("/!# ").strip()
    return lowered.startswith(ALLOWED_DIRECTIVES)


def intersects(start, end, changed):
    """@param start: first line. @param end: last line. @param changed: changed lines."""
    return changed is None or any(start <= line <= end for line in changed)


def check_line_comments(path, lines, changed):
    """@param path: source path. @param lines: source lines. @param changed: changed lines."""
    findings = []
    suffix = path.suffix.lower()
    comments = [line_comment(line, suffix) for line in lines]
    index = 0
    while index < len(lines):
        comment = comments[index]
        if not comment or lines[index][:comment[0]].strip():
            index += 1
            continue
        end = index
        while end + 1 < len(lines):
            next_comment = comments[end + 1]
            if not next_comment or lines[end + 1][:next_comment[0]].strip():
                break
            end += 1
        if end - index + 1 > 2 and intersects(index + 1, end + 1, changed):
            findings.append(Finding(str(path), index + 1, "C001", "comment block exceeds two lines"))
        index = end + 1
    for number, comment in enumerate(comments, 1):
        if not comment or not intersects(number, number, changed):
            continue
        if number == 1 and lines[0].startswith("#!"):
            continue
        if comment[2] == "plain" and not allowed_directive(comment[3]):
            findings.append(Finding(str(path), number, "C002", "summary or explanatory plain comment is prohibited"))
    return findings


def check_block_comments(path, lines, changed):
    """@param path: source path. @param lines: source lines. @param changed: changed lines."""
    findings = []
    text = "\n".join(lines)
    for match in re.finditer(r"/\*.*?\*/", text, re.S):
        start = text.count("\n", 0, match.start()) + 1
        end = text.count("\n", 0, match.end()) + 1
        if end - start + 1 > 2 and intersects(start, end, changed):
            findings.append(Finding(str(path), start, "C001", "comment block exceeds two lines"))
    if path.suffix.lower() == ".py":
        for match in re.finditer(r'^\s*(?:"""|\'\'\').*?(?:"""|\'\'\')', text, re.S | re.M):
            start = text.count("\n", 0, match.start()) + 1
            end = text.count("\n", 0, match.end()) + 1
            if end - start + 1 > 2 and intersects(start, end, changed):
                findings.append(Finding(str(path), start, "C001", "docstring exceeds two lines"))
    return findings


def split_top_level(text):
    """@param text: parameter list without outer parentheses."""
    parts = []
    depth = {"(": 0, "[": 0, "{": 0, "<": 0}
    pairs = {")": "(", "]": "[", "}": "{", ">": "<"}
    start = 0
    for index, char in enumerate(text):
        if char in depth:
            depth[char] += 1
        elif char in pairs and depth[pairs[char]] > 0:
            depth[pairs[char]] -= 1
        elif char == "," and not any(depth.values()):
            parts.append(text[start:index])
            start = index + 1
    tail = text[start:].strip()
    if tail:
        parts.append(tail)
    return [part.strip() for part in parts if part.strip()]


def identifiers(text):
    """@param text: parameter pattern text."""
    return re.findall(r"[A-Za-z_$][\w$]*", text)


def parameter_names(params, suffix):
    """@param params: raw parameter list. @param suffix: lowercase file suffix."""
    names = []
    for part in split_top_level(params):
        value = re.sub(r"#\[[^\]]+\]", "", part).strip()
        value = re.split(r"\s=\s|=(?![=>])", value, maxsplit=1)[0].strip()
        if not value or value in {"self", "&self", "&mut self", "mut self", "cls", "this"}:
            continue
        if suffix == ".rs":
            pattern = value.split(":", 1)[0]
            found = [name for name in identifiers(pattern) if name not in {"mut", "ref", "self"}]
            names.extend(found[-1:] if pattern.strip() and pattern.strip()[0] not in "{(" else found)
        elif suffix == ".py":
            pattern = value.split(":", 1)[0].lstrip("*")
            found = identifiers(pattern)
            names.extend(found[:1])
        elif suffix in {".js", ".jsx", ".ts", ".tsx"}:
            pattern = value.split(":", 1)[0].rstrip("?").lstrip(".")
            found = identifiers(pattern)
            names.extend(found if pattern.strip()[:1] in {"{", "["} else found[:1])
        elif suffix == ".go":
            found = identifiers(value)
            if found and found[0] not in TYPE_WORDS and not value.startswith(("*", "[", "map", "chan", "func", "interface")):
                names.append(found[0])
        else:
            pattern = value.split(":", 1)[0]
            found = [name for name in identifiers(pattern) if name not in TYPE_WORDS]
            if found:
                names.append(found[-1])
    return [name for name in names if name not in KEYWORDS]


def balanced_end(lines, start, open_index):
    """@param lines: source lines. @param start: zero-based start. @param open_index: parenthesis index."""
    depth = 0
    for index in range(start, min(len(lines), start + 80)):
        segment = lines[index][open_index:] if index == start else lines[index]
        masked = mask_strings(segment)
        for offset, char in enumerate(masked):
            if char == "(":
                depth += 1
            elif char == ")":
                depth -= 1
                if depth == 0:
                    return index, offset + (open_index if index == start else 0)
    return None


def preceding_doc(lines, start, suffix):
    """@param lines: source lines. @param start: declaration line. @param suffix: file suffix."""
    index = start - 1
    while index >= 0 and re.match(r"\s*(#\[|@\w+|\[)", lines[index]):
        index -= 1
    collected = []
    while index >= 0:
        comment = line_comment(lines[index], suffix)
        block = lines[index].strip()
        if comment and not lines[index][:comment[0]].strip():
            collected.append((index + 1, lines[index]))
            index -= 1
        elif block.startswith(("*", "/**", "/*!", "<#")) or block.endswith("*/"):
            collected.append((index + 1, lines[index]))
            index -= 1
            if block.startswith(("/**", "/*!", "<#")):
                break
        else:
            break
    collected.reverse()
    if not collected:
        return "", None
    return "\n".join(text for _, text in collected), (collected[0][0], collected[-1][0])


def python_doc(lines, start):
    """@param lines: source lines. @param start: declaration line."""
    index = start + 1
    while index < len(lines) and not lines[index].strip():
        index += 1
    if index >= len(lines) or not lines[index].lstrip().startswith(('"""', "'''")):
        return "", None
    quote = lines[index].lstrip()[:3]
    collected = [lines[index]]
    if lines[index].count(quote) < 2:
        index += 1
        while index < len(lines):
            collected.append(lines[index])
            if quote in lines[index]:
                break
            index += 1
    return "\n".join(collected), (start + 2, start + 1 + len(collected))


def declaration_patterns(suffix):
    """@param suffix: lowercase file suffix."""
    if suffix == ".rs":
        return [re.compile(r"\bfn\s+([A-Za-z_]\w*)\s*(?:<[^>{}]*>)?\s*\(")]
    if suffix == ".py":
        return [re.compile(r"^\s*(?:async\s+)?def\s+([A-Za-z_]\w*)\s*\(")]
    if suffix == ".go":
        return [re.compile(r"^\s*func\s+(?:\([^)]*\)\s*)?([A-Za-z_]\w*)\s*\(")]
    if suffix in {".js", ".jsx", ".ts", ".tsx"}:
        return [
            re.compile(r"\bfunction\s*\*?\s*([A-Za-z_$][\w$]*)\s*(?:<[^>{}]*>)?\s*\("),
            re.compile(r"^\s*(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][\w$]*)\s*(?::[^=]+)?=\s*(?:async\s*)?(?:<[^>{}]*>)?\s*\("),
            re.compile(r"^\s*(?:public|private|protected|static|async|get|set)\s+(?:async\s+)?([A-Za-z_$][\w$]*)\s*\("),
        ]
    if suffix in {".sh", ".ps1"}:
        return [re.compile(r"^\s*(?:function\s+)?([A-Za-z_][\w-]*)\s*\(\s*\)\s*\{")]
    return [re.compile(r"^\s*(?:public|private|protected|static|final|virtual|override|async|inline|constexpr|[\w:<>\[\]]+)\s+([A-Za-z_]\w*)\s*\(")]


def find_functions(path, lines):
    """@param path: source path. @param lines: source lines."""
    suffix = path.suffix.lower()
    functions = []
    patterns = declaration_patterns(suffix)
    for index, line in enumerate(lines):
        for pattern in patterns:
            match = pattern.search(mask_strings(line))
            if not match or match.group(1) in KEYWORDS:
                continue
            if suffix in {".sh", ".ps1"}:
                body = "\n".join(lines[index:index + 200])
                positions = sorted({int(value) for value in re.findall(r"\$([1-9]\d*)", body)})
                params = [f"${value}" for value in positions]
                if suffix == ".ps1":
                    param_match = re.search(r"param\s*\((.*?)\)", body, re.S | re.I)
                    if param_match:
                        params = re.findall(r"\$([A-Za-z_]\w*)", param_match.group(1))
                doc, doc_range = preceding_doc(lines, index, suffix)
                functions.append((match.group(1), index + 1, index + 1, params, doc, doc_range))
                break
            open_index = line.find("(", match.start())
            end = balanced_end(lines, index, open_index)
            if not end:
                continue
            end_line, end_col = end
            signature = "\n".join(lines[index:end_line + 1])
            params_text = signature[signature.find("(", match.start()) + 1:]
            params_text = params_text[:params_text.rfind(")")] if ")" in params_text else params_text
            doc, doc_range = preceding_doc(lines, index, suffix)
            if suffix == ".py":
                py_doc, py_range = python_doc(lines, end_line)
                if py_doc:
                    doc, doc_range = py_doc, py_range
            functions.append((match.group(1), index + 1, end_line + 1, parameter_names(params_text, suffix), doc, doc_range))
            break
    return functions


def documented_params(doc):
    """@param doc: documentation comment text."""
    found = re.findall(r"@param\s+(?:\{[^}]+\}\s*)?\[?(\$?\d+|[A-Za-z_$][\w$-]*)", doc)
    return [name.split(".")[0] for name in found]


def check_functions(path, lines, changed):
    """@param path: source path. @param lines: source lines. @param changed: changed lines."""
    findings = []
    for name, start, end, params, doc, doc_range in find_functions(path, lines):
        doc_start, doc_end = doc_range or (start, end)
        if not intersects(min(start, doc_start), max(end, doc_end), changed):
            continue
        documented = documented_params(doc)
        for param in params:
            if param not in documented:
                findings.append(Finding(str(path), start, "C003", f"{name} missing @param {param}"))
        for param in documented:
            if param not in params:
                findings.append(Finding(str(path), start, "C004", f"{name} has unknown @param {param}"))
    return findings


def parse_diff(text):
    """@param text: unified diff text."""
    changed = {}
    current = None
    line_number = 0
    for line in text.splitlines():
        if line.startswith("+++ b/"):
            current = line[6:]
            changed.setdefault(current, set())
        elif line.startswith("+++ /dev/null"):
            current = None
        elif line.startswith("@@"):
            match = re.search(r"\+(\d+)", line)
            line_number = int(match.group(1)) if match else 0
        elif current and line.startswith("+") and not line.startswith("+++"):
            changed[current].add(line_number)
            line_number += 1
        elif current and not line.startswith("-"):
            line_number += 1
    return changed


def scan_file(path, changed):
    """@param path: source path. @param changed: changed lines or None."""
    lines = path.read_text(errors="ignore").splitlines()
    findings = check_line_comments(path, lines, changed)
    findings.extend(check_block_comments(path, lines, changed))
    findings.extend(check_functions(path, lines, changed))
    return sorted(set(findings), key=lambda item: (item.path, item.line, item.code, item.message))


def main(argv=None):
    """@param argv: optional command-line arguments."""
    args = parse_args(argv)
    findings = []
    if args.diff:
        root = Path(args.root)
        changed = parse_diff(Path(args.diff).read_text(errors="ignore"))
        source_changed = [name for name in changed if is_source(Path(name))]
        docs_changed = [name for name in changed if is_documentation(Path(name))]
        if source_changed and not docs_changed and not args.doc_impact_reason:
            findings.append(Finding(args.diff, 1, "C006", "code changed without documentation or approved no-impact reason"))
        for name, lines in changed.items():
            path = root / name
            if path.is_file() and is_source(path) and not SKIP_DIRS.intersection(Path(name).parts) and not excluded(path, args.exclude):
                findings.extend(scan_file(path, lines))
    else:
        for path in collect_paths(args.paths or ["."], args.exclude):
            findings.extend(scan_file(path, None))
    findings = sorted(set(findings), key=lambda item: (item.path, item.line, item.code, item.message))
    if args.json:
        print(json.dumps([asdict(item) for item in findings], indent=2))
    else:
        for item in findings:
            print(f"{item.path}:{item.line}: {item.code} {item.message}")
        print(f"findings={len(findings)}")
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main())
