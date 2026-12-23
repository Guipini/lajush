#!/usr/bin/env python3
"""@param argv: optional command-line arguments."""

import argparse
import ast
import bisect
import fnmatch
import functools
import html
import io
import json
import re
import sys
import tokenize
import unicodedata
from dataclasses import asdict, dataclass
from pathlib import Path


SOURCE_SUFFIXES = {
    ".astro", ".awk", ".bash", ".bat", ".bzl", ".c", ".cbl", ".cc", ".cfc",
    ".cfm", ".cjs", ".clj", ".cljs", ".cljc", ".cmd", ".cpp", ".cr", ".cs",
    ".css", ".cts", ".cu", ".cuh", ".d", ".dart", ".elm", ".erl", ".ets",
    ".ex", ".exs", ".fish", ".fs", ".fsi", ".fsx", ".go", ".gradle",
    ".groovy", ".h", ".hbs", ".hpp", ".hs", ".htm", ".html", ".inc", ".ini",
    ".java", ".jl", ".js", ".json5", ".jsonc", ".jsx", ".ksh", ".kt", ".kts",
    ".less", ".lhs", ".lua", ".luau", ".m", ".mjs", ".mm", ".mod", ".mts",
    ".nim", ".nix", ".pas", ".php", ".pl", ".pm", ".pp", ".properties",
    ".ps1", ".psd1", ".psm1", ".py", ".pyi", ".pyx", ".pxd", ".r", ".rb",
    ".res", ".resi", ".rpy", ".rs", ".sass", ".scala", ".sc", ".scss",
    ".sed", ".sh", ".sol", ".sql", ".svelte", ".swift", ".tf", ".tfvars",
    ".toml", ".ts", ".tsx", ".vb", ".vbs", ".vue", ".xml", ".yaml", ".yml",
    ".zig", ".zsh", ".cfg", ".cmake", ".conf", ".env", ".hcl", ".mk",
}
SUFFIX_ALIASES = {
    ".astro": ".js", ".awk": ".sh", ".bash": ".sh", ".bzl": ".sh",
    ".cfg": ".sh", ".cjs": ".js", ".cmake": ".sh", ".cmd": ".bat",
    ".conf": ".sh", ".cts": ".ts", ".elm": ".sql", ".env": ".sh",
    ".ets": ".ts", ".fish": ".sh", ".gradle": ".java", ".groovy": ".java",
    ".hcl": ".sh", ".hs": ".sql", ".ini": ".sh", ".jl": ".sh",
    ".json5": ".js", ".jsonc": ".js", ".ksh": ".sh", ".kts": ".java",
    ".lhs": ".sql", ".lua": ".sql", ".luau": ".sql", ".mk": ".sh",
    ".mjs": ".js", ".mts": ".ts", ".nix": ".sh", ".pl": ".sh", ".pm": ".sh",
    ".properties": ".sh", ".psd1": ".ps1", ".psm1": ".ps1", ".pxd": ".py",
    ".pyi": ".py", ".pyx": ".py", ".r": ".sh", ".rpy": ".py",
    ".scala": ".java", ".sc": ".java", ".sed": ".sh", ".sql": ".sql",
    ".svelte": ".js", ".tf": ".sh", ".tfvars": ".sh", ".vue": ".js",
    ".zsh": ".sh",
}
SPECIAL_SOURCE_NAMES = {
    ".dockerignore": ".sh", ".editorconfig": ".sh", ".envrc": ".sh",
    ".gitattributes": ".sh", ".gitignore": ".sh", "brewfile": ".rb",
    "build": ".sh", "build.bazel": ".sh", "cmakelists.txt": ".sh",
    "containerfile": ".sh", "dockerfile": ".sh", "gemfile": ".rb",
    "gnumakefile": ".sh", "jenkinsfile": ".java", "justfile": ".sh",
    "makefile": ".sh", "podfile": ".rb", "rakefile": ".rb",
    "vagrantfile": ".rb", "workspace": ".sh", "workspace.bazel": ".sh",
}
NON_SOURCE_SUFFIXES = {
    ".7z", ".a", ".aac", ".avi", ".bin", ".bz2", ".cer", ".class", ".crt", ".csv", ".dat", ".der",
    ".diff", ".dll", ".dylib", ".err", ".example", ".expected", ".flac",
    ".gif", ".golden", ".gz", ".ico", ".jar", ".jpeg", ".jpg", ".json",
    ".jsonl", ".lock", ".log", ".m4a", ".m4v", ".map", ".mkv", ".mov",
    ".mp3", ".mp4", ".o", ".obj", ".ogg", ".opus", ".out", ".patch", ".pdf", ".pem",
    ".png", ".probes", ".pyc", ".pyo", ".sample", ".snap", ".snapshot",
    ".so", ".svg", ".tar", ".tsv", ".wasm", ".wav", ".webm", ".webp", ".xz",
    ".zip",
}
DOC_SUFFIXES = {".adoc", ".md", ".mdc", ".mdx", ".rst", ".txt"}
DOC_BASENAMES = ("readme", "changelog", "contributing", "security", "support")
UNQUALIFIED_DOC_DIRS = {"build", "dist", "fixtures", "generated", "node_modules", "target", "vendor"}
SLASH_SUFFIXES = {
    ".c", ".cc", ".cpp", ".cs", ".dart", ".go", ".h", ".hpp", ".java", ".js",
    ".jsx", ".kt", ".php", ".rs", ".swift", ".ts", ".tsx",
}
HASH_SUFFIXES = {".ex", ".exs", ".ps1", ".py", ".rb", ".sh", ".toml", ".yaml", ".yml"}
DIRECTIVE_PATTERNS = tuple(re.compile(pattern) for pattern in (
    r"spdx-license-identifier:\s*\(?[a-z0-9.+-]+(\s+(and|or|with)\s+\(?[a-z0-9.+-]+\)?)*\)?$",
    r"spdx-filecopyrighttext:\s*copyright\s+(\(c\)\s*)?\d{4}([-\u2013,]\s*\d{4})?\s+(?:[\w&'()-]+[ ]?){1,2}\.?$",
    r"copyright\s+(\(c\)\s*)?\d{4}([-\u2013,]\s*\d{4})?\s+(?:[\w&'()-]+[ ]?){1,2}\.?$",
    r"copyright\s+(\(c\)\s*)?\d{4}([-\u2013,]\s*\d{4})?\s+(?:[\w&'()-]+[ ]?){0,2}(inc|ltd|llc|foundation|team|project|contributors|gmbh|s\.a\.|b\.v\.)\.?$",
    r"licensed under (the )?(mit|isc|unlicense|zlib|apache(?: license)?(?:,? version [\d.]+)?|bsd(?: [\d]-clause)?|gnu (?:lesser |affero )?general public license(?: v?[\d.]+)?|mozilla public license(?: [\d.]+)?|eclipse public license(?: [\d.]+)?|boost software license(?: [\d.]+)?)( license| licence)?\.?$",
    r"all rights reserved\.?$",
    r"@(param|throws|exception)\s+(\{(?:[^{}]|\{(?:[^{}]|\{[^{}]*\})*\})*\}\s*)?\[?\*{0,2}\$?([^\W\d_]\w*|_\w+|\d+|@|\*)(=[^\]]*)?\]?(?=[\s\-:=]|$)",
    r"@returns?\b",
    r"safety:\s*\S", r"go:generate\b.*$", r"go:embed\s+[\w./*?-]*[./*][\w./*?-]*(?:\s+[\w./*?-]*[./*][\w./*?-]*)*$", r"go:linkname\s+\w+(?:\s+[\w./]+)?$", r"go:(build|noinline|nosplit|uintptrescapes|systemstack|nowritebarrier|yeswritebarrier)$", r"go:build\b.*$", r"export\s+\w+$", r"line\s+[\w./-]+:\d+(?::\d+)?$",
    r"nolint(?::[a-z0-9_,-]+)?(?:\s+//\s+\S.*)?$", r"eslint-(disable|enable)(?:-next-line|-line)?(?:\s+[a-z0-9@/_-]+(?:\s*,\s*[a-z0-9@/_-]+)*)?(?:\s+--\s+\S.*)?$",
    r"@ts-(expect-error|ignore|nocheck)(?:\s+--\s+\S.*)?$", r"ruff:\s*noqa(?:\s*:\s*[a-z]+\d+(?:\s*,\s*[a-z]+\d+)*)?$",
    r"type:\s*ignore(?:\[[a-z0-9, -]+\])?$", r"noqa(?::\s*[a-z]+\d+(?:\s*,\s*[a-z]+\d+)*)?$",
    r"shellcheck\s+(disable|source|shell)=[a-z0-9_./,-]+(?:\s+#\s+\S.*)?$",
    r"code generated (?:by [\w./-]+ )?(?:;|\.)? ?do not edit\.?$", r"generated by [\w./-]+(?:;|\.)? do not edit\.?$",
    r"(todo|fixme)(\(#\d+\)|:\s*#\d+)(?::\s*\S.*)?$",
    r"(encoding|coding)[:=]\s*[\w-]+$", r"fmt:\s*(off|on|skip)$", r"pylint:\s*(disable|enable)=[a-z0-9_,-]+$",
))
KEYWORDS = {
    "async", "catch", "defer", "else", "go", "return", "switch", "with",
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


def normalized_name(path):
    """@param path: candidate file path."""
    return path.name.rstrip(" \t.").lower()


def path_suffix(path):
    """@param path: candidate file path."""
    name = normalized_name(path)
    if name in SPECIAL_SOURCE_NAMES:
        return SPECIAL_SOURCE_NAMES[name]
    match = re.search(r"(\.[^\W\d_][\w+-]*)$", name)
    return match.group(1) if match else ""


def canonical_suffix(path):
    """@param path: candidate file path."""
    name = normalized_name(path)
    if name in SPECIAL_SOURCE_NAMES:
        return SPECIAL_SOURCE_NAMES[name]
    components = ["." + part for part in name.split(".") if part]
    ordered = components[-1:] + components[:-1] if len(components) > 1 else components
    for component in ordered:
        if component in SOURCE_SUFFIXES:
            return SUFFIX_ALIASES.get(component, component)
        for source in SOURCE_SUFFIXES:
            if component.startswith(source) and component[len(source):] and ord(component[len(source)]) > 127:
                return SUFFIX_ALIASES.get(source, source)
    suffix = path_suffix(path)
    if suffix:
        return SUFFIX_ALIASES.get(suffix, suffix)
    if path.is_file():
        try:
            first = _split_lines(path.read_text(errors="ignore"))[0]
        except (IndexError, OSError):
            return suffix
        if re.search(r"\bpython[\d.]*\b", first):
            return ".py"
        if re.search(r"\b(?:node|deno|bun)\b", first):
            return ".js"
        if re.search(r"\b(?:pwsh|powershell)\b", first):
            return ".ps1"
        if re.search(r"\bruby\b", first):
            return ".rb"
        if re.search(r"\bphp\b", first):
            return ".php"
        if re.search(r"\bperl\b", first):
            return ".sh"
    return ".sh"


def is_source(path):
    """@param path: candidate file path."""
    name = normalized_name(path)
    if name in SPECIAL_SOURCE_NAMES:
        return True
    suffix = path_suffix(path)
    parts = ["." + part for part in name.split(".") if part]
    if any(part in SOURCE_SUFFIXES or any(part.startswith(src) and part[len(src):] and ord(part[len(src)]) > 127 for src in SOURCE_SUFFIXES) for part in parts):
        return True
    if suffix in DOC_SUFFIXES or suffix in NON_SOURCE_SUFFIXES:
        if path.is_file():
            try:
                first = _split_lines(path.read_text(errors="ignore").lstrip("\ufeff"))[0]
            except (IndexError, OSError):
                return False
            return first.startswith("#!")
        return False
    if suffix:
        return True
    if name.startswith(".") and len(name) > 1 and name != ".ds_store":
        return True
    if not path.is_file():
        return False
    try:
        first = _split_lines(path.read_text(errors="ignore"))[0]
    except (IndexError, OSError):
        return False
    return bool(re.match(r"#!.*\b(?:ba|z|k)?sh\b|#!.*\bpython[\d.]*\b|#!.*\b(?:node|deno|bun|pwsh|powershell)\b|#!.*\bruby\b|#!.*\bperl\b|#!.*\bphp\b", first))


def is_documentation(path, patterns=()):
    """@param path: changed file path. @param patterns: exclusion globs."""
    if excluded(path, patterns):
        return False
    parts = [part.lower() for part in path.parts]
    if UNQUALIFIED_DOC_DIRS.intersection(parts):
        return False
    name = normalized_name(path)
    components = ["." + part for part in name.split(".") if part]
    if any(part in SOURCE_SUFFIXES for part in components[:-1]):
        return False
    suffix = path_suffix(path)
    stem = name[:-len(suffix)] if suffix else name
    if "generated" in stem:
        return False
    qualified_dir = len(parts) == 1 or parts[0] in {"docs", "documentation", ".github"} or (len(parts) == 3 and parts[0] == "crates")
    if qualified_dir and (stem in DOC_BASENAMES or any(stem.startswith(base + "-") or stem.startswith(base + "_") for base in DOC_BASENAMES)):
        return suffix in DOC_SUFFIXES
    if parts and parts[0] in {"docs", "documentation"}:
        return suffix in DOC_SUFFIXES
    return False


def excluded(path, patterns):
    """@param path: candidate path. @param patterns: exclusion globs."""
    text = path.as_posix()
    return any(fnmatch.fnmatch(text, pattern) or fnmatch.fnmatch(text, pattern.rstrip("/") + "/*") for pattern in patterns)


def collect_paths(paths, patterns):
    """@param paths: input files or directories. @param patterns: exclusion globs."""
    found = []
    for raw in paths:
        path = Path(raw)
        if path.is_dir():
            for child in sorted(path.rglob("*")):
                if child.is_file() and ".git" not in child.parts and is_source(child) and not excluded(child, patterns):
                    found.append(child)
        elif path.is_file() and is_source(path) and not excluded(path, patterns):
            found.append(path)
    return found


def raw_string(line, index):
    """The start of a Rust raw string, in which a backslash is a character like any other: `r"\\"` is whole. @param line: source line. @param index: where it may start."""
    if index and (line[index - 1].isalnum() or line[index - 1] == "_"):
        return None
    return re.compile(r'(?:br|cr|r)(#*)"').match(line, index)


def mask_strings(line, suffix=""):
    """@param line: source line. @param suffix: lowercase file suffix."""
    chars = list(line)
    quote = None
    escaped = False
    single_is_string = suffix in {".js", ".jsx", ".php", ".ps1", ".py", ".rb", ".sh", ".toml", ".ts", ".tsx", ".yaml", ".yml"}
    index = 0
    while index < len(chars):
        char = chars[index]
        if not quote and suffix in {".js", ".jsx", ".ts", ".tsx"} and char == "/" and not line.startswith(("//", "/*"), index):
            previous = line[:index].rstrip()
            if not previous or previous[-1] in "=(:,[!&|?{};+-*%<>^~" or re.search(r"\b(return|typeof|case|in|of)$", previous):
                stop = index + 1
                in_class = False
                while stop < len(line):
                    if line[stop] == "\\":
                        stop += 2
                        continue
                    if line[stop] == "[":
                        in_class = True
                    elif line[stop] == "]":
                        in_class = False
                    elif line[stop] == "/" and not in_class:
                        stop += 1
                        break
                    stop += 1
                else:
                    stop = index + 1
                if stop > index + 1:
                    while stop < len(line) and line[stop].isalpha():
                        stop += 1
                    chars[index:stop] = " " * (stop - index)
                    index = stop
                    continue
        raw = raw_string(line, index) if suffix == ".rs" and not quote else None
        if raw:
            end = line.find('"' + raw.group(1), raw.end())
            stop = len(line) if end < 0 else end + 1 + len(raw.group(1))
            chars[index:stop] = " " * (stop - index)
            index = stop
            continue
        if quote:
            if escaped:
                escaped = False
            elif char == "\\" and not (quote == "'" and suffix in {".ps1", ".sh"}):
                escaped = True
            elif char == quote:
                if quote == "'" and suffix == ".ps1" and line[index + 1:index + 2] == "'":
                    escaped = True
                else:
                    quote = None
            chars[index] = " "
        elif char in {'"', "`"} or (
            char == "'" and (single_is_string or re.match(r"'(\\.|[^'\\])'", line[index:]))
        ):
            quote = char
            chars[index] = " "
        index += 1
    return "".join(chars)


def mask_multiline(lines, suffix):
    """@param lines: source lines. @param suffix: lowercase file suffix."""
    masked = []
    heredocs = []
    terminator = None
    is_raw = False
    in_block = False
    for line in lines:
        if heredocs:
            masked.append(" " * len(line))
            if line.strip().lstrip("-").strip().rstrip(";") == heredocs[0]:
                heredocs.pop(0)
            continue
        chars = list(line)
        index = 0
        while index < len(line):
            if terminator:
                end = line.find(terminator, index)
                if suffix in {".rs", ".sh"} and terminator == '"' and not is_raw:
                    end = -1
                    probe = index
                    while probe < len(line):
                        if line[probe] == "\\":
                            probe += 2
                        elif line[probe] == '"':
                            end = probe
                            break
                        else:
                            probe += 1
                stop = len(line) if end < 0 else end + len(terminator)
                chars[index:stop] = " " * (stop - index)
                index = stop
                if end >= 0:
                    terminator = None
                continue
            if in_block:
                end = line.find("*/", index)
                if end < 0:
                    break
                index = end + 2
                in_block = False
                continue
            if suffix not in HASH_SUFFIXES and line.startswith("//", index):
                break
            if suffix in HASH_SUFFIXES and line[index] == "#":
                break
            if line.startswith("/*", index) and suffix not in {".py", ".sh"}:
                in_block = True
                index += 2
                continue
            raw = raw_string(line, index) if suffix == ".rs" else None
            triple = line[index:index + 3] if suffix in {".py", ".java", ".kt", ".swift", ".toml"} and line[index:index + 3] in {'"""', "'''"} else None
            if suffix == ".cs" and line.startswith('@"', index):
                triple = '"'
            if raw or triple or (line[index] == "`" and suffix in {".go", ".js", ".jsx", ".ts", ".tsx"}):
                token = raw.group(0) if raw else ('@"' if suffix == ".cs" and triple == '"' else triple or "`")
                terminator = '"' + raw.group(1) if raw else triple or "`"
                end = line.find(terminator, index + len(token))
                stop = len(line) if end < 0 else end + len(terminator)
                chars[index:stop] = " " * (stop - index)
                index = stop
                is_raw = raw is not None
                if end >= 0:
                    terminator = None
                continue
            if suffix in {".js", ".jsx", ".ts", ".tsx"} and line[index] == "/" and not line.startswith(("//", "/*"), index):
                previous = "".join(chars[:index]).rstrip()
                if not previous or previous[-1] in "=(:,[!&|?{};+-*%<>^~" or re.search(r"\b(return|typeof|case|in|of)$", previous):
                    stop = index + 1
                    in_class = False
                    while stop < len(line):
                        if line[stop] == "\\":
                            stop += 2
                            continue
                        if line[stop] == "[":
                            in_class = True
                        elif line[stop] == "]":
                            in_class = False
                        elif line[stop] == "/" and not in_class:
                            stop += 1
                            break
                        stop += 1
                    if stop > index + 1 and stop <= len(line):
                        while stop < len(line) and line[stop].isalpha():
                            stop += 1
                        chars[index:stop] = " " * (stop - index)
                        index = stop
                        continue
            single_string = suffix in {".js", ".jsx", ".php", ".ps1", ".py", ".rb", ".sh", ".toml", ".ts", ".tsx", ".yaml", ".yml"}
            if line[index] in {'"', "`"} or (
                line[index] == "'" and (single_string or re.match(r"'(\\.|[^'\\])'", line[index:]))
            ):
                quote = line[index]
                stop = index + 1
                closed = False
                while stop < len(line):
                    if line[stop] == "\\" and not (quote == "'" and suffix in {".ps1", ".sh"}):
                        stop += 2
                    elif line[stop] == quote:
                        stop += 1
                        closed = True
                        break
                    else:
                        stop += 1
                chars[index:stop] = " " * (stop - index)
                if suffix in {".sh", ".rs"} and quote == '"' and not closed:
                    terminator = quote
                    is_raw = False
                elif suffix == ".sh" and quote == "'" and not closed:
                    terminator = quote
                index = stop
                continue
            index += 1
        result = "".join(chars)
        if suffix in {".php", ".rb"} and not terminator:
            pattern = r"<<<['\"]?(\w+)['\"]?" if suffix == ".php" else r"<<[-~]?(['\"]?)(\w+)\1"
            for match in re.finditer(pattern, result):
                heredocs.append(match.group(1) if suffix == ".php" else match.group(2))
        if suffix == ".sh" and not terminator:
            comment = line_comment(line, suffix)
            code = line[:comment[0]] if comment else line
            arithmetic = [span.span() for span in re.finditer(r"\$\(\(.*?\)\)|\(\(.*?\)\)", result)]
            for match in re.finditer(r"(?<!<)<<(-?)\s*(['\"]?)([A-Za-z_][\w.+-]*)\2", code):
                if any(start <= match.start() < end for start, end in arithmetic):
                    continue
                if code[match.start():match.start() + 3] != "<<<" and result[match.start():match.start() + 2] == "<<":
                    heredocs.append(match.group(3))
        masked.append(result)
    return masked


def mask_python_strings(lines):
    """@param lines: Python source lines."""
    text = "\n".join(lines) + "\n"
    chars = list(text)
    offsets = [0]
    for line in lines:
        offsets.append(offsets[-1] + len(line) + 1)
    try:
        tokens = tokenize.generate_tokens(io.StringIO(text).readline)
        for token in tokens:
            if token.type == tokenize.STRING or token.type == getattr(tokenize, "FSTRING_MIDDLE", -1):
                start = offsets[token.start[0] - 1] + token.start[1]
                end = offsets[token.end[0] - 1] + token.end[1]
                for index in range(start, min(end, len(chars))):
                    if chars[index] != "\n":
                        chars[index] = " "
    except (IndentationError, SyntaxError, tokenize.TokenError):
        return mask_multiline(lines, ".py")
    return _split_lines("".join(chars))


def mask_block_comments(lines, suffix):
    """@param lines: string-masked lines. @param suffix: lowercase file suffix."""
    if suffix in HASH_SUFFIXES or suffix in {".bat", ".html", ".sql"}:
        return list(lines)
    masked = []
    depth = 0
    for line in lines:
        chars = list(line)
        index = 0
        while index < len(line):
            if depth:
                if suffix == ".rs" and line.startswith("/*", index):
                    depth += 1
                    chars[index:index + 2] = "  "
                    index += 2
                elif line.startswith("*/", index):
                    depth -= 1
                    chars[index:index + 2] = "  "
                    index += 2
                else:
                    chars[index] = " "
                    index += 1
            elif line.startswith("/*", index):
                depth = 1
                chars[index:index + 2] = "  "
                index += 2
            elif line.startswith("//", index):
                break
            else:
                index += 1
        masked.append("".join(chars))
    return masked


def mask_line_comments(lines, suffix):
    """@param lines: code lines. @param suffix: lowercase file suffix."""
    masked = []
    for line in lines:
        comment = line_comment(line, suffix)
        masked.append(line[:comment[0]] + " " * (len(line) - comment[0]) if comment else line)
    return masked


def mask_comments(lines, suffix):
    """@param lines: source lines. @param suffix: lowercase file suffix."""
    guide = mask_multiline(lines, suffix)
    code = mask_line_comments(mask_block_comments(guide, suffix), suffix)
    return ["".join(" " if shown != " " and hidden == " " else char for char, shown, hidden in zip(line, shown_line, hidden_line)) for line, shown_line, hidden_line in zip(lines, guide, code)]


def line_comment(line, suffix):
    """@param line: source line. @param suffix: lowercase file suffix."""
    masked = mask_strings(line, suffix)
    if suffix == ".bat":
        masked = masked.lower()
    markers = ["//"]
    if suffix in HASH_SUFFIXES:
        markers = ["#"]
    elif suffix == ".php":
        markers = ["//", "#"]
    elif suffix == ".sql":
        markers = ["--"]
    elif suffix == ".erl":
        markers = ["%"]
    elif suffix in {".clj", ".cljs", ".cljc"}:
        markers = [";"]
    elif suffix == ".html":
        markers = ["<!--"]
    elif suffix == ".bat":
        markers = ["::", "rem "]
    elif suffix == ".css":
        markers = []
    elif suffix not in SOURCE_SUFFIXES and suffix not in {".c", ".cc", ".cpp", ".cs", ".go", ".h", ".hpp", ".java", ".js", ".jsx", ".kt", ".php", ".rs", ".swift", ".ts", ".tsx"}:
        markers = ["//", "#", "--", "%", ";"]
    for marker in markers:
        start = masked.find(marker)
        while start >= 0:
            before = masked[:start]
            if marker == "#" and before.strip() and (
                before.endswith(("$", "${")) or before[-1] not in " \t;&|(){}"
            ):
                start = masked.find(marker, start + len(marker))
                continue
            if marker == "//" and start > 0 and masked[start - 1] == ":":
                start = masked.find(marker, start + len(marker))
                continue
            content = line[start + len(marker):].strip()
            kind = "plain"
            if suffix == ".rs" and not before.strip() and marker == "//" and re.match(r"/[^/\s]|/\s|/$", content):
                kind = "doc"
            elif suffix == ".rs" and not before.strip() and marker == "//" and content.startswith("!"):
                kind = "doc"
            return start, marker, kind, content
    return None


def allowed_directive(content):
    """@param content: comment text after its marker."""
    lowered = content.lower().lstrip("/!# ").strip()
    return any(pattern.match(lowered) for pattern in DIRECTIVE_PATTERNS)


def intersects(start, end, changed):
    """@param start: first line. @param end: last line. @param changed: changed lines."""
    return changed is None or any(start <= line <= end for line in changed)


def check_line_comments(path, lines, changed):
    """@param path: source path. @param lines: source lines. @param changed: changed lines."""
    findings = []
    suffix = canonical_suffix(path)
    comments = [line_comment(line, suffix) for line in lines]
    index = 0
    while index < len(lines):
        comment = comments[index]
        if index == 0 and lines[0].startswith("#!"):
            index += 1
            continue
        def comment_only(position):
            """@param position: line index."""
            stripped = lines[position].strip()
            if suffix == ".rs" and re.match(r"(?://[/!]|/\*|\*(?:\s|$)|#\s*!?\s*\[)", stripped):
                return False
            item = comments[position]
            if item and not lines[position][:item[0]].strip():
                return True
            return bool(re.fullmatch(r"/\*.*\*/", stripped) or re.match(r"(?:/\*\*|/\*!|\*(?:\s|$)|#\[(?:doc|cfg_attr\([^]]*doc\s*=))", stripped))
        if not comment_only(index):
            index += 1
            continue
        end = index
        comment_count = 1
        while end + 1 < len(lines):
            if comment_only(end + 1):
                end += 1
                comment_count += 1
                if "/**" in lines[end] and "*/" not in lines[end]:
                    while end + 1 < len(lines) and "*/" not in lines[end]:
                        end += 1
                        comment_count += 1
            elif not lines[end + 1].strip():
                probe = end + 1
                while probe < len(lines) and not lines[probe].strip():
                    probe += 1
                if probe < len(lines) and comment_only(probe):
                    end = probe
                    comment_count += 1
                else:
                    break
            elif re.match(r"\s*(#\[|@\w+)", lines[end + 1]):
                probe = end + 1
                while probe < len(lines) and (re.match(r"\s*(#\[|@\w+|\w+\s*[,)]|\])", lines[probe]) or (probe > end + 1 and not comment_only(probe))):
                    if lines[probe].strip().endswith(")]"):
                        probe += 1
                        break
                    probe += 1
                if probe < len(lines) and comment_only(probe):
                    end = probe
                    comment_count += 1
                else:
                    break
            else:
                break
        if comment_count > 2 and intersects(index + 1, end + 1, changed):
            findings.append(Finding(str(path), index + 1, "C001", "comment block exceeds two lines"))
        index = end + 1
    for number, comment in enumerate(comments, 1):
        if not comment or not intersects(number, number, changed):
            continue
        if number == 1 and lines[0].startswith("#!"):
            continue
        if comment[2] != "plain":
            continue
        content = comment[3].lower().lstrip("/!# ").strip()
        allowed = allowed_directive(comment[3]) or lines[number - 1][comment[0]:comment[0] + 3] in {"///", "//!"} and bool(lines[number - 1][:comment[0]].strip())
        if allowed and content.startswith("go:generate"):
            allowed = bool(re.search(r"(\s-|/|\.go\b|=)", content))
        if allowed and re.match(r"@returns?\b", content):
            probe = number
            while probe < len(lines) and comments[probe] and not lines[probe][:comments[probe][0]].strip():
                probe += 1
            following = lines[probe] if probe < len(lines) else ""
            allowed = not re.match(r"\s*(if|while|for|switch|catch|match)\b", following) and bool(re.search(r"\b(func|def|fn|function|lambda)\b|^\s*[\w.-]+\s*\(\s*\)\s*\{|^\s*(?:abstract\s+)?\w+\s*\([^)]*\)\s*(?:\{|:[^;{]+;|[\w*\[\].,() ]+$)|=\s*(?:async\s*)?(?:\([^)]*\)\s*=>|\w+\s*=>|func|function|lambda|\|)|=>", following))
        if allowed and re.match(r"@(param|throws|exception)\b", content):
            probe = number
            while probe < len(lines) and comments[probe] and not lines[probe][:comments[probe][0]].strip():
                probe += 1
            while probe < len(lines) and re.match(r"\s*(#\[|@\w+)", lines[probe]) and (mask_strings(lines[probe]).rstrip().endswith("]") or mask_strings(lines[probe]).count("[") > mask_strings(lines[probe]).count("]")):
                depth = mask_strings(lines[probe]).count("[") - mask_strings(lines[probe]).count("]")
                probe += 1
                while depth > 0 and probe < len(lines):
                    depth += mask_strings(lines[probe]).count("[") - mask_strings(lines[probe]).count("]")
                    if depth <= 0 and re.search(r"\]\s*\S", mask_strings(lines[probe])):
                        break
                    probe += 1
                if depth < 0:
                    probe -= 1
                    break
            following = lines[probe] if probe < len(lines) else ""
            allowed = not re.match(r"\s*(if|while|for|switch|catch|match)\b", following) and bool(re.search(
                r"\b(func|def|fn|function)\b|^\s*[\w.-]+\s*\(\s*\)|^\s*(?:abstract\s+)?\w+\s*\([^)]*\)\s*(?:\{|:[^;{]+;|[\w*\[\].,() ]+$)|=\s*(?:async\s*)?(?:func|function|fn|\(|\|)|=>|lambda\b|\btype\s+\w+\s*(?:=|\[)|^\s*(?:export\s+)?(?:const|let|var)\s+\w+\s*(?::[^=]+)?=\s*(?:async\s*)?(?:function|func|\(|\w+\s*=>)",
                following,
            ))
        if allowed and content.startswith("spdx-license-identifier:"):
            tokens = re.findall(r"[A-Za-z0-9.+-]+", content.split(":", 1)[1])
            known = {"mit", "apache-2.0", "bsd-2-clause", "bsd-3-clause", "gpl-2.0", "gpl-3.0", "lgpl-2.1", "lgpl-3.0", "agpl-3.0", "mpl-2.0", "isc", "unlicense", "zlib", "epl-2.0", "eupl-1.2", "cc0-1.0", "bsl-1.0", "and", "or", "with", "classpath-exception-2.0", "llvm-exception", "openssl-exception", "gpl-2.0-only", "gpl-3.0-only", "gpl-2.0-or-later", "gpl-3.0-or-later", "lgpl-2.1-only", "lgpl-3.0-only", "agpl-3.0-only", "bsd-3-clause-clear", "apache-1.1", "artistic-2.0", "python-2.0", "psf-2.0"}
            allowed = bool(tokens) and all(token.lower() in known or token.lower().startswith("licenseref-") for token in tokens)
        if re.match(r"@param\b", content):
            probe = number
            while probe < len(lines) and comments[probe] and not lines[probe][:comments[probe][0]].strip():
                probe += 1
            following = "\n".join(lines[probe:probe + 6])
            if re.search(r"\binterface\s*\{", following):
                param = re.search(r"@param\s+(\w+)", content)
                allowed = bool(param and re.search(r"\b" + param.group(1) + r"\b[^)]*\)", following))
        if allowed and content.startswith("go:build"):
            tags = re.findall(r"[a-z0-9_]+", content[len("go:build"):])
            known = {"linux", "windows", "darwin", "freebsd", "openbsd", "netbsd", "dragonfly", "solaris", "illumos", "aix", "android", "ios", "js", "wasip1", "plan9", "amd64", "arm64", "arm", "386", "ppc64", "ppc64le", "s390x", "mips", "mipsle", "mips64", "mips64le", "riscv64", "loong64", "wasm", "unix", "ignore", "cgo", "race", "msan", "asan"}
            unknown = [tag for tag in tags if tag not in known and not re.fullmatch(r"go\d+\.\d+", tag)]
            allowed = bool(tags) and len(unknown) <= 1
        if allowed and re.match(r"@throws\b", content):
            probe = number
            while probe < len(lines) and comments[probe] and not lines[probe][:comments[probe][0]].strip():
                probe += 1
            following = "\n".join(lines[probe:probe + 6])
            allowed = bool(re.search(r"\b(throws|throw|raise|raises)\b", following))
        if allowed and content.startswith("safety:"):
            following = "\n".join(lines[number:number + 4])
            allowed = "unsafe" in following
        if suffix == ".rs" and re.match(r"@(param|returns?|throws|exception)\b", content) and not (comment[3].startswith("/") and not comment[3].startswith("//")):
            allowed = rust_binds_closure(lines, number)
        if not allowed:
            findings.append(Finding(str(path), number, "C002", "summary or explanatory plain comment is prohibited"))
    return findings


def blank_match(match):
    """@param match: raw string match."""
    return re.sub(r"[^\n]", " ", match.group(0))


def raw_body(match):
    """@param match: raw string match."""
    return match.group(2).replace("\\n", " ")


def rust_string_end(text, start):
    """@param text: Rust source. @param start: literal start offset."""
    raw = re.match(r"(?:br|r)(#+)\"", text[start:])
    if raw:
        terminator = "\"" + raw.group(1)
        end = text.find(terminator, start + len(raw.group(0)))
        return len(text) if end < 0 else end + len(terminator)
    if re.match(r"(?:br|r)\"", text[start:]):
        end = text.find("\"", start + (3 if text.startswith("br\"", start) else 2))
        return len(text) if end < 0 else end + 1
    quote = start + 1 if text[start:start + 2] in {"b\"", "c\""} else start
    if quote < len(text) and text[quote] == "\"":
        index = quote + 1
        while index < len(text):
            if text[index] == "\\":
                index += 2
            elif text[index] == "\"":
                return index + 1
            else:
                index += 1
        return len(text)
    char = re.match(r"b?'(?:\\u\{[0-9a-fA-F_]+\}|\\.|[^'\\])'", text[start:], re.S)
    return start + len(char.group(0)) if char else None


def rust_block_end(text, start):
    """@param text: Rust source. @param start: block comment start offset."""
    depth = 1
    index = start + 2
    while index < len(text) and depth:
        if text.startswith("/*", index):
            depth += 1
            index += 2
        elif text.startswith("*/", index):
            depth -= 1
            index += 2
        else:
            index += 1
    return index


def rust_attribute_end(text, start):
    """@param text: Rust source. @param start: attribute start offset."""
    opener = re.match(r"#\s*(!)?\s*\[", text[start:])
    if not opener:
        return None
    depth = 0
    index = start + opener.end() - 1
    while index < len(text):
        if text.startswith("//", index):
            stop = text.find("\n", index)
            index = len(text) if stop < 0 else stop
        elif text.startswith("/*", index):
            index = rust_block_end(text, index)
        elif rust_string_end(text, index):
            index = rust_string_end(text, index)
        elif text[index] == "[":
            depth += 1
            index += 1
        elif text[index] == "]":
            depth -= 1
            index += 1
            if depth == 0:
                return index, bool(opener.group(1))
        else:
            index += 1
    return len(text), bool(opener.group(1))


def rust_top_level_ranges(skeleton, start, end):
    """@param skeleton: masked attribute source. @param start: range start. @param end: range end."""
    ranges = []
    depth = 0
    part = start
    for index in range(start, end):
        if skeleton[index] in "([{":
            depth += 1
        elif skeleton[index] in ")]}":
            depth -= 1
        elif skeleton[index] == "," and depth == 0:
            ranges.append((part, index))
            part = index + 1
    ranges.append((part, end))
    return ranges


def rust_doc_value(attribute, skeleton, start, end, path=None):
    """@param attribute: attribute source. @param skeleton: masked attribute source. @param start: value start. @param end: value end. @param path: source path."""
    value = attribute[start:end]
    value_skeleton = skeleton[start:end]
    if re.match(r"\s*include_str\s*!\s*\(", value_skeleton):
        strings = re.findall(r'"((?:[^"\\]|\\.)*)"', value, re.S)
        if path is None or not strings:
            return ""
        target = path.parent / strings[0]
        return target.read_text(errors="ignore") if target.is_file() else ""
    parts = []
    index = 0
    while index < len(value):
        if value.startswith("//", index):
            stop = value.find("\n", index)
            index = len(value) if stop < 0 else stop
            continue
        if value.startswith("/*", index):
            index = rust_block_end(value, index)
            continue
        stop = rust_string_end(value, index)
        if not stop:
            index += 1
            continue
        literal = value[index:stop]
        raw = re.match(r"(?:br|r)(#*)\"(.*)\"\1$", literal, re.S)
        if raw:
            parts.append(raw.group(2))
        elif literal.startswith("\"") or literal[1:2] == "\"":
            body = literal[literal.find("\"") + 1:-1]
            decoded = []
            cursor = 0
            while cursor < len(body):
                if body[cursor] != "\\" or cursor + 1 >= len(body):
                    decoded.append(body[cursor])
                    cursor += 1
                    continue
                escaped = body[cursor + 1]
                if escaped == "\n":
                    cursor += 2
                    while cursor < len(body) and body[cursor] in " \t":
                        cursor += 1
                elif escaped == "n":
                    decoded.append("\n")
                    cursor += 2
                elif escaped == "x" and re.match(r"[0-9a-fA-F]{2}", body[cursor + 2:cursor + 4]):
                    decoded.append(chr(int(body[cursor + 2:cursor + 4], 16)))
                    cursor += 4
                elif escaped == "u" and re.match(r"\{[0-9a-fA-F_]+\}", body[cursor + 2:]):
                    digits = re.match(r"\{([0-9a-fA-F_]+)\}", body[cursor + 2:]).group(1).replace("_", "")
                    decoded.append(chr(int(digits, 16)) if int(digits, 16) <= 0x10FFFF else " ")
                    cursor += 2 + len(re.match(r"\{[0-9a-fA-F_]+\}", body[cursor + 2:]).group(0))
                else:
                    decoded.append(escaped)
                    cursor += 2
            parts.append("".join(decoded))
        index = stop
    return "".join(parts)


def rust_doc_list(attribute, skeleton, start, end, path=None):
    """@param attribute: attribute source. @param skeleton: masked attribute source. @param start: list start. @param end: list end. @param path: source path."""
    contents = []
    for part_start, part_end in rust_top_level_ranges(skeleton, start, end):
        position = part_start + len(skeleton[part_start:part_end]) - len(skeleton[part_start:part_end].lstrip())
        if re.match(r"doc(?![\w])\s*=", skeleton[position:part_end]):
            equals = skeleton.find("=", position, part_end)
            contents.append(rust_doc_value(attribute, skeleton, equals + 1, part_end, path))
        elif re.match(r"cfg_attr(?![\w])\s*\(", skeleton[position:part_end]):
            paren = skeleton.find("(", position, part_end)
            depth = 0
            close = part_end
            for index in range(paren, part_end):
                if skeleton[index] in "([{":
                    depth += 1
                elif skeleton[index] in ")]}":
                    depth -= 1
                    if depth == 0:
                        close = index
                        break
            for arg_start, arg_end in rust_top_level_ranges(skeleton, paren + 1, close)[1:]:
                contents.extend(rust_doc_list(attribute, skeleton, arg_start, arg_end, path))
    return contents


def rust_doc_attribute(text, start, end, inner, path=None):
    """@param text: Rust source. @param start: attribute start. @param end: attribute end. @param inner: inner attribute flag. @param path: source path."""
    attribute = text[start:end]
    skeleton_chars = list(rust_strip_comments(attribute))
    index = 0
    while index < len(skeleton_chars):
        stop = rust_string_end("".join(skeleton_chars), index)
        if stop:
            for position in range(index, stop):
                if skeleton_chars[position] != "\n":
                    skeleton_chars[position] = " "
            index = stop
        else:
            index += 1
    skeleton = "".join(skeleton_chars)
    opening = skeleton.find("[")
    closing = skeleton.rfind("]")
    if opening < 0 or closing <= opening:
        return None
    inside_start = opening + 1
    position = inside_start + len(skeleton[inside_start:closing]) - len(skeleton[inside_start:closing].lstrip())
    if re.match(r"doc(?![\w])\s*=", skeleton[position:closing]):
        equals = skeleton.find("=", position, closing)
        contents = [rust_doc_value(attribute, skeleton, equals + 1, closing, path)]
    elif re.match(r"cfg_attr(?![\w])\s*\(", skeleton[position:closing]):
        contents = rust_doc_list(attribute, skeleton, position, closing, path)
    else:
        return None
    if not contents:
        return None
    content = "\n".join(contents)
    return content, sum(part.count("\n") + 1 for part in contents)

def rust_doc_tokens(text, path=None):
    """@param text: Rust source. @param path: source path."""
    tokens = []
    index = 0
    while index < len(text):
        if text[index].isspace():
            index += 1
        elif text.startswith("//", index):
            stop = text.find("\n", index)
            stop = len(text) if stop < 0 else stop
            kind = "inner_doc" if text.startswith("//!", index) else "outer_doc" if text.startswith("///", index) and not text.startswith("////", index) else "plain_comment"
            tokens.append((kind, index, stop, 1, text[index:stop]))
            index = stop
        elif text.startswith("/*", index):
            stop = rust_block_end(text, index)
            kind = "inner_doc" if text.startswith("/*!", index) and text[index + 3:index + 4] != "*" else "outer_doc" if genuine_doc_block(text[index:]) else "plain_comment"
            tokens.append((kind, index, stop, text[index:stop].count("\n") + 1, text[index:stop]))
            index = stop
        elif rust_attribute_end(text, index):
            stop, inner = rust_attribute_end(text, index)
            doc = rust_doc_attribute(text, index, stop, inner, path)
            if doc is None:
                tokens.append(("inner_attr" if inner else "outer_attr", index, stop, 1, text[index:stop]))
            else:
                tokens.append(("inner_doc_attr" if inner else "outer_doc_attr", index, stop, doc[1], doc[0]))
            index = stop
        elif rust_string_end(text, index):
            stop = rust_string_end(text, index)
            tokens.append(("code", index, stop, 1, text[index:stop]))
            index = stop
        else:
            start = index
            index += 1
            while index < len(text):
                if text.startswith(("//", "/*"), index) or rust_attribute_end(text, index):
                    break
                stop = rust_string_end(text, index)
                index = stop if stop else index + 1
            tokens.append(("code", start, index, 1, text[start:index]))
    return tokens


def rust_doc_segment(segment):
    """@param segment: adjacent documentation source."""
    current = []
    candidate = []
    current_start = current_end = candidate_start = candidate_end = None
    for kind, start, stop, _lines, content in rust_doc_tokens(segment):
        if kind in {"outer_doc", "outer_doc_attr"}:
            if not current:
                current_start = start
            current.append(content)
            current_end = stop
        elif kind in {"inner_doc", "inner_doc_attr", "inner_attr"}:
            current = []
            candidate = []
            current_start = current_end = candidate_start = candidate_end = None
        elif kind == "plain_comment":
            if current:
                candidate, candidate_start, candidate_end = current, current_start, current_end
                current = []
                current_start = current_end = None
        elif kind == "code":
            qualifier = bool(re.fullmatch(r"\s*(?:(?:pub(?:\s*\([^)]*\))?|async|unsafe|const|default|extern(?:\s+\"[^\"]*\")?)\s*)*", content))
            if current:
                candidate, candidate_start, candidate_end = (current, current_start, current_end) if qualifier else ([], None, None)
                current = []
                current_start = current_end = None
            elif candidate and not qualifier:
                candidate = []
                candidate_start = candidate_end = None
    if current:
        return "\n".join(current), current_start, current_end
    return "\n".join(candidate), candidate_start, candidate_end


def doc_segment_content(segment):
    """@param segment: adjacent documentation source."""
    return rust_doc_segment(segment)[0]


def check_rust_doc_units(path, lines, changed):
    """@param path: source path. @param lines: source lines. @param changed: changed lines."""
    text = "\n".join(lines)
    findings = []
    group_class = None
    group_start = group_end = group_lines = 0

    def flush():
        if group_class and group_lines > 2:
            start = text.count("\n", 0, group_start) + 1
            end = text.count("\n", 0, max(group_start, group_end - 1)) + 1
            if intersects(start, end, changed):
                findings.append(Finding(str(path), start, "C001", "comment block exceeds two lines"))

    for kind, start, stop, count, _content in rust_doc_tokens(text, path):
        doc_class = "outer_doc" if kind in {"outer_doc", "outer_doc_attr"} else "inner_doc" if kind in {"inner_doc", "inner_doc_attr"} else None
        if doc_class:
            if group_class not in {None, "plain_comment", doc_class}:
                flush()
                group_class = None
            if group_class is None:
                group_start, group_lines = start, 0
            group_class = doc_class
            group_end = stop
            group_lines += count
        elif kind == "plain_comment":
            if group_class is None:
                group_class, group_start, group_lines = "plain_comment", start, 0
            group_end = stop
            group_lines += count
        elif kind in {"outer_attr", "inner_attr"}:
            attr_class = "outer_doc" if kind == "outer_attr" else "inner_doc"
            if group_class not in {None, "plain_comment", attr_class}:
                flush()
                group_class = None
            elif group_class:
                group_end = stop
        elif kind == "code":
            flush()
            group_class = None
    flush()
    return findings


def block_comment_spans(text, suffix):
    """Where the block comments of a source are; one that starts inside a line comment, as `src/*.ts` in it does, is none. @param text: masked source. @param suffix: lowercase file suffix."""
    if suffix in HASH_SUFFIXES or suffix in {".bat", ".html"}:
        return []
    has_line_comments = suffix in SLASH_SUFFIXES
    spans = []
    index = 0
    while True:
        start = text.find("/*", index)
        if start < 0:
            return spans
        line = text.find("//", index, start + 1) if has_line_comments else -1
        if line >= 0:
            end = text.find("\n", line)
            if end < 0:
                return spans
            index = end + 1
            continue
        depth = 1
        position = start + 2
        while position < len(text) and depth:
            if suffix == ".rs" and text.startswith("/*", position):
                depth += 1
                position += 2
            elif text.startswith("*/", position):
                depth -= 1
                position += 2
            else:
                position += 1
        if depth and suffix != ".rs":
            return spans
        spans.append((start, position))
        index = position


def check_block_comments(path, lines, changed, original=None):
    """@param path: source path. @param lines: masked lines. @param changed: changed lines. @param original: original lines."""
    findings = []
    text = "\n".join(lines)
    spans = block_comment_spans(text, canonical_suffix(path))
    for span_start, span_end in spans:
        class Match:
            """@param start_at: span start. @param end_at: span end."""
            def __init__(self, start_at, end_at):
                """@param start_at: span start. @param end_at: span end."""
                self._start = start_at
                self._end = end_at
            def start(self):
                """@param self: match."""
                return self._start
            def end(self):
                """@param self: match."""
                return self._end
            def group(self, index=0):
                """@param index: group index."""
                return text[self._start:self._end]
        match = Match(span_start, span_end)
        start = text.count("\n", 0, match.start()) + 1
        end = text.count("\n", 0, match.end()) + 1
        if end - start + 1 > 2 and intersects(start, end, changed):
            findings.append(Finding(str(path), start, "C001", "comment block exceeds two lines"))
        doc_block = match.group(0).startswith(("/**", "/*!")) and canonical_suffix(path) in {
            ".c", ".cc", ".cpp", ".cs", ".h", ".hpp", ".java", ".js", ".jsx",
            ".kt", ".php", ".rs", ".swift", ".ts", ".tsx",
        }
        if doc_block and canonical_suffix(path) != ".rs" and "@param" not in match.group(0):
            following = "\n".join((original or lines)[end:end + 3])
            if not re.search(r"\b(function|class|interface|type|const|let|var|export|fn|func|def)\b|^\s*\w+\s*\([^)]*\)\s*(?::[^;{]+)?\{", following, re.M) or re.search(r"\b(?:const|let|var)\s+\w+\s*=\s*\d", following):
                doc_block = False
        if not doc_block and intersects(start, end, changed):
            body_lines = [line.strip().lstrip("*").strip() for line in _split_lines(match.group(0)[2:-2])]
            body_lines = [line for line in body_lines if line]
            if not body_lines or not all(allowed_directive(line) for line in body_lines):
                findings.append(Finding(str(path), start, "C002", "summary or explanatory block comment is prohibited"))
    for pattern in (r"<!--.*?-->", r"--\[\[.*?\]\]"):
        for match in re.finditer(pattern, text, re.S):
            start = text.count("\n", 0, match.start()) + 1
            end = text.count("\n", 0, match.end()) + 1
            if end - start + 1 > 2 and intersects(start, end, changed):
                findings.append(Finding(str(path), start, "C001", "comment block exceeds two lines"))
            if intersects(start, end, changed):
                findings.append(Finding(str(path), start, "C002", "summary or explanatory block comment is prohibited"))
    if canonical_suffix(path) == ".rs":
        findings.extend(check_rust_doc_units(path, original or lines, changed))
    if canonical_suffix(path) == ".ps1":
        for match in re.finditer(r"<#.*?#>", text, re.S):
            start = text.count("\n", 0, match.start()) + 1
            end = text.count("\n", 0, match.end()) + 1
            if end - start + 1 > 2 and intersects(start, end, changed):
                findings.append(Finding(str(path), start, "C001", "comment block exceeds two lines"))
            body_lines = [line.strip() for line in _split_lines(match.group(0)[2:-2]) if line.strip()]
            if intersects(start, end, changed) and not all(allowed_directive(line) for line in body_lines):
                findings.append(Finding(str(path), start, "C002", "summary or explanatory block comment is prohibited"))
    if canonical_suffix(path) == ".py":
        for number, line in enumerate(original or lines, 1):
            if re.match(r"\s*__doc__\s*=", line):
                joined = "\n".join((original or lines)[number - 1:number + 10])
                match = re.search(r'\"\"\"(.*?)\"\"\"|\'\'\'(.*?)\'\'\'', joined, re.S)
                if match and (match.group(1) or match.group(2) or "").count("\n") >= 2 and intersects(number, number, changed):
                    findings.append(Finding(str(path), number, "C001", "docstring exceeds two lines"))
        try:
            tree = ast.parse("\n".join(original or lines))
        except SyntaxError:
            tree = None
        if tree:
            for node in ast.walk(tree):
                if not isinstance(node, (ast.Module, ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)):
                    continue
                if node.body and isinstance(node.body[0], ast.Expr):
                    value = node.body[0].value
                    if isinstance(value, ast.Constant) and isinstance(value.value, str):
                        start, end = value.lineno, value.end_lineno or value.lineno
                        if end - start + 1 > 2 and intersects(start, end, changed):
                            findings.append(Finding(str(path), start, "C001", "docstring exceeds two lines"))
    return findings


def split_top_level(text):
    """@param text: parameter list without outer parentheses."""
    text = mask_strings(text)
    parts = []
    depth = {"(": 0, "[": 0, "{": 0}
    pairs = {")": "(", "]": "[", "}": "{"}
    angle_depth = 0
    start = 0
    index = 0
    while index < len(text):
        char = text[index]
        if char in depth:
            depth[char] += 1
        elif char in pairs and depth[pairs[char]] > 0:
            depth[pairs[char]] -= 1
        elif char == "<" and not any(depth.values()):
            if text[index:index + 2] in {"<<", "<="}:
                index += 1
            else:
                angle_depth += 1
        elif char == ">" and not any(depth.values()) and angle_depth > 0:
            if text[index - 1:index] not in {"-", "="} and text[index:index + 2] != ">=":
                angle_depth -= 1
        elif char == "," and not any(depth.values()) and angle_depth == 0:
            parts.append(text[start:index])
            start = index + 1
        index += 1
    tail = text[start:].strip()
    if tail:
        parts.append(tail)
    return [part.strip() for part in parts if part.strip()]


def identifiers(text):
    """@param text: parameter pattern text."""
    return re.findall(r"[_$][\w$]*|[^\W\d_][\w$]*", text.replace("r#", ""))


def split_pattern(text, separator):
    """@param text: Rust pattern text. @param separator: top-level separator."""
    parts = []
    depth = {"(": 0, "[": 0, "{": 0}
    pairs = {")": "(", "]": "[", "}": "{"}
    start = 0
    for index, char in enumerate(text):
        if char in depth:
            depth[char] += 1
        elif char in pairs and depth[pairs[char]] > 0:
            depth[pairs[char]] -= 1
        elif char == separator and not any(depth.values()):
            parts.append(text[start:index])
            start = index + 1
    parts.append(text[start:])
    return [part.strip() for part in parts if part.strip()]


def rust_pattern_bindings(pattern):
    """@param pattern: Rust parameter pattern."""
    pattern = pattern.strip()
    alternatives = split_pattern(pattern, "|")
    if len(alternatives) > 1:
        names = []
        for alternative in alternatives:
            for name in rust_pattern_bindings(alternative):
                if name not in names:
                    names.append(name)
        return names
    pattern = re.sub(r"^(?:&\s*(?:mut\s+)?|ref\s+(?:mut\s+)?|mut\s+|box\s+)+", "", pattern).strip()
    binding = re.match(r"(?:mut\s+|ref\s+(?:mut\s+)?)?(?:r#)?((?:[^\W\d_]|_)\w*)\s*@\s*(.+)$", pattern, re.S)
    if binding:
        return [binding.group(1)] + rust_pattern_bindings(binding.group(2))
    if pattern.startswith("(") and pattern.endswith(")"):
        names = []
        for part in split_top_level(pattern[1:-1]):
            names.extend(rust_pattern_bindings(part))
        return names
    if pattern.startswith("[") and pattern.endswith("]"):
        names = []
        for part in split_top_level(pattern[1:-1]):
            if part != "..":
                names.extend(rust_pattern_bindings(part))
        return names
    constructor = re.match(r"(?:[^\W\d_]\w*::)*[^\W\d_]\w*\s*(\(|\{)(.*)(\)|\})$", pattern, re.S)
    if constructor and ((constructor.group(1) == "(" and constructor.group(3) == ")") or (constructor.group(1) == "{" and constructor.group(3) == "}")):
        names = []
        for part in split_top_level(constructor.group(2)):
            if part == "..":
                continue
            field = split_pattern(part, ":")
            names.extend(rust_pattern_bindings(field[-1] if constructor.group(1) == "{" and len(field) > 1 else part))
        return names
    if re.fullmatch(r"(?:r#)?(?:[^\W\d_]|_)\w*", pattern) and pattern not in {"_", "None", "mut", "ref", "box", "self"}:
        return [pattern[2:] if pattern.startswith("r#") else pattern]
    return []


def rust_parameter_pattern(value):
    """@param value: Rust parameter text."""
    depth = {"(": 0, "[": 0, "{": 0}
    pairs = {")": "(", "]": "[", "}": "{"}
    for index, char in enumerate(value):
        if char in depth:
            depth[char] += 1
        elif char in pairs and depth[pairs[char]] > 0:
            depth[pairs[char]] -= 1
        elif char == ":" and not any(depth.values()) and value[index:index + 2] != "::":
            return value[:index].strip()
    return value.strip()


def parameter_names(params, suffix):
    """@param params: raw parameter list. @param suffix: lowercase file suffix."""
    names = []
    parts = split_top_level(params)
    for position, part in enumerate(parts):
        value = re.sub(r"#\[[^\]]+\]", "", part).strip()
        value = re.split(r"\s=\s|=(?![=>])", value, maxsplit=1)[0].strip()
        if not value or re.fullmatch(r"(&('[A-Za-z_]\w*\s+)?(mut\s+)?)?(mut\s+)?self|cls|this", value):
            continue
        if suffix == ".rs":
            pattern = rust_parameter_pattern(value)
            names.extend(rust_pattern_bindings(pattern))
            if pattern == "_":
                names.append("_")
        elif suffix == ".py":
            pattern = value.split(":", 1)[0].lstrip("*")
            found = identifiers(pattern)
            names.extend(found[:1])
        elif suffix in {".js", ".jsx", ".ts", ".tsx"}:
            pattern = value.rstrip("?").lstrip(".")
            if pattern.strip().startswith("{") and ":" in pattern:
                inner = pattern.strip()[1:pattern.rfind("}")] if "}" in pattern else pattern.strip().lstrip("{")
                for entry in split_top_level(inner):
                    binding = entry.split(":", 1)[1] if ":" in entry and not entry.strip().startswith("{") else entry
                    names.extend(identifiers(binding.split("=", 1)[0]))
            else:
                pattern = pattern.split(":", 1)[0]
                found = [name for name in identifiers(pattern) if name not in {"private", "public", "protected", "readonly", "override", "this"}]
                names.extend(found if pattern.strip()[:1] in {"{", "["} else found[:1])
        elif suffix == ".go":
            tokens = value.split()
            if len(tokens) >= 2 and re.fullmatch(r"[A-Za-z_]\w*", tokens[0]):
                names.append(tokens[0])
            elif re.fullmatch(r"[A-Za-z_]\w*", value) and any(
                len(part.split()) >= 2 and re.fullmatch(r"[A-Za-z_]\w*", part.split()[0])
                for part in parts[position + 1:]
            ):
                names.append(value)
        else:
            pattern = value.split(":", 1)[0]
            found = [name for name in identifiers(pattern) if name not in TYPE_WORDS]
            if found:
                names.append(found[-1])
    return [name for name in names if name not in KEYWORDS or name == "async"]


def balanced_end(lines, start, open_index):
    """@param lines: source lines. @param start: zero-based start. @param open_index: parenthesis index."""
    depth = 0
    for index in range(start, len(lines)):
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


def rust_attributes_end(code, start):
    """@param code: masked source. @param start: offset to scan."""
    index = start
    while True:
        while index < len(code) and code[index].isspace():
            index += 1
        opener = re.match(r"#\s*!?\s*\[", code[index:])
        if not opener:
            return index
        depth = 0
        cursor = index + opener.end() - 1
        while cursor < len(code):
            if code[cursor] == "[":
                depth += 1
            elif code[cursor] == "]":
                depth -= 1
                if depth == 0:
                    break
            cursor += 1
        if cursor >= len(code):
            return None
        index = cursor + 1


def genuine_doc_block(text):
    """@param text: block comment text."""
    return text.startswith("/**") and text[3:4] not in {"*", "/"}


def preceding_doc(lines, start, suffix, column=None):
    """@param lines: source lines. @param start: declaration line. @param suffix: file suffix. @param column: declaration column."""
    if suffix == ".rs" and 0 <= start < len(lines):
        prefix = lines[start][:column] if column is not None else lines[start]
        if "*/" in prefix or any(kind == "outer_doc_attr" or kind == "outer_doc" and content.startswith("/**") for kind, _start, _stop, _count, content in rust_doc_tokens(prefix)):
            first = max(0, start - 50)
            segment = "\n".join(lines[first:start] + [prefix])
            content, unit_start, unit_end = rust_doc_segment(segment)
            if unit_start is None:
                return "", None
            return content, (first + 1 + segment[:unit_start].count("\n"), first + 1 + segment[:max(unit_start, unit_end - 1)].count("\n"))
    if start >= 2 and "*/" in lines[start - 1] and "@param" in lines[start - 1] and "/*" in lines[start - 2] and genuine_doc_block(lines[start - 2].lstrip()):
        content = doc_segment_content("\n".join(lines[start - 2:start])) if suffix == ".rs" else "\n".join(lines[start - 2:start])
        if "@param" in content:
            return content, (start - 1, start)
    index = start - 1
    while index >= 0 and re.match(r"\s*(#\s*\[|@\w+|\[)", lines[index]) and ("]" not in lines[index] or lines[index].rstrip().endswith("]")) and not lines[index].rstrip().endswith("*/"):
        if lines[index].strip().startswith("#[doc") or "doc =" in lines[index] or "doc=" in lines[index]:
            break
        index -= 1
    if index >= 0 and lines[index].strip().endswith(")]") and not re.match(r"\s*#\s*!\s*\[", lines[index]):
        probe = index
        while probe >= 0 and "#[" not in lines[probe]:
            probe -= 1
        if 0 <= probe < index:
            index = probe if "/*" in lines[probe][:lines[probe].find("#[")] else probe - 1
    if index >= 0 and suffix == ".rs" and "///" in lines[index]:
        head, _, tail = lines[index].partition("///")
        if head.strip() and not tail.startswith("/") and "@param" in tail:
            content = doc_segment_content(lines[index])
            if "@param" in content:
                return content, (index + 1, index + 1)
    probe = start - 1
    while probe >= 0 and (not lines[probe].strip() or re.search(r"#\s*!?\s*\[", lines[probe]) or "@param" in lines[probe] or re.match(r"\s*(doc\s*=|=)", lines[probe]) or lines[probe].rstrip().endswith(('")]', '")]', ')]', '\"]')) or (probe < start - 1 and lines[probe].strip() and not re.search(r"[;{}]\s*$", mask_strings(lines[probe])))):
        if not lines[probe].strip():
            probe -= 1
            continue
        if re.match(r"\s*#\s*!\s*\[", lines[probe]):
            break
        candidate = "\n".join(lines[probe:start] + [lines[start][:column] if column is not None else lines[start]])
        if suffix == ".rs" and any(kind == "outer_doc_attr" for kind, _start, _stop, _count, _content in rust_doc_tokens(candidate)) or re.match(r"\s*(doc\s*=|=)", lines[probe]):
            first = probe
            while first > 0:
                previous = lines[first - 1]
                if not previous.strip():
                    above = first - 2
                    while above >= 0 and not lines[above].strip():
                        above -= 1
                    if above < 0 or not (re.match(r"\s*(#\s*!?\s*\[|///|/\*\*)", lines[above]) or "@param" in lines[above]):
                        break
                elif not (re.match(r"\s*(#\s*!?\s*\[|///|/\*\*)", previous) or "@param" in previous):
                    break
                first -= 1
            segment = "\n".join(lines[first:start] + [lines[start][:column] if column is not None else lines[start]])
            content, unit_start, unit_end = rust_doc_segment(segment)
            if unit_start is not None:
                return content, (first + 1 + segment[:unit_start].count("\n"), first + 1 + segment[:max(unit_start, unit_end - 1)].count("\n"))
            if suffix == ".rs" and any(kind == "outer_doc_attr" for kind, _start, _stop, _count, _content in rust_doc_tokens(candidate)):
                return "", None
        probe -= 1
    while index >= 0:
        probe = index
        while probe >= 0 and not re.search(r"#\s*!?\s*\[", lines[probe]):
            probe -= 1
        if probe < 0 or probe == index and re.match(r"\s*#\s*!\s*\[", lines[probe]):
            break
        above = "\n".join(mask_strings(line) for line in lines[probe:index + 1])
        opener = re.search(r"#\s*!?\s*\[", above)
        attributes_end = rust_attributes_end(above, opener.start()) if opener else None
        if not opener or attributes_end is not None and above[attributes_end:].strip():
            break
        depth = sum(mask_strings(line).count("[") - mask_strings(line).count("]") for line in lines[probe:start + 1])
        segment = "\n".join(mask_strings(line) for line in lines[probe:start + 1])
        if re.search(r"\]\s*(?:(?:pub(?:\s*\([^)]*\))?|async|unsafe|const|extern(?:\s+\"[^\"]*\")?)\s+)*fn\b[^\n]*\Z", segment):
            segment = segment[:segment.rfind("]") + 1]
        if depth > 0 or probe == index and "#[doc" in lines[probe] or "{" in segment or re.search(r"\b(mod|impl|trait|struct|enum|union|extern|macro_rules)\b", segment):
            break
        if "#![" not in lines[probe] and "/*" in lines[probe].split("#[")[0] and "@param" in lines[probe]:
            index = probe
            break
        index = probe - 1
    collected = []
    while index >= 0:
        if not lines[index].strip():
            index -= 1
            continue
        comment = line_comment(lines[index], suffix)
        block = lines[index].strip()
        segment_content = doc_segment_content(lines[index]) if suffix == ".rs" and ("/*!" in lines[index] or "///" in lines[index] and lines[index].partition("///")[0].strip()) else ""
        attr_content, attr_start, _attr_end = rust_doc_segment(lines[index]) if suffix == ".rs" else ("", None, None)
        if segment_content and "@param" in segment_content:
            collected.append((index + 1, segment_content, False))
            break
        elif "/*!" in lines[index]:
            break
        elif comment and lines[index].lstrip().startswith("//!"):
            break
        elif comment and not lines[index][:comment[0]].strip():
            if suffix != ".rs" or (comment[2] == "doc" and comment[3].startswith("/")):
                collected.append((index + 1, lines[index], False))
            index -= 1
        elif re.match(r"#\[|@\w+", block) and (block.startswith("@") or not mask_strings(lines[index])[rust_attributes_end(mask_strings(lines[index]), 0) or 0:].strip() and rust_attributes_end(mask_strings(lines[index]), 0)):
            index -= 1
        elif block.startswith(("*", "/*", "<#")) or block.endswith("*/"):
            tail = block.rsplit("*/", 1)[1].strip() if "*/" in block else ""
            masked_tail = mask_strings(tail)
            attributes_end = rust_attributes_end(masked_tail, 0) if tail else None
            only_attributes = attributes_end is not None and attributes_end > 0 and not masked_tail[attributes_end:].strip() and not re.search(r"#\s*!\s*\[", masked_tail)
            if tail and not only_attributes and not (re.fullmatch(r"#\[.*\]", tail) or tail.startswith("#[") and masked_tail.count("[") > masked_tail.count("]")) and not tail.startswith("@"):
                break
            collected.append((index + 1, lines[index], True))
            index -= 1
            if block.startswith(("/*", "<#")) and not (block.startswith("/*") and block.endswith("*/")):
                break
        else:
            break
    collected.reverse()
    if not collected:
        return "", None
    kept = []
    depth = 0
    keep_block = False
    powershell = False
    for _, text, is_block in collected:
        if not is_block:
            if depth == 0 or keep_block:
                kept.append(text)
            continue
        pieces = []
        position = 0
        started = False
        while position < len(text):
            if depth == 0:
                opener = text.find("/*", position)
                help_opener = text.find("<#", position)
                if help_opener >= 0 and (opener < 0 or help_opener < opener):
                    if started:
                        pieces.append(text[position:help_opener])
                    started = True
                    depth, keep_block, powershell, position = 1, True, True, help_opener + 2
                    pieces.append("<#")
                elif opener >= 0:
                    if started:
                        pieces.append(text[position:opener])
                    started = True
                    genuine = genuine_doc_block(text[opener:])
                    depth, keep_block, powershell = 1, genuine or suffix == ".go", False
                    if keep_block:
                        pieces.append("/**" if genuine else "/*")
                    position = opener + (3 if genuine else 2)
                else:
                    if started:
                        pieces.append(text[position:])
                    break
            elif powershell:
                closer = text.find("#>", position)
                if closer < 0:
                    pieces.append(text[position:])
                    break
                pieces.append(text[position:closer + 2])
                depth, keep_block, powershell, position = 0, False, False, closer + 2
            else:
                nested = text.find("/*", position) if suffix == ".rs" else -1
                closer = text.find("*/", position)
                if closer < 0:
                    if keep_block:
                        pieces.append(text[position:])
                    break
                if 0 <= nested < closer:
                    if keep_block:
                        pieces.append(text[position:nested + 2])
                    depth, position = depth + 1, nested + 2
                else:
                    if keep_block:
                        pieces.append(text[position:closer + 2])
                    depth, position = depth - 1, closer + 2
                    if depth == 0:
                        keep_block = False
        kept.append("".join(pieces))
    return "\n".join(kept), (collected[0][0], collected[-1][0])


def same_line_block_doc(line, column):
    """@param line: source line. @param column: declaration column."""
    candidates = [match for match in re.finditer(r"/\*.*?\*/", line[:column]) if genuine_doc_block(match.group(0)) and "@param" in match.group(0)]
    for match in reversed(candidates):
        between = mask_strings(line[match.end():column])
        if ";" not in between and "}" not in between and not re.search(r"#\s*!\s*\[", between):
            blocked = False
            for opener in re.finditer(r"(?:\{|[^\W\d]\w*!\s*[\{\[\(])\s*", between):
                attributes_end = rust_attributes_end(between, opener.end())
                if attributes_end is not None and re.match(r"(?:(?:pub(?:\s*\([^)]*\))?|async|unsafe|const|default|extern(?:\s+\"[^\"]*\")?)\s+)*(?:fn\s+(?:r#)?[^\W\d]\w*|type\s+[^\W\d]\w*|let\s|const\s+[^\W\d]\w*|static\s+[^\W\d]\w*|mod\s+[^\W\d]\w*|impl\b|trait\s+[^\W\d]\w*|struct\s+[^\W\d]\w*|enum\s+[^\W\d]\w*|union\s+[^\W\d]\w*|macro_rules!)", between[attributes_end:]):
                    blocked = True
                    break
            if not blocked:
                return match.group(0)
    return ""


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


def rust_named_pointer_params(params):
    """@param params: raw function-pointer parameter list."""
    names = []
    for part in split_top_level(params):
        match = re.match(r"\s*(?:mut\s+)?(?:r#)?([^\W\d]\w*)\s*:(?!:)", part)
        if match and match.group(1) != "_":
            names.append(match.group(1))
    return names


def rust_closure_end(code, body_start):
    """@param code: masked Rust source. @param body_start: offset after closure parameters."""
    depth = {"(": 0, "[": 0, "{": 0}
    pairs = {")": "(", "]": "[", "}": "{"}
    index = body_start
    while index < len(code):
        char = code[index]
        if char in depth:
            depth[char] += 1
        elif char in pairs:
            if depth[pairs[char]] == 0:
                break
            depth[pairs[char]] -= 1
        elif not any(depth.values()) and char in ",;":
            break
        elif not any(depth.values()) and char == "\n":
            rest = code[index + 1:].lstrip()
            if not rest or rest[0] in ",;)]}":
                break
        index += 1
    return index


def rust_delimiter_stack(code, pos):
    """@param code: masked Rust source. @param pos: offset to classify."""
    stack = []
    segment_start = 0
    for match in re.compile(r"[()\[\]{},;]").finditer(code, 0, pos):
        index, char = match.start(), match.group()
        if char in "([{":
            stack.append([char, index, index + 1, segment_start])
            segment_start = index + 1
        elif char in ")]}":
            if stack:
                segment_start = stack.pop()[3]
        else:
            segment_start = index + 1
            if stack:
                stack[-1][2] = segment_start
    return stack, segment_start


@functools.lru_cache(maxsize=1 << 16)
def rust_angle_end(code, start):
    """@param code: masked Rust source. @param start: opening angle offset."""
    depth = {"(": 0, "[": 0, "{": 0}
    pairs = {")": "(", "]": "[", "}": "{"}
    angle_depth = 0
    shifted = None
    for match in re.compile(r"[()\[\]{}<>]").finditer(code, start):
        index, char = match.start(), match.group()
        if index == shifted:
            continue
        if char in depth:
            depth[char] += 1
        elif char in pairs:
            depth[pairs[char]] -= depth[pairs[char]] > 0
        elif any(depth.values()):
            continue
        elif char == "<":
            if code[index:index + 2] in {"<<", "<="}:
                shifted = index + 1
            else:
                angle_depth += 1
        elif angle_depth > 0 and code[index - 1:index] not in {"-", "="} and code[index:index + 2] != ">=":
            angle_depth -= 1
            if angle_depth == 0:
                return index + 1
    return None


def rust_strip_turbofish(code, start, stop):
    """@param code: masked Rust source. @param start: first offset to give. @param stop: offset to end at."""
    output = ""
    while True:
        angle = code.find("<", start, stop)
        if angle < 0:
            return output + code[start:stop]
        end = rust_angle_end(code, angle)
        end = end if end and end <= stop else None
        if end and code.startswith("::", max(start, angle - 2), angle):
            output += code[start:angle - 2]
            start = end
            continue
        output += code[start:angle]
        start = angle
        if end and code.startswith("::", end, stop):
            if not (output[-1:].isalnum() or output[-1:] == "_"):
                output += rust_strip_turbofish(code, angle + 1, end - 1)
            start = end
        elif end == stop and (output[-1:].isalnum() or output[-1:] == "_"):
            start = end
        else:
            output += "<"
            start = angle + 1


def rust_callee(code, opener):
    """@param code: masked Rust source. @param opener: call parenthesis offset."""
    before = rust_strip_turbofish(code, 0, len(code[:opener].rstrip()))
    match = re.search(r"([A-Za-z_]\w*(?:::[A-Za-z_]\w*)*)\s*$", before)
    if not match or (match.start() > 0 and before[match.start() - 1] == "'"):
        return []
    parts = match.group(1).split("::")
    keywords = {"return", "break", "if", "else", "while", "match", "for", "loop", "unsafe", "move", "async", "in", "where"}
    return [] if parts[-1] in keywords else parts


def rust_storing_callee(parts):
    """@param parts: callee path segments."""
    if not parts:
        return False
    if parts[-1] in {"Some", "Ok", "Err", "insert", "push", "push_back", "push_front", "or_insert", "get_or_insert", "replace", "then_some", "unwrap_or", "once", "repeat", "set", "send", "try_send", "send_timeout", "blocking_send", "store", "swap"}:
        return True
    if len(parts) >= 2 and parts[-2] in {"Box", "Rc", "Arc", "Cell", "RefCell", "Mutex", "RwLock", "Pin"} and parts[-1] in {"new", "from", "pin"}:
        return True
    return parts[-1][:1].isupper()


def rust_segment_stored_prefix(segment):
    """@param segment: masked Rust segment before a value."""
    if re.search(r"\b(?:return|break)\b", segment):
        return True
    for match in re.finditer(r"(?<![=!<>+\-*/%&|^])=(?![=>])|(?<![=!<>])[-+*/%&|^]=", segment):
        prefix = segment[:match.start()]
        if re.search(r"(?:^|[;{(\[,}]\s*)(?:else\s+)?(?:if|while)\s+let\b[^;{}]*$", prefix):
            continue
        return True
    if re.match(r"\s*(?:[A-Za-z_]\w*|\d+)\s*:\s*(?:move\s*)?$", segment):
        return True
    return bool(re.search(r"(?:^|[,{(\[]\s*)(?:[A-Za-z_]\w*|\d+)\s*:\s*(?:(?:unsafe|async|move)\s+|if\b|match\b|loop\b|while\b|for\b|\{)", segment))


def rust_paren_has_top_comma(code, opener):
    """@param code: masked Rust source. @param opener: parenthesis offset."""
    depth = {"(": 0, "[": 0, "{": 0}
    pairs = {")": "(", "]": "[", "}": "{"}
    for char in code[opener:]:
        if char in depth:
            depth[char] += 1
        elif char in pairs:
            depth[pairs[char]] -= 1
            if depth["("] == 0:
                return False
        elif char == "," and depth == {"(": 1, "[": 0, "{": 0}:
            return True
    return False


def rust_match_stored(code, opener, end):
    """@param code: masked Rust source. @param opener: match brace offset. @param end: value end offset."""
    _, segment_start = rust_delimiter_stack(code, opener)
    segment = code[segment_start:opener]
    matches = list(re.finditer(r"\bmatch\b", segment))
    if not matches:
        return True
    return rust_value_stored(code, segment_start + matches[-1].start(), end)


def rust_item_match(segment):
    """@param segment: masked Rust declaration segment."""
    patterns = (("fn", r"\bfn\s+(?:r#)?[^\W\d]\w*\b"), ("impl", r"\bimpl\b"), ("trait", r"\btrait\s+(?:r#)?[^\W\d]\w*\b"), ("mod", r"\bmod\s+(?:r#)?[^\W\d]\w*\s*$"), ("const", r"\b(?:const|static)\s+(?:mut\s+)?(?!fn\b)(?:r#)?[^\W\d]\w*\b"), ("type", r"\b(?:struct|enum|union)\s+(?:r#)?[^\W\d]\w*\b"), ("alias", r"\btype\s+(?:r#)?[^\W\d]\w*\b"), ("extern", r"\bextern\s*$"), ("macro", r"\bmacro_rules!\s+(?:r#)?[^\W\d]\w*\b"))
    candidates = []
    for order, (kind, pattern) in enumerate(patterns):
        item = re.search(pattern, segment)
        if not item:
            continue
        depth = {"(": 0, "[": 0}
        valid = True
        for char in segment[item.start():]:
            if char in depth:
                depth[char] += 1
            elif char == ")" and depth["("] > 0:
                depth["("] -= 1
            elif char == "]" and depth["["] > 0:
                depth["["] -= 1
            elif char == ";" and not any(depth.values()):
                valid = False
                break
        if valid:
            candidates.append((item.start(), order, kind, item))
    if candidates:
        _, _, kind, item = min(candidates)
        return kind, item
    return None


def rust_block_stored(code, opener, end):
    """@param code: masked Rust source. @param opener: block brace offset. @param end: value end offset."""
    stack, segment_start = rust_delimiter_stack(code, opener)
    segment = code[segment_start:opener]
    if "=>" in segment:
        return rust_match_stored(code, stack[-1][1], end) if stack and stack[-1][0] == "{" else True
    item = rust_item_match(segment)
    if item and item[0] == "fn":
        return True
    return rust_value_stored(code, opener, end)


def rust_value_stored(code, pos, end):
    """@param code: masked Rust source. @param pos: value offset. @param end: value end offset."""
    stack, segment_start = rust_delimiter_stack(code, pos)
    segment = code[segment_start:pos]
    if re.search(r"\|[^|]*\|\s*(?:move\s*)?$", segment.strip()):
        return True
    if stack and stack[-1][0] == "{" and "=>" in segment:
        return rust_match_stored(code, stack[-1][1], end)
    if rust_segment_stored_prefix(segment):
        return True
    if not stack:
        return True
    char, opener, _, before_start = stack[-1]
    before = code[before_start:opener]
    if char == "[":
        return not re.search(r"(?:[A-Za-z_]\w*|\]|\))$", before.rstrip()) or bool(re.search(r"\breturn\s*$", before))
    if char == "(":
        parts = rust_callee(code, opener)
        if parts:
            return rust_storing_callee(parts)
        if rust_paren_has_top_comma(code, opener):
            return True
        return rust_value_stored(code, opener, end)
    return rust_block_stored(code, opener, end)


def rust_closure_stored(code, pos, body_start):
    """@param code: masked Rust source. @param pos: closure offset. @param body_start: offset after parameters."""
    end = rust_closure_end(code, body_start)
    if code[:pos].rstrip().endswith("(") and re.match(r"\)\s*(?:\(|\.\s*(?:call|call_mut|call_once)\s*\()", code[end:].lstrip()):
        return False
    return rust_value_stored(code, pos, end)


def follows_a_string(lines, code_lines, index, column):
    """Whether a string or character literal stands right before a place, so that a `|` there parts patterns. @param lines: source lines. @param code_lines: masked code lines. @param index: line of the place. @param column: its column."""
    before = code_lines[index][:column].rstrip()
    return bool(re.search(r"[\"']\s*$", lines[index][len(before):column]))


def rust_closure_candidates(code):
    """@param code: masked Rust source."""
    candidates = []
    index = 0
    while index < len(code):
        if code[index] != "|":
            index += 1
            continue
        start = index
        prefix = re.search(r"\b(?:async\s+move|async|move)\s*$", code[:index])
        if prefix:
            start = prefix.start()
        before = code[:start].rstrip()
        plausible = not before or before.endswith(("=", "(", "[", "{", ",", ";", ":", "|")) or re.search(r"(?:=>|\breturn|\bbreak(?:\s+'[A-Za-z_]\w*)?|\belse)$", before)
        if not plausible:
            index += 2 if code[index:index + 2] == "||" else 1
            continue
        if code[index:index + 2] == "||":
            candidates.append((start, index + 1, index + 1, index + 2))
            index += 2
            continue
        depth = {"(": 0, "[": 0, "{": 0}
        pairs = {")": "(", "]": "[", "}": "{"}
        closing = None
        probe = index + 1
        while probe < len(code):
            char = code[probe]
            if char in depth:
                depth[char] += 1
            elif char in pairs:
                if depth[pairs[char]] == 0:
                    break
                depth[pairs[char]] -= 1
            elif not any(depth.values()) and char == "|":
                closing = probe
                break
            elif not any(depth.values()) and (char == ";" or code[probe:probe + 2] == "=>"):
                break
            probe += 1
        if closing is None:
            index += 1
            continue
        candidates.append((start, index + 1, closing, closing + 1))
        index = closing + 1
    return candidates


def rust_type_alias_pointer_offsets(code):
    """@param code: masked Rust source."""
    offsets = set()
    for match in re.finditer(r"\btype\s+(?:r#)?[A-Za-z_]\w*", code):
        index = match.end()
        while index < len(code) and code[index].isspace():
            index += 1
        if index < len(code) and code[index] == "<":
            depth = 0
            while index < len(code):
                if code[index:index + 2] in {"->", "=>"}:
                    index += 2
                    continue
                if code[index] == "<":
                    depth += 1
                elif code[index] == ">":
                    depth -= 1
                    if depth == 0:
                        index += 1
                        break
                elif code[index] == ";" and depth == 1:
                    break
                index += 1
            while index < len(code) and code[index].isspace():
                index += 1
        if index >= len(code) or code[index] != "=" or code[index:index + 2] in {"==", "=>"}:
            continue
        index += 1
        while index < len(code) and code[index].isspace():
            index += 1
        for keyword in ("unsafe", "extern"):
            word = re.match(keyword + r"\b\s*", code[index:])
            if word:
                index += word.end()
        identifier = re.match(r"[A-Za-z_]\w*\s+", code[index:])
        if identifier and not code[index:].startswith("fn"):
            index += identifier.end()
        if re.match(r"fn\s*\(", code[index:]):
            offsets.add(index)
    return offsets


def rust_doc_reaches(code, doc_end, pos):
    """Whether no item is finished between a documentation and a callable. @param code: masked Rust source. @param doc_end: documentation end offset. @param pos: callable offset."""
    stack = []
    pairs = {")": "(", "]": "[", "}": "{"}
    segment_start = doc_end
    for index in range(doc_end, pos):
        char = code[index]
        if char in "([{":
            kind = "block"
            item = rust_item_match(code[segment_start:index]) if char == "{" else None
            if item and item[0] == "fn":
                kind = "function"
            elif item and item[0] in {"mod", "impl", "trait", "extern", "macro"}:
                kind = "container"
            elif re.search(r"(?:^|[\s=(:,])(?:r#)?[^\W\d]\w*!\s*$", code[segment_start:index]) or (char == "{" and re.fullmatch(r"\s*(?:unsafe|const|async(?:\s+move)?|'[^\W\d]\w*\s*:)?\s*", code[segment_start:index])):
                kind = "container"
            elif item:
                kind = "item"
            elif char == "{" and code[segment_start:index].rstrip().endswith("|") and not code[segment_start:index].rstrip().endswith("||"):
                kind = "closure"
            stack.append((char, kind, segment_start, index))
            segment_start = index + 1
        elif char in pairs:
            if not stack or stack[-1][0] != pairs[char]:
                return False
            closed = stack.pop()
            segment_start = closed[2]
            following = code[index + 1:pos].lstrip()
            segment = code[closed[2]:closed[3]]
            item = rust_item_match(segment)
            header_generic = bool(item) and item[0] in {"type", "trait", "fn", "impl", "alias"} and segment.rstrip().endswith("=") and "<" in segment[item[1].start():]
            generic_segment = bool(item) and item[0] in {"type", "trait", "fn", "impl", "alias"} and "<" in segment[item[1].start():]
            if char in "])":
                if following[:1] == ",":
                    continuation = (generic_segment or ("<" in segment and bool(re.search(r"\b(?:let|static|const)\b|::", segment)))) and not re.search(r">\s*=(?!=)[^<]*$", segment) and bool(re.match(r",\s*(?:const\s+[A-Za-z_]\w*\s*:|'[A-Za-z_]\w*|(?:unsafe\s+|extern(?:\s+\"[^\"]*\")?\s+|&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+)*fn\s*\(|(?:unsafe\s+|extern(?:\s+\"[^\"]*\")?\s+|&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+)+(?:(?:::)?(?:r#)?[A-Za-z_]\w*(?:\s*::\s*(?:r#)?[A-Za-z_]\w*)*\s*<|\(\s*(?:.|\n)*$)|(?:unsafe\s+|extern(?:\s+\"[^\"]*\")?\s+|&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+|unsafe|extern|&|\*\s*(?:const|mut))+\s*$|(?:unsafe\s+|extern(?:\s+\"[^\"]*\")?\s+|&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+)+<(?:.|\n)*>::(?:r#)?[A-Za-z_]\w*\s*<|(?:unsafe\s+|extern(?:\s+\"[^\"]*\")?\s+|&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+)*<(?:.|\n)*\b(?:r#)?[A-Za-z_]\w*(?:<[^>]*>)?\s*=(?:.|\n)*$|<(?:.|\n)*>::(?:r#)?[A-Za-z_]\w*\s*<|(?!(?:let|fn|struct|enum|trait|impl|mod)\b)(?:::)?(?:::)?(?:r#)?[A-Za-z_]\w*(?:\s*::\s*(?:r#)?[A-Za-z_]\w*)*\s*(?::|=|,|>|<)|\(\s*(?:.|\n)*$|(?:&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+)\[|\[|\s*$)", following))
                elif following[:1] == ">":
                    continuation = bool(re.search(r"\b(?:if|while|for)\b.*\bmatch\b", segment, re.S)) or ((generic_segment or bool(re.search(r"\b(?:let|static|const)\b[^;]*:", segment))) and bool(re.match(r">+\s*(?:as\b(?:.|\n)*\b(?:r#)?[A-Za-z_]\w*(?:<[^>]*>)?\s*=(?:.|\n)*$|as\b(?:.|\n)*>::(?:r#)?[A-Za-z_]\w*\s*<|\{|\(|;|=|where\b|,\s*(?:const\s+[A-Za-z_]\w*\s*:|'[A-Za-z_]\w*|(?:unsafe\s+|extern(?:\s+\"[^\"]*\")?\s+|&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+)*fn\s*\(|(?:unsafe\s+|extern(?:\s+\"[^\"]*\")?\s+|&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+)+(?:(?:::)?(?:r#)?[A-Za-z_]\w*(?:\s*::\s*(?:r#)?[A-Za-z_]\w*)*\s*<|\(\s*(?:.|\n)*$)|(?:unsafe\s+|extern(?:\s+\"[^\"]*\")?\s+|&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+|unsafe|extern|&|\*\s*(?:const|mut))+\s*$|(?:unsafe\s+|extern(?:\s+\"[^\"]*\")?\s+|&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+)+<(?:.|\n)*>::(?:r#)?[A-Za-z_]\w*\s*<|(?:unsafe\s+|extern(?:\s+\"[^\"]*\")?\s+|&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+)*<(?:.|\n)*\b(?:r#)?[A-Za-z_]\w*(?:<[^>]*>)?\s*=(?:.|\n)*$|<(?:.|\n)*>::(?:r#)?[A-Za-z_]\w*\s*<|(?:::)?(?:r#)?[A-Za-z_]\w*(?:\s*::\s*(?:r#)?[A-Za-z_]\w*)*\s*(?::|=|,|>|<)|\(\s*(?:.|\n)*$|(?:&\s*(?:'[A-Za-z_]\w*\s+)?(?:mut\s+)?|\*\s*(?:const|mut)\s+)\[|\[|\s*$))", following)))
                elif following[:1] == "{":
                    continuation = bool(re.search(r"\b(?:if|while|match|for)\b", segment))
                elif following[:1] and following[:1] in ".+-*/%&|^<>=!?:":
                    continuation = "=" in segment or following.startswith("->") or bool(re.search(r"\b(?:return|if|while|match|let|static|const)\b", segment))
                else:
                    continuation = following[:1] in "])}" or bool(re.match(r"\s*(?:pub|async|unsafe|const|extern|default|type|struct|enum|union|trait|impl|fn|mod|static)\b", segment)) or segment.lstrip().startswith("#") or (char == "]" and closed[3] > 0 and code[closed[3] - 1] == "#")
            elif closed[1] == "closure":
                continuation = following[:1] in "])}" or (following[:1] == "," and bool(re.search(r"(?:^|[\[\(,{:]|=>)\s*\|[^|]*\|\s*$", segment)))
            elif re.match(r"else\b", following):
                continuation = closed[1] == "block" and bool(re.search(r"\bif\b", segment)) and bool(re.match(r"else\s*(?:\{|if\b)", following))
            elif following[:1] == "{":
                keywords = len(re.findall(r"\b(?:if|while|match|for)\b", segment))
                arrow_groups = min(segment.count("{"), segment.count("=>"))
                body_segment = bool(re.search(r"\b(?:if|while)\s+(?!match\b)\S", segment)) and not segment.rstrip().endswith(("if", "while", "=", "unsafe", "!", "loop"))
                else_if_body = bool(re.search(r"\belse\s+if\b", segment)) and (segment.rstrip().endswith("}") or bool(re.search(r"\belse\s+if\s+(?!match\b)\S", segment)))
                compound_body = bool(re.search(r"\}\s*(?:&&|\|\||==|!=|<=|>=|<<|>>|<(?![<=])|>(?![>=])|\.|\+|-|\*|/|%|&(?!&)|(?<!\|)\|(?!\|)|\^|\?|\[|as\b|await\b)(?!\s*match\b)", segment))
                consumed = (1 if "=>" in code[closed[3]:index] or segment.rstrip().endswith("}") or body_segment else 0) + (1 if else_if_body else 0) + (1 if compound_body else 0)
                operand_block = bool(re.search(r"(?:&&|\|\||==|!=|<=|>=|<|>)\s*(?:[!-]\s*)*(?:unsafe\s*|loop\s*)?$", segment)) or bool(re.search(r"(?:&&|\|\||==|!=|<=|>=|<|>)\s*(?:[!-]\s*)*match\b[^{}]*$", segment)) and bool(re.search(r"\b(?:if|while)\b", segment))
                continuation = closed[1] == "block" and (operand_block or keywords - arrow_groups - consumed > 0)
            elif following[:1] == ">":
                condition_operator = bool(re.search(r"\b(?:if|while|for)\b.*\bmatch\b", segment, re.S)) or bool(re.search(r"(?:\b(?:if|while|for|unsafe|loop)|!|==|!=|<=|>=|&&|\|\|)\s*$", segment))
                braced_generic = segment.count("<") > segment.count(">") and bool(re.match(r">+\s*(?:=|,|>|;|where\b)", following))
                continuation = condition_operator or braced_generic or (header_generic and bool(re.match(r">+\s*(?:\{|\(|;|=|where\b|,\s*(?:const\s+[A-Za-z_]\w*\s*:|'[A-Za-z_]\w*|[A-Za-z_]\w*\s*(?::|=)))", following)))
            elif following[:1] == ",":
                braced_generic = segment.count("<") > segment.count(">") and bool(re.match(r",\s*(?:\{|const\s+[A-Za-z_]\w*\s*:|'[A-Za-z_]\w*|[A-Za-z_]\w*\s*(?::|=|,|>))", following))
                continuation = braced_generic or (header_generic and bool(re.match(r",\s*(?:const\s+[A-Za-z_]\w*\s*:|'[A-Za-z_]\w*|(?!(?:let|fn|struct|enum|trait|impl|mod)\b)[A-Za-z_]\w*\s*(?::|=|,|>))", following)))
            elif following[:1] in ".+-*/%&|^<>=!?:[(" or re.match(r"(?:as|await)\b", following):
                condition_operator = bool(re.match(r"(?:&&|\|\||==|!=|<=|>=|<<|>>|<|>|\.|\+|-|\*|/|%|&|\||\^|\?|\[|\(|as\b|await\b)", following)) and (bool(re.search(r"\b(?:if|while|for)\b.*\bmatch\b", segment, re.S)) or bool(re.search(r"(?:\b(?:if|while|for|unsafe|loop)|!|==|!=|<=|>=|&&|\|\|)\s*$", segment)))
                continuation = closed[1] == "block" and (condition_operator or (("=" in segment or bool(re.search(r"\breturn\b", segment))) and not re.match(r"\s*(?:if|while|for|loop|match|unsafe)\b", segment)))
            else:
                continuation = False
            if not stack and not continuation:
                return False
        elif char == ";":
            if not stack:
                return False
            segment_start = index + 1
    return not any(entry[1] in {"function", "container"} for entry in stack)


def rust_doc_applies(code, doc_end, pos):
    """@param code: masked Rust source. @param doc_end: documentation end offset. @param pos: callable offset."""
    if not rust_doc_reaches(code, doc_end, pos):
        return False
    prefix = code[doc_end:pos]
    if re.search(r"#\s*!\s*\[", prefix):
        return False
    angle_depth = 0
    brace_depth = 0
    generic_let = False
    generic_assignment = False
    for match in re.finditer(r"->|=>|<<|<=|>=|<|>|{|}|(?<!r#)\blet\b|=(?![=>])", prefix):
        token = match.group(0)
        if token == "<":
            angle_depth += 1
        elif token == ">" and angle_depth > 0:
            angle_depth -= 1
        elif token == "{":
            brace_depth += 1
        elif token == "}" and brace_depth > 0:
            brace_depth -= 1
        elif token == "let" and angle_depth > 0 and brace_depth == 0:
            generic_let = True
        elif token == "=" and angle_depth > 0:
            generic_assignment = True
    generic_assignment_bracket = angle_depth > 0 and brace_depth == 0 and bool(re.search(r"=\s*\[$", prefix.rstrip()))
    if generic_let or (bool(re.match(r"(?:\||move\b|async\b)", code[pos:])) and generic_assignment and not re.search(r">\s*=\s*(?:move|async)?\s*$", prefix.rstrip())):
        return False
    attributes_end = rust_attributes_end(prefix, 0)
    if attributes_end is not None and re.match(r"(?:(?:pub(?:\s*\([^)]*\))?|async|unsafe|const|extern|default)\s+)*(?:type|struct|enum|union|trait|impl|fn|let|static|const)\b", prefix[attributes_end:]) and (generic_let or (bool(re.match(r"(?:\||move\b|async\b)", code[pos:])) and ((generic_assignment and not re.search(r">\s*=\s*(?:move|async)?\s*$", prefix.rstrip())) or generic_assignment_bracket or re.search(r"(?:,|>)\s*(?:[A-Za-z_]\w*\s*)?=\s*\[$", prefix.rstrip())))):
        return False
    return True


def strip_balanced(text):
    """@param text: source segment."""
    output = []
    depth = 0
    for char in text:
        if char in "[(":
            depth += 1
        elif char in "])" and depth:
            depth -= 1
        elif not depth:
            output.append(char)
    return "".join(output)


def rust_binds_closure(lines, number):
    """@param lines: source lines. @param number: index of the line below a comment."""
    while number < len(lines) and re.match(r"\s*//\s*@", lines[number]):
        number += 1
    statement = "\n".join(lines[number:number + 2])
    return bool(re.match(r"\s*let\s+(?:mut\s+)?[^\W\d]\w*\s*(?::[^;=]*(?:=>?[^;=]*)*)?=\s*(?:(?:Box|Rc|Arc)::new\(\s*)?(?:move\s*)?\|", statement))


def rust_closure_doc(lines, string_code, code, offsets, pos, names):
    """@param lines: source lines. @param string_code: string-masked Rust source. @param code: masked Rust source. @param offsets: line offsets. @param pos: callable offset. @param names: callable parameter names."""
    candidates = []
    for match in re.finditer(r"/\*.*?\*/", string_code[:pos], re.S):
        if "@param" not in match.group(0) or match.group(0).startswith("/*!"):
            continue
        line_start = string_code.rfind("\n", 0, match.start()) + 1
        if "//" in string_code[line_start:match.start()]:
            continue
        start_line = bisect.bisect_right(offsets, match.start())
        end_line = bisect.bisect_right(offsets, match.end() - 1)
        candidates.append((match.end(), match.start(), match.group(0), (start_line, end_line, match.start())))
    string_lines = string_code.split("\n")
    for line_index, string_line in enumerate(string_lines):
        marker = string_line.find("///")
        if marker > 0 and string_line[marker + 3:marker + 4] != "/" and string_line[:marker].rstrip().endswith(("{", "}", ";", ",", "(", "[")) and "@param" in string_line[marker:] and offsets[line_index] + len(lines[line_index]) <= pos:
            candidates.append((offsets[line_index] + len(lines[line_index]), offsets[line_index] + marker, lines[line_index][marker:], (line_index + 1, line_index + 1, offsets[line_index] + marker)))
    index = 0
    while index < len(lines):
        mark = r"\s*///(?!/)" if re.match(r"\s*///(?!/)", string_lines[index]) else r"\s*//\s*@"
        if not re.match(mark, string_lines[index]):
            index += 1
            continue
        end = index
        while end + 1 < len(lines) and re.match(mark, string_lines[end + 1]):
            end += 1
        if mark == r"\s*//\s*@" and not rust_binds_closure(lines, end + 1):
            index = end + 1
            continue
        doc = "\n".join(lines[index:end + 1])
        start = offsets[index] + string_lines[index].index("//")
        stop = offsets[end] + len(lines[end])
        if "@param" in doc and stop <= pos:
            candidates.append((stop, start, doc, (index + 1, end + 1, start)))
        index = end + 1
    joined_lines = "\n".join(lines)
    masked_joined = None
    for match in re.finditer(r"#\[\s*(?:cfg_attr\([^)]*,\s*)?doc\s*=\s*(?:concat!\s*\((.*?)\)|r#*\"(.*?)\"#*|\"((?:[^\"\\]|\\.)*)\")\s*\)?\s*\]", joined_lines[:pos], re.S):
        body = match.group(1) or match.group(2) or match.group(3) or ""
        if "@param" not in body or string_code[match.start()] == " ":
            continue
        masked_joined = masked_joined or "\n".join(mask_comments(lines, ".rs"))
        if masked_joined[match.start()] == " ":
            continue
        parts = re.findall(r'"((?:[^"\\]|\\.)*)"', body, re.S)
        doc = "".join(parts) if parts else body
        start_line = bisect.bisect_right(offsets, match.start())
        end_line = bisect.bisect_right(offsets, match.end() - 1)
        candidates.append((match.end(), match.start(), doc, (start_line, end_line, match.start())))
    valid = [(doc_end, start, doc, doc_range) for doc_end, start, doc, doc_range in sorted(candidates, reverse=True) if rust_doc_applies(code, doc_end, pos) and not (doc_range and len(doc_range) > 2 and string_code[doc_range[2]:doc_range[2] + 3] == "///" and string_code[string_code.rfind("\n", 0, doc_range[2]) + 1:doc_range[2]].strip() and string_code[:doc_range[2]].rstrip().endswith(("{", "}", ";", ",", "(", "[")) and re.search(r"[,;]", strip_balanced(code[doc_end:pos])))]
    complete = [entry for entry in valid if set(names) <= set(documented_params(entry[2]))]
    if complete:
        chosen = complete[0]
        for entry in complete:
            if len(documented_params(entry[2])) > len(documented_params(chosen[2])):
                chosen = entry
        return chosen[2], chosen[3]
    return (valid[0][2], valid[0][3]) if valid else ("", None)


def declaration_patterns(suffix):
    """@param suffix: lowercase file suffix."""
    if suffix == ".rs":
        return [
            re.compile(r"\bfn\s+(?:r#)?([^\W\d]\w*)\s*(?:<.+>)?\s*\("),
            re.compile(r"\btype\s+([A-Za-z_]\w*)\s*(?:<[^;{}]*>)?\s*=\s*(?:unsafe\s+)?(?:extern\s+(?:[A-Za-z_]\w*\s+)?)?fn\s*\("),
            re.compile(r"(?:\b(?:let|static|const)\s+(?:mut\s+)?|\b)([A-Za-z_]\w*)\s*(?::[^=;]+)?=\s*(?:Box::new\s*\(\s*)?(?:move\s*)?(?:\||$)"),
            re.compile(r"\blet\s+\([^)]*\)\s*=\s*\(?(closure)(?=\|)"),
            re.compile(r"\bmacro(?:_rules!)?\s+([^\W\d]\w*)"),
        ]
    if suffix == ".py":
        return [re.compile(r"^\s*(?:async\s+)?def\s+([A-Za-z_]\w*)\s*\(")]
    if suffix == ".go":
        return [
            re.compile(r"^\s*func\s+(?:\([^)]*\)\s*)?([^\W\d_]\w*)\s*(?:\[[^\]]*\])?\s*\("),
            re.compile(r"^\s*type\s+([A-Za-z_]\w*)\s+(?:\[[^\]]*\]\s*)?func\s*\("),
            re.compile(r"^\s*(?:var|const)\s+([A-Za-z_]\w*)\s*(?::=|=)\s*func\s*\("),
            re.compile(r"^\s*([A-Za-z_]\w*)\s*:=\s*func\s*\("),
            re.compile(r"^\s*([A-Za-z_]\w*)\s+func\s*\("),
        ]
    if suffix in {".js", ".jsx", ".ts", ".tsx"}:
        return [
            re.compile(r"\bfunction\s*\*?\s*([^\W\d_][\w$]*)\s*(?:<[^>{}]*>)?\s*\("),
            re.compile(r"(?:^|[;{]\s*)(?:export\s+)?(?:const|let|var)\s+([^\W\d_][\w$]*)\s*(?::[^=]+)?=\s*(?:async\s*)?(?:function\s*\*?\s*)?(?:<[^>{}]*>)?\s*\("),
            re.compile(r"(?:^|[;{]\s*)(?:export\s+)?(?:const|let|var)\s+([^\W\d_][\w$]*)\s*=\s*(?:async\s*)?([^\W\d_][\w$]*)\s*=>"),
            re.compile(r"(?:^|[;{]\s*)type\s+([^\W\d_][\w$]*)\s*(?:<[^>{}]*>)?\s*=\s*(?:new\s*)?(?:<[^>{}]*>)?\s*\("),
            re.compile(r"\bexport\s+(default)\s*(?:async\s*)?\("),
            re.compile(r"\b(return)\s+(?:async\s*)?\("),
            re.compile(r"^\s*(interface)\s*\("),
            re.compile(r"(?:^|[;{,]\s*)(?:[\w$]+\.)?([^\W\d_][\w$]*)\s*=\s*(?:async\s*)?\("),
            re.compile(r"(?:^\s*|[{,]\s*)([^\W\d_][\w$]*)\s*:\s*(?:async\s*)?\("),
            re.compile(r"^\s*(?:public|private|protected|static|readonly|override|async|get|set)\s+(?:async\s+)?#?([^\W\d_][\w$]*)\s*(?:<[^>{}]*>)?\s*\("),
            re.compile(r"^\s*(?:public|private|protected|static|readonly|override)*\s*#?([^\W\d_][\w$]*)\s*(?::[^=]+)?=\s*(?:async\s*)?\("),
            re.compile(r"(?:^\s*|[{;},]\s*)(?:(?:public|private|protected|static|abstract|async|get|set|override|readonly)\s+)*\*?\s*#?(constructor|[^\W\d_][\w$]*|\[[^\]]+\]|\"[^\"]+\"|\'[^\']+\'|\d+)\s*(?:<[^>{}]*>)?\s*\("),
        ]
    if suffix in {".css", ".toml", ".xml", ".yaml", ".yml"}:
        return []
    if suffix == ".sql":
        return [re.compile(r"(?i)\b(?:function|procedure)\s+([A-Za-z_]\w*)\s*\(")]
    if suffix in {".sh", ".ps1"}:
        return [
            re.compile(r"(?:^\s*|[;{]\s*)(function)\s*(?:\{|\()"),
            re.compile(r"(?:^\s*|[;{]\s*)(anonymous)\s*(?=\(\s*\)\s*(?:\{|\())"),
            re.compile(r"(?:^\s*|[;{)]\s*|\b(?:else|do|then|while|until|elif|time|coproc|select|for)\b[^;{]*?|&&\s*|\|\|\s*|\|\s*|!\s*|\(\s*)function\s+([A-Za-z_][\w.+-]*)\s*(?:\(\s*\))?\s*(?:\{|\(|$)"),
            re.compile(r"(?:^\s*|[;{)]\s*|\b(?:else|do|then|while|until|elif|time|coproc|select|for)\b[^;{]*?|&&\s*|\|\|\s*|\|\s*|!\s*|\(\s*)([A-Za-z_][\w.+-]*)\s*\(\s*\)\s*(?:\{|\(|$)"),
        ]
    return [re.compile(r"^\s*(?:[\w:<>\[\].]+\s+)+([A-Za-z_]\w*)\s*\(")]


def python_functions(lines):
    """@param lines: Python source lines."""
    try:
        tree = ast.parse("\n".join(lines))
    except SyntaxError:
        return None
    functions = []

    def visit(node, in_class):
        """@param node: AST node. @param in_class: whether node is a class body."""
        for child in ast.iter_child_nodes(node):
            if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)):
                args = list(child.args.posonlyargs) + list(child.args.args)
                decorators = {getattr(item, "id", getattr(item, "attr", "")) for item in child.decorator_list}
                if in_class and "staticmethod" not in decorators and args and args[0].arg in {"self", "cls"}:
                    args = args[1:]
                params = [arg.arg for arg in args]
                if child.args.vararg:
                    params.append(child.args.vararg.arg)
                params.extend(arg.arg for arg in child.args.kwonlyargs)
                if child.args.kwarg:
                    params.append(child.args.kwarg.arg)
                start = min([child.lineno] + [item.lineno for item in child.decorator_list]) - 1
                doc, doc_range = preceding_doc(lines, start, ".py")
                if not doc and child.decorator_list:
                    doc, doc_range = preceding_doc(lines, child.lineno - 1, ".py")
                docstring = ast.get_docstring(child, clean=False) or ""
                if docstring:
                    expr = child.body[0]
                    py_range = (expr.lineno, expr.end_lineno or expr.lineno)
                    doc = "\n".join(part for part in (doc, docstring) if part)
                    doc_range = (min(doc_range[0], py_range[0]), max(doc_range[1], py_range[1])) if doc_range else py_range
                functions.append((child.name, child.lineno, child.end_lineno or child.lineno, params, doc, doc_range))
                visit(child, False)
            elif isinstance(child, ast.Lambda):
                params = [arg.arg for arg in list(child.args.posonlyargs) + list(child.args.args)]
                if child.args.vararg:
                    params.append(child.args.vararg.arg)
                params.extend(arg.arg for arg in child.args.kwonlyargs)
                if child.args.kwarg:
                    params.append(child.args.kwarg.arg)
                doc, doc_range = preceding_doc(lines, child.lineno - 1, ".py")
                functions.append(("lambda", child.lineno, child.end_lineno or child.lineno, params, doc, doc_range))
                visit(child, False)
            elif isinstance(child, ast.ClassDef):
                visit(child, True)
            else:
                visit(child, in_class)

    visit(tree, False)
    return functions


def shell_body_end(code_lines, index, column=0):
    """@param code_lines: masked code lines. @param index: declaration line. @param column: body start column."""
    opener = None
    start_line = index
    start_column = column
    if column and index < len(code_lines) and column <= len(code_lines[index]):
        before = code_lines[index][:column].rstrip()
        if before.endswith(("{", "(")):
            opener = before[-1]
            start_column = len(before) - 1
    if opener is None:
        for probe in range(index, min(len(code_lines), index + 4)):
            match = re.search(r"(?:^|[\s;])(\{|\()(?=\s|$)", code_lines[probe][column if probe == index else 0:])
            if match:
                opener = match.group(1)
                start_line = probe
                start_column = (column if probe == index else 0) + match.start(1)
                break
    if opener is None:
        return index, len(code_lines[index]) if index < len(code_lines) else 0
    closer = "}" if opener == "{" else ")"
    depth = 0
    for probe in range(start_line, min(len(code_lines), start_line + 10000)):
        line = code_lines[probe]
        position = start_column if probe == start_line else 0
        while position < len(line):
            if opener == "{" and line.startswith("${", position):
                nested = 1
                position += 2
                while position < len(line) and nested:
                    nested += (line[position] == "{") - (line[position] == "}")
                    position += 1
                continue
            char = line[position]
            if char == opener:
                previous = line[:position].rstrip()
                if opener == "(" or not previous or previous[-1] in ";&|({)" or re.search(r"\b(?:then|do|else)$", previous):
                    depth += 1
            elif char == closer:
                previous = line[:position].rstrip()
                if opener == "(" or not previous or previous[-1] in ";&|":
                    depth -= 1
                    if depth <= 0:
                        return probe, position + 1
            position += 1
    return start_line, len(code_lines[start_line])


def shell_params(lines, start, end, suffix, column=0, end_column=None, code_lines=None):
    """@param lines: source lines. @param start: first body line. @param end: last body line. @param suffix: file suffix. @param column: body start column. @param end_column: body end column. @param code_lines: masked code lines."""
    if suffix == ".ps1":
        body = "\n".join(lines[start:end + 1])
        match = re.search(r"param\s*\((.*?)\)", body, re.S | re.I)
        return re.findall(r"\$([A-Za-z_]\w*)", match.group(1)) if match else []
    original = []
    masked = []
    for index in range(start, end + 1):
        line = lines[index]
        code = code_lines[index] if code_lines else line
        left = column if index == start else 0
        right = end_column if index == end and end_column is not None else len(line)
        original.append(line[left:right])
        masked.append(code[left:right])
    text = "\n".join(original)
    code_text = "\n".join(masked)
    nested_pattern = re.compile(
        r"(?:^\s*|[;{)|!]\s*|\b(?:then|do|else|while|until|elif|time|coproc|select|for)\b[^;{]*?|&&\s*|\|\|\s*|\$\(\s*|<\s*\(\s*|>\s*\(\s*)(?:function\s+[A-Za-z_][\w-]*\s*(?:\(\s*\))?\s*(?:\{|\()"
        r"|[A-Za-z_][\w-]*\s*\(\s*\)\s*(?:\{|\())",
        re.M,
    )
    spans = []
    for match in nested_pattern.finditer(code_text):
        opener = code_text[match.end() - 1]
        closer = "}" if opener == "{" else ")"
        depth = 0
        position = match.end() - 1
        while position < len(code_text):
            if opener == "{" and code_text.startswith("${", position):
                nested = 1
                position += 2
                while position < len(code_text) and nested:
                    nested += (code_text[position] == "{") - (code_text[position] == "}")
                    position += 1
                continue
            char = code_text[position]
            if char == opener:
                previous = code_text[:position].rstrip()
                if opener == "(" or not previous or previous[-1] in ";&|({)" or re.search(r"\b(?:then|do|else)$", previous):
                    depth += 1
            elif char == closer:
                previous = code_text[:position].rstrip()
                if opener == "(" or not previous or previous[-1] in ";&|":
                    depth -= 1
                    if depth <= 0:
                        spans.append((match.start(), position + 1))
                        break
            position += 1
    for span_start, span_end in reversed(spans):
        blank = "".join("\n" if char == "\n" else " " for char in text[span_start:span_end])
        text = text[:span_start] + blank + text[span_end:]
        code_text = code_text[:span_start] + blank + code_text[span_end:]
    kept = []
    heredocs = []
    in_single = False
    for line, code_line in zip(_split_lines(text), _split_lines(code_text)):
        if heredocs:
            delimiter, quoted = heredocs[0]
            if line.strip().lstrip("-").strip() == delimiter:
                heredocs.pop(0)
            elif not quoted:
                kept.append(line)
            continue
        comment = line_comment(line, suffix)
        code = line[:comment[0]] if comment else line
        arithmetic = [span.span() for span in re.finditer(r"\$\(\(.*?\)\)|\(\(.*?\)\)", code_line)]
        for match in re.finditer(r"(?<!<)<<(-?)\s*(['\"]?)([A-Za-z_][\w.+-]*)\2", code):
            if any(span_start <= match.start() < span_end for span_start, span_end in arithmetic):
                continue
            if code[match.start():match.start() + 3] != "<<<" and code_line[match.start():match.start() + 2] == "<<":
                heredocs.append((match.group(3), bool(match.group(2))))
        if in_single:
            closing = code.find("'")
            if closing < 0:
                continue
            code = code[closing + 1:]
            in_single = False
        cleaned = []
        position = 0
        while position < len(code):
            if code[position] == "'":
                closing = code.find("'", position + 1)
                if closing < 0:
                    in_single = True
                    break
                position = closing + 1
            else:
                cleaned.append(code[position])
                position += 1
        kept.append("".join(cleaned))
    found = []
    body = re.sub(r"(?<!\\)\\\$", "  ", "\n".join(kept))
    for match in re.finditer(r"\$(?:\{[#\!]?([1-9]\d*|@|\*)(?:[^}]*)\}|([1-9@*]))", body):
        name = "$" + (match.group(1) or match.group(2))
        if name not in found:
            found.append(name)
        for inner in re.finditer(r"\$\{?([1-9@*])", match.group(0)[2:]):
            inner_name = "$" + inner.group(1)
            if inner_name not in found:
                found.append(inner_name)
    return found


def go_interface_lines(code_lines):
    """@param code_lines: masked Go lines."""
    inside = set()
    depth = 0
    for index, line in enumerate(code_lines):
        if depth:
            inside.add(index)
            depth += line.count("{") - line.count("}")
            continue
        match = re.search(r"\binterface\s*\{", line)
        if match:
            depth = line[match.start():].count("{") - line[match.start():].count("}")
            inside.add(index)
    return inside


def go_callables(code):
    """@param code: masked Go line."""
    found = []
    for match in re.finditer(r"\bfunc\b", code):
        position = match.end()
        while position < len(code) and code[position].isspace():
            position += 1
        if position < len(code) and code[position] == "(":
            depth = 0
            close = None
            for probe in range(position, len(code)):
                depth += (code[probe] == "(") - (code[probe] == ")")
                if depth == 0:
                    close = probe
                    break
            following = code[close + 1:].lstrip() if close is not None else ""
            name_match = re.match(r"([^\W\d_]\w*)\s*(?:\[.*\])?\s*\(", following)
            if name_match and close is not None:
                open_index = close + 1 + (len(code[close + 1:]) - len(following)) + name_match.end() - 1
                bracket = following.find("[")
                if bracket >= 0 and bracket < name_match.end():
                    depth = 0
                    for probe in range(bracket, len(following)):
                        depth += (following[probe] == "[") - (following[probe] == "]")
                        if depth == 0:
                            rest = following[probe + 1:].lstrip()
                            if rest.startswith("("):
                                open_index = close + 1 + (len(code[close + 1:]) - len(following)) + probe + 1 + (len(following[probe + 1:]) - len(rest))
                            break
                found.append((name_match.group(1), open_index, match.start()))
            else:
                found.append(("func", position, match.start()))
            continue
        name_match = re.match(r"([^\W\d_]\w*)", code[position:])
        if not name_match:
            continue
        position += name_match.end()
        while position < len(code) and code[position].isspace():
            position += 1
        if position < len(code) and code[position] == "[":
            depth = 0
            while position < len(code):
                depth += (code[position] == "[") - (code[position] == "]")
                position += 1
                if depth == 0:
                    break
            while position < len(code) and code[position].isspace():
                position += 1
        if position < len(code) and code[position] == "(":
            found.append((name_match.group(1), position, match.start()))
    for match in re.finditer(r"\binterface\s*\{", code):
        depth = 1
        position = match.end()
        while position < len(code) and depth:
            depth += (code[position] == "{") - (code[position] == "}")
            position += 1
        segment = code[match.end():position - 1 if depth == 0 else position]
        for method in re.finditer(r"(?:^|[;{]\s*)([A-Za-z_]\w*)\s*\(", segment):
            if method.group(1) not in KEYWORDS:
                found.append((method.group(1), match.end() + method.end() - 1, match.end() + method.start()))
    return found


def find_functions(path, lines, code_lines=None):
    """@param path: source path. @param lines: source lines. @param code_lines: masked code lines."""
    suffix = canonical_suffix(path)
    if suffix == ".py":
        parsed = python_functions(lines)
        if parsed is not None:
            return parsed
    code_lines = code_lines or lines
    functions = []
    claimed_doc_lines = {}
    rust_offsets = [0]
    for item in code_lines:
        rust_offsets.append(rust_offsets[-1] + len(item) + 1)

    def claim_doc(index, start_column, doc, doc_range):
        """@param index: declaration line. @param start_column: declaration column. @param doc: documentation text. @param doc_range: documentation range."""
        if suffix != ".rs" or not doc:
            return doc, doc_range
        if re.fullmatch(r"[\s#\[\](),0-9]*", code_lines[index][:start_column]) or re.search(r"#\s*\[\s*(?:cfg_attr\s*\(.*?,\s*)?doc\b[^\]]*\]\s*(?:(?:pub(?:\s*\([^)]*\))?|async|unsafe|const|extern(?:\s+\"[^\"]*\")?)\s+)*$", code_lines[index][:start_column]) or code_lines[index][:start_column].rstrip().endswith("*/") or re.fullmatch(r"\s*=\s*\]\s*(?:(?:pub(?:\s*\([^)]*\))?|async|unsafe|const|default)\s+)*", code_lines[index][:start_column]):
            return doc, doc_range
        if doc_range == (index + 1, index + 1) and not (index in claimed_doc_lines and claimed_doc_lines[index] < start_column):
            prefix = code_lines[index][:start_column]
            masked_doc = re.search(r"#\s*\[\s*(?:cfg_attr\s*\(.*?,\s*)?doc\s*=", prefix)
            raw_doc = re.search(r"#\s*\[\s*(?:cfg_attr\s*\(.*?,\s*)?doc\s*=\s*(?:concat\s*!\s*\((.*?)\)|r#*\"(.*?)\"#*|\"((?:[^\"\\]|\\.)*)\")\s*\)?\s*\]", lines[index])
            attribute_end = None
            if masked_doc:
                depth = 0
                for position in range(prefix.find("[", masked_doc.start()), len(prefix)):
                    depth += (prefix[position] == "[") - (prefix[position] == "]")
                    if depth == 0:
                        attribute_end = position + 1
                        break
            if masked_doc and raw_doc and masked_doc.start() == raw_doc.start() and attribute_end is not None and not re.search(r"#\s*!\s*\[", prefix[attribute_end:]):
                tail_end = rust_attributes_end(prefix, attribute_end)
                if tail_end is not None and re.fullmatch(r"\s*(?:(?:pub\s*(?:\([^)]*\))?|async|unsafe|const|default|extern)\s+)*", prefix[tail_end:]):
                    claimed_doc_lines[index] = min(start_column, claimed_doc_lines.get(index, start_column))
                    return doc, doc_range
        if re.search(r"\b(?:fn|type|struct|enum|union|trait|impl|mod|const|static|extern|use|macro_rules!)\b[^;{}]*(?:;|\})", code_lines[index][:start_column]):
            return "", None
        if re.search(r"(?:\b(?:mod\s+(?:r#)?[^\W\d]\w*|impl\b[^;{}]*|trait\s+(?:r#)?[^\W\d]\w*[^;{}]*|extern(?:\s+\"[^\"]*\")?\s*|macro_rules!\s+(?:r#)?[^\W\d]\w*|fn\s+(?:r#)?[^\W\d]\w*\s*\([^)]*\)|unsafe|loop|else|const|async(?:\s+move)?|if\b[^;{}]*|match\b[^;{}]*|while\b[^;{}]*|for\b[^;{}]*)|[^\W\d]\w*!|=|=>|'[^\W\d]\w*\s*:|^\s*)\s*(?:\{|\(|\[)", code_lines[index][:start_column]):
            return "", None
        if index in claimed_doc_lines and claimed_doc_lines[index] < start_column:
            return "", None
        claimed_doc_lines[index] = min(start_column, claimed_doc_lines.get(index, start_column))
        return doc, doc_range

    patterns = declaration_patterns(suffix)
    interface_lines = go_interface_lines(code_lines) if suffix == ".go" else set()
    for index, line in enumerate(lines):
        code = code_lines[index]
        if not code.strip():
            continue
        active_patterns = patterns
        if index in interface_lines:
            active_patterns = patterns + [re.compile(r"(?:^\s*|[{;]\s*)([A-Za-z_]\w*)\s*\(")]
        matches = []
        for pattern in active_patterns:
            for match in pattern.finditer(code):
                if match.group(1) not in KEYWORDS or match.group(1) in {"async", "return"}:
                    matches.append((match.start(), pattern, match))
        # @param item: match tuple.
        matches.sort(key=lambda item: item[0])
        seen = set()
        seen_open = set()
        for _, pattern, match in matches:
            identity = (match.group(1), match.end(), pattern is patterns[-1])
            if identity in seen:
                continue
            seen.add(identity)
            if suffix in {".sh", ".ps1"}:
                end, end_column = shell_body_end(code_lines, index, match.end())
                params = shell_params(lines, index, end, suffix, match.end(), end_column, code_lines)
                doc, doc_range = preceding_doc(lines, index, suffix)
                functions.append((match.group(1), index + 1, end + 1, params, doc, doc_range))
                continue
            if suffix == ".rs" and pattern in {patterns[2], patterns[3]}:
                continue
            if suffix == ".rs" and re.match(r"macro(?:_rules!)?\s", code[match.start():]):
                body = "\n".join(code_lines[index:index + 10000])
                params = sorted(set("$" + name for name in re.findall(r"\$([^\W\d][\w\u0300-\u036f]*)\s*:", body)))
                doc, doc_range = claim_doc(index, match.start(), *preceding_doc(lines, index, suffix, match.start()))
                functions.append((match.group(1), index + 1, index + 1, params, doc, doc_range, rust_offsets[index] + match.start()))
                continue
            if match.lastindex and match.lastindex >= 2 and match.group(2):
                doc, doc_range = preceding_doc(lines, index, suffix)
                functions.append((match.group(1), index + 1, index + 1, [match.group(2)], doc, doc_range))
                continue
            if match.end() and code[match.end() - 1] == "(":
                open_index = match.end() - 1
            else:
                open_index = code.find("(", match.start())
            if open_index < 0:
                continue
            seen_open.add(open_index)
            end = balanced_end(code_lines, index, open_index)
            if not end:
                continue
            end_line, end_col = end
            if end_line == index:
                params_text = code[open_index + 1:end_col]
            else:
                parts = [code[open_index + 1:]]
                parts.extend(code_lines[index + 1:end_line])
                parts.append(code_lines[end_line][:end_col])
                params_text = "\n".join(parts)
            if suffix in {".js", ".jsx", ".ts", ".tsx"} and match.group(1) in {"for", "if", "while"}:
                params = params_text.strip()
                if match.group(1) == "for" and (params.startswith(("const ", "let ", "var ")) or ";" in params or re.search(r"\s+(?:of|in)\s+", params)):
                    continue
                if match.group(1) in {"if", "while"} and params and not re.fullmatch(r"(?:\.\.\.)?[A-Za-z_$][\w$]*(?:\s*:\s*[^,=]+)?(?:\s*=\s*[^,]+)?(?:\s*,\s*(?:\.\.\.)?[A-Za-z_$][\w$]*(?:\s*:\s*[^,=]+)?(?:\s*=\s*[^,]+)?)*", params):
                    continue
            if suffix in {".js", ".jsx", ".ts", ".tsx"} and match.group(1) == "return":
                if not code_lines[end_line][end_col + 1:].lstrip().startswith("=>"):
                    continue
            if suffix in {".js", ".jsx", ".ts", ".tsx"} and pattern is patterns[-1]:
                rest = "\n".join(code_lines[end_line:end_line + 3])[end_col:]
                if "{" not in rest.split(";", 1)[0] and not re.match(r"\)?\s*:\s*[^;{}]+[;}]", rest):
                    continue
            body_end = end_line + 1
            if suffix == ".py":
                indent = len(line) - len(line.lstrip())
                for probe in range(end_line + 1, len(lines)):
                    if lines[probe].strip() and len(lines[probe]) - len(lines[probe].lstrip()) <= indent:
                        break
                    body_end = probe + 1
            else:
                depth = 0
                started = False
                for probe in range(end_line, len(lines)):
                    masked = code_lines[probe]
                    depth += masked.count("{") - masked.count("}")
                    started = started or "{" in masked
                    body_end = probe + 1
                    if started and depth <= 0:
                        break
                    if not started and ";" in masked:
                        break
            doc, doc_range = claim_doc(index, match.start(), *preceding_doc(lines, index, suffix, match.start()))
            same_line = same_line_block_doc(lines[index], open_index)
            if same_line:
                doc = "\n".join(part for part in (doc, same_line) if part)
                doc_range = doc_range or (index + 1, index + 1)
            if suffix == ".py":
                py_doc, py_range = python_doc(lines, end_line)
                if py_doc:
                    doc = "\n".join(part for part in (doc, py_doc) if part)
                    doc_range = (min(doc_range[0], py_range[0]), max(doc_range[1], py_range[1])) if doc_range else py_range
            if suffix == ".rs" and code[match.start():].startswith("type "):
                names = rust_named_pointer_params(params_text)
            else:
                names = parameter_names(params_text, suffix)
            entry = (match.group(1), index + 1, body_end, names, doc, doc_range)
            functions.append(entry + (rust_offsets[index] + match.start(),) if suffix == ".rs" else entry)
        if suffix in {".js", ".jsx", ".ts", ".tsx"}:
            for single in re.finditer(r"(?:^|[=(:,\[!&|?{};]\s*|\breturn\s+|\bexport\s+default\s+|\$\{\s*|\byield\s+)(?:async\s+)?([A-Za-z_$][\w$]*)\s*=>", code):
                if single.group(1) not in KEYWORDS and not any(item[1] == index + 1 and item[3] == [single.group(1)] for item in functions):
                    doc, doc_range = preceding_doc(lines, index, suffix)
                    functions.append(("function", index + 1, index + 1, [single.group(1)], doc, doc_range))
            for anonymous in re.finditer(r"(?:\bfunction\s*\*?\s*\(|\(\s*[^)]*\)\s*=>)", code):
                open_index = code.find("(", anonymous.start())
                end = balanced_end(code_lines, index, open_index)
                if not end:
                    continue
                names = parameter_names(code[open_index + 1:end[1]], suffix)
                if names and not any(item[1] == index + 1 and item[3] == names for item in functions):
                    doc, doc_range = preceding_doc(lines, index, suffix)
                    functions.append(("function", index + 1, index + 1, names, doc, doc_range))
        if suffix in {".ts", ".tsx"} and re.match(r"\s*\([^)]*\)\s*:", code):
            open_index = code.find("(")
            end = balanced_end(code_lines, index, open_index)
            if end:
                doc, doc_range = preceding_doc(lines, index, suffix)
                functions.append(("call", index + 1, index + 1, parameter_names(code[open_index + 1:end[1]], suffix), doc, doc_range))
        if suffix == ".go":
            generic = re.match(r"\s*func\s+([^\W\d_]\w*)\s*\[", code)
            if generic and "(" not in code:
                joined = "\n".join(code_lines[index:index + 6])
                bracket = joined.find("[")
                depth = 0
                position = bracket
                while position < len(joined):
                    depth += (joined[position] == "[") - (joined[position] == "]")
                    position += 1
                    if depth == 0:
                        break
                rest = joined[position:].lstrip()
                if rest.startswith("("):
                    close = rest.find(")")
                    if close > 0:
                        doc, doc_range = preceding_doc(lines, index, suffix)
                        functions.append((generic.group(1), index + 1, index + 1, parameter_names(rest[1:close], suffix), doc, doc_range))
            for name, open_index, start_column in go_callables(code):
                if open_index in seen_open:
                    continue
                seen_open.add(open_index)
                end = balanced_end(code_lines, index, open_index)
                if not end:
                    continue
                end_line, end_col = end
                if end_line == index:
                    params_text = code[open_index + 1:end_col]
                else:
                    parts = [code[open_index + 1:]]
                    parts.extend(code_lines[index + 1:end_line])
                    parts.append(code_lines[end_line][:end_col])
                    params_text = "\n".join(parts)
                doc, doc_range = preceding_doc(lines, index, suffix)
                same_line = same_line_block_doc(lines[index], start_column)
                if same_line:
                    doc = "\n".join(part for part in (doc, same_line) if part)
                    doc_range = doc_range or (index + 1, index + 1)
                functions.append((name, index + 1, end_line + 1, parameter_names(params_text, suffix), doc, doc_range))
    if suffix == ".rs":
        joined_code = "\n".join(code_lines)
        string_code = "\n".join(mask_multiline(lines, ".rs"))
        offsets = [0]
        for item in code_lines:
            offsets.append(offsets[-1] + len(item) + 1)
        # @param offset: source offset.
        line_at = lambda offset: max(0, min(len(lines) - 1, bisect.bisect_right(offsets, offset) - 1))
        declaration_offsets = {item[6] for item in functions if len(item) > 6}
        for declaration in re.finditer(r"\bfn\s+(?:r#)?([^\W\d]\w*)\s*", joined_code):
            if declaration.start() in declaration_offsets:
                continue
            position = declaration.end()
            if position < len(joined_code) and joined_code[position] == "<":
                depth = {"(": 0, "[": 0, "{": 0}
                pairs = {")": "(", "]": "[", "}": "{"}
                angle_depth = 0
                while position < len(joined_code):
                    char = joined_code[position]
                    if char in depth:
                        depth[char] += 1
                    elif char in pairs and depth[pairs[char]] > 0:
                        depth[pairs[char]] -= 1
                    elif char == "<" and not any(depth.values()):
                        if joined_code[position:position + 2] in {"<<", "<="}:
                            position += 1
                        else:
                            angle_depth += 1
                    elif char == ">" and not any(depth.values()) and angle_depth > 0:
                        if joined_code[position - 1:position] not in {"-", "="} and joined_code[position:position + 2] != ">=":
                            angle_depth -= 1
                            if angle_depth == 0:
                                position += 1
                                break
                    position += 1
                if angle_depth:
                    continue
            while position < len(joined_code) and joined_code[position].isspace():
                position += 1
            if position >= len(joined_code) or joined_code[position] != "(":
                continue
            depth = 0
            close = None
            for probe in range(position, len(joined_code)):
                depth += (joined_code[probe] == "(") - (joined_code[probe] == ")")
                if depth == 0:
                    close = probe
                    break
            if close is None:
                continue
            start_line = line_at(declaration.start())
            end_line = line_at(close)
            body_end = end_line + 1
            brace_depth = 0
            started = False
            for probe in range(end_line, len(lines)):
                masked = code_lines[probe]
                brace_depth += masked.count("{") - masked.count("}")
                started = started or "{" in masked
                body_end = probe + 1
                if started and brace_depth <= 0:
                    break
                if not started and ";" in masked:
                    break
            doc, doc_range = claim_doc(start_line, declaration.start() - offsets[start_line], *preceding_doc(lines, start_line, suffix, declaration.start() - offsets[start_line]))
            open_line = line_at(position)
            same_line = same_line_block_doc(lines[open_line], position - offsets[open_line])
            if same_line:
                doc = "\n".join(part for part in (doc, same_line) if part)
                doc_range = doc_range or (open_line + 1, open_line + 1)
            names = parameter_names(joined_code[position + 1:close], suffix)
            functions.append((declaration.group(1), start_line + 1, body_end, names, doc, doc_range, declaration.start()))
        for start, params_start, params_end, body_start in rust_closure_candidates(joined_code):
            params_text = joined_code[params_start:params_end].strip()
            if not params_text or "=>" in params_text or follows_a_string(lines, code_lines, line_at(start), start - offsets[line_at(start)]):
                continue
            if not rust_closure_stored(joined_code, start, body_start):
                continue
            names = [name for name in parameter_names(params_text, suffix) if name != "_"]
            if not names:
                continue
            index = line_at(start)
            doc, doc_range = rust_closure_doc(lines, string_code, joined_code, offsets, start, names)
            end_line = line_at(rust_closure_end(joined_code, body_start)) + 1
            functions.append(("closure", index + 1, end_line, names, doc, doc_range))
        alias_pointers = rust_type_alias_pointer_offsets(joined_code)
        for pointer in re.finditer(r"\b(?:fn|Fn|FnMut|FnOnce)\s*\(", joined_code):
            open_index = pointer.end() - 1
            depth = 0
            end = None
            for position in range(open_index, len(joined_code)):
                if joined_code[position] == "(":
                    depth += 1
                elif joined_code[position] == ")":
                    depth -= 1
                    if depth == 0:
                        end = position
                        break
            if end is None:
                continue
            names = rust_named_pointer_params(joined_code[open_index + 1:end])
            if not names:
                continue
            index = line_at(pointer.start())
            type_alias = pointer.start() in alias_pointers and any(item[1] == index + 1 and item[3] == names for item in functions)
            if type_alias:
                continue
            doc, doc_range = rust_closure_doc(lines, string_code, joined_code, offsets, pointer.start(), names)
            documented = documented_params(doc)
            outer = [item for item in functions if item[0] not in {"closure", "fn"} and len(item) > 6 and re.match(r"(?:(?:pub(?:\s*\([^)]*\))?|async|unsafe|const|extern|default)\s+)*fn\b", joined_code[item[6]:]) and item[1] <= index + 1 <= item[2] and item[4] == doc and item[5] and doc_range and item[5][:2] == doc_range[:2]]
            if outer and not any(name in documented and name not in outer[0][3] for name in names):
                doc, doc_range = "", None
            functions.append(("fn", index + 1, line_at(end) + 1, names, doc, doc_range))
    return functions


def _split_lines(text):
    """@param text: source text."""
    parts = re.split(r"\r\n|\r|\n", text)
    return parts[:-1] if parts and parts[-1] == "" else parts


class _TagMatch:
    """HTML tag match with regex-style groups."""

    def __init__(self, source, start, end, slash, name, attrs):
        """@param source: text. @param start: start. @param end: end.
        @param slash: slash. @param name: tag. @param attrs: attributes."""
        self._source, self._start, self._end = source, start, end
        self._groups = (source[start:end], slash, name, attrs)

    def group(self, index=0):
        """@param index: group index."""
        return self._groups[index]

    def start(self, index=0):
        """@param index: group index."""
        return self._start if index == 0 else self._start + self._groups[0].find(self._groups[index])

    def end(self, index=0):
        """@param index: group index."""
        return self._end if index == 0 else self.start(index) + len(self._groups[index])


class _TagScanner:
    """HTML tag tokenizer: quotes open only in attribute value position."""

    def _parse(self, source, start):
        """@param source: scanned text. @param start: bracket offset."""
        index = start + 1
        slash = ""
        if index < len(source) and source[index] == "/":
            slash, index = "/", index + 1
        if index >= len(source) or not ("a" <= source[index].lower() <= "z"):
            return None, False
        name_start = index
        while index < len(source) and source[index] not in " \t\n\f\r/>":
            index += 1
        name, attrs_start, state = source[name_start:index], index, "before_name"
        while index < len(source):
            char = source[index]
            if state == "before_value" and char in "\"'":
                close = source.find(char, index + 1)
                if close < 0:
                    return None, True
                index, state = close + 1, "after_quoted"
                continue
            if char == ">":
                return _TagMatch(source, start, index + 1, slash, name, source[attrs_start:index]), False
            if char in " \t\n\f\r":
                state = "before_value" if state == "before_value" else "after_name" if state == "name" else "before_name" if state in {"unquoted", "after_quoted"} else state
            elif state == "before_name":
                state = "before_name" if char == "/" else "name"
            elif state == "name":
                state = "before_value" if char == "=" else "before_name" if char == "/" else "name"
            elif state == "after_name":
                state = "before_value" if char == "=" else "name"
            elif state == "before_value":
                state = "unquoted"
            elif state == "after_quoted":
                state = "before_name" if char == "/" else "name"
            index += 1
        return None, False

    def search(self, source, pos=0):
        """@param source: scanned text. @param pos: start offset."""
        index = source.find("<", pos)
        while index >= 0:
            match, _ = self._parse(source, index)
            if match:
                return match
            index = source.find("<", index + 1)
        return None

    def finditer(self, source, pos=0):
        """@param source: scanned text. @param pos: start offset."""
        index = pos
        while True:
            match = self.search(source, index)
            if not match:
                return
            yield match
            index = match.end()

    def unterminated(self, source, pos=0):
        """@param source: scanned text. @param pos: start offset."""
        index = source.find("<", pos)
        while index >= 0:
            match, bad = self._parse(source, index)
            if bad:
                return index
            index = source.find("<", (match.end() if match else index + 1))
        return None


def mask_doc_code(doc):
    """@param doc: documentation comment text."""
    lines = doc.split("\n")
    markers = []
    for line in lines:
        marker = re.match(r"\s*(?:///?|/\*\*?|\*|#)?[ \t]*(?:>[ \t]*|[-+*][ \t]+|\d+[.)][ \t]+)*(```+|~~~+)(.*)$", line)
        if marker and marker.group(1)[0] == "`" and "`" in marker.group(2):
            marker = None
        markers.append(marker)
    contents = []
    for line in lines:
        marked = re.match(r"\s*(?:///?|/\*\*?|\*|#)(?: (?![ \t])| (?=[ \t]))?(.*)$", line)
        if re.fullmatch(r"(?:(?:\*[ \t]*){3,}|(?:_[ \t]*){3,}|(?:-[ \t]*){3,})", line.strip()):
            marked = None
        text = marked.group(1) if marked else line
        while re.match(r" {0,3}> ?", text):
            text = re.sub(r" {0,3}> ?", "", text, count=1)
        contents.append((text, True) if marked else (text, False))
    indents = [len(re.match(r"[ \t]*", text).group(0).expandtabs(4)) for text, _ in contents]
    plain = [indents[i] for i in range(1, len(lines)) if (lines[i].strip() or i == len(lines) - 1) and not contents[i][1]]
    baseline = min(plain) if plain else 0
    kept = []
    fence = None
    inline_fence = None
    indented = False
    previous_blank = True
    for index, line in enumerate(lines):
        marker = markers[index]
        if fence is not None:
            kept.append("")
            if marker and marker.group(1)[0] == fence[0] and len(marker.group(1)) >= len(fence) and not marker.group(2).strip():
                fence = None
                previous_blank = True
            continue
        if inline_fence is not None:
            kept.append("")
            if marker and marker.group(1)[0] == inline_fence[0] and len(marker.group(1)) >= len(inline_fence) and not marker.group(2).strip():
                inline_fence = None
                previous_blank = True
            continue
        if not contents[index][0].strip():
            kept.append(line)
            previous_blank = True
            continue
        indent = indents[index] - (0 if contents[index][1] else baseline)
        if indent >= 4 and (indented or previous_blank):
            indented = True
            kept.append("")
            previous_blank = False
            continue
        indented = False
        previous_blank = False
        if marker:
            fence = marker.group(1)
            kept.append("")
            continue
        kept.append(line)
        thematic = re.sub(r"(?:[-+*][ \t]+|\d+[.)][ \t]+)", "", contents[index][0].strip(), count=1)
        if re.match(r"(?:#{1,6}(?:\s|$)|=+\s*$|-+\s*$)", contents[index][0].strip()) or (indent < 4 and (re.match(r"(?:(?:\*[ \t]*){3,}|(?:_[ \t]*){3,}|(?:-[ \t]*){3,})$", contents[index][0].strip()) or re.match(r"(?:(?:\*[ \t]*){3,}|(?:_[ \t]*){3,}|(?:-[ \t]*){3,})$", thematic))):
            previous_blank = True
        runs = list(re.finditer(r"```+|~~~+", line))
        if len(runs) == 1:
            intro = runs[0]
            rest = line[intro.end():]
            if rest.rstrip().endswith((".", "…")) and re.search(r"(?:\)|ignore|should[-_]panic(?:\([^)]*\))?|no[-_]run|compile[-_]fail|allow[-_]fail|does[-_]not[-_]compile|editable|linenums|edition\d{4}|rust|rs|javascript|js|typescript|ts|python3?|py|java|cpp|go|sh|bash|json|toml|ya?ml|html|css|sql|markdown|md|text|txt|zig|nim|crystal|gleam)(?:[ \t]*[.…])+$", rest.rstrip(), re.I):
                rest = re.sub(r"(?:[ \t]*[.…])+$", "", rest.rstrip()).rstrip()
            token = r"(?:=|(?=[^\s]*[A-Za-z0-9])[^\s`~!?]*[^\s`~!?.…])"
            info = re.fullmatch(r"\s*(?:" + token + r"[ \t]+)*" + token + r"\s*(?:\*/)?\s*", rest)
            lang = re.match(r"\s+(?:rust|rs|javascript|js|typescript|ts|jsx|tsx|python3?|py|java|c\+\+|c#|cpp|cs|go|golang|sh|bash|zsh|shell|jsonc?|toml|ya?ml|xml|html|css|scss|sql|markdown|md|text|txt|diff|ruby|rb|php|swift|kotlin|kt|scala|haskell|hs|lua|perl|pl|dart|elixir|erlang|clojure|clj|julia|jl|groovy|gradle|dockerfile|makefile|cmake|ini|cfg|conf|env|regex|graphql|proto(?:buf)?|wasm|wat|asm|mermaid|plantuml|dot|console|terminal|powershell|ps1|zig|nim|crystal|gleam|r)(?=[\s,]|$)", rest, re.I)
            attr = re.search(r"(?:^|[\s,])(?:ignore|should[-_]panic(?:\([^)]*\))?|no[-_]run|compile[-_]fail|allow[-_]fail|does[-_]not[-_]compile|editable|linenums|edition\d{4})(?=[\s,]|$)", rest, re.I) and not re.match(r"\s+(?:to|for|in|on|as|an?|the|with|and|or|when|if|is|are|be|by|at|from|into)[\s,]", rest, re.I)
            if not rest.strip() or (info and (not rest[:1].isspace() or lang or attr)) or re.search(r"(?::|—|–|\s-)\s*$", line[:intro.start()]):
                kept[-1] = line[:intro.start()]
                inline_fence = intro.group(0)
    text = "\n".join(kept)
    def mask_html(match):
        """@param match: HTML code or comment match."""
        group = 2 if match.group(2) is not None else 4
        body = match.group(group) or ""
        name = re.fullmatch(r"\[?\*{0,2}(?:r#)?(?:\$?[_$]*[^\W\d_][\w$\u0300-\u036f]*|\$?\d+|\$@|\$\*|\$|_)(?:=[^\]\s]*)?\*?\]?", body.strip())
        tag = (match.group(1) or match.group(3)).lower()
        if name and tag in {"code", "pre"} and re.search(r"@param[ \t]+$", text[:match.start()]):
            return " " * (match.start(group) - match.start()) + body + " " * (match.end() - match.end(group))
        return re.sub(r"[^\n]", " ", match.group(0))
    def mask_comment(match):
        """@param match: HTML comment match."""
        return re.sub(r"[^\n]", " ", match.group(0))
    def mask_comment_keep_raw(match):
        """@param match: HTML comment match."""
        def keep(match):
            """@param match: comment character match."""
            return match.group(0) if match.group(0).startswith("<") else " "
        return re.sub(r"</(?:script|style|title|textarea)\s*>|[^\n]", keep, match.group(0), flags=re.I)
    def mask_comments(source):
        """@param source: documentation text."""
        out, index = [], 0
        for match in re.finditer(r"<!--->|<!-->|<!--(.*?)--!?>|<!--(.*)|<!\[CDATA\[.*?\]\]>|<!\[CDATA\[.*?>|<\?.*?>|<![^>]*>|</[^A-Za-z][^>]*>", source, flags=re.S):
            if match.start() < index:
                continue
            before = re.sub(r"\"[^\"]*\"|'[^']*'", " ", "".join(out) + source[index:match.start()]).lower()
            plain = re.search(r"<plaintext(?=[\s/>])", before)
            if plain and before.rfind("<", 0, plain.start()) <= before.rfind(">", 0, plain.start()) and not re.search(r"<(script|style|title|textarea|xmp|template|svg|math)(?=[\s/>])[^>]*>(?!.*</\1(?:\s[^>]*)?/?>)", before[:plain.start()], flags=re.S):
                continue
            if match.group(0).startswith("<![CDATA["):
                stack = []
                for tag in re.finditer(r"<(/?)(svg|math|foreignobject|annotation-xml|text|mtext|mi|mo|mn|ms|tspan|textpath|defs)(?=[\s/>])[^>]*?(/?)>", before):
                    if tag.group(1):
                        for pos in range(len(stack) - 1, -1, -1):
                            if stack[pos] == tag.group(2):
                                del stack[pos:]; break
                    elif not tag.group(3):
                        stack.append(tag.group(2))
                foreign = any(name in {"svg", "math"} for name in stack) and any(name in {"text", "mtext", "mi", "mo", "mn", "ms"} for name in stack[max(pos for pos, name in enumerate(stack) if name in {"svg", "math"}):]) if any(name in {"svg", "math"} for name in stack) else False
                if re.search(r"<(?:text|mtext)(?=[\s/>])[^>]*>.*?<(span|div|p|b|i|a|blockquote|pre|ul|ol|li|table|form|h1|h2|h3|h4|h5|h6|section|article|header|footer|nav|main|figure|figcaption|dl|dt|dd|fieldset|address|hr|br|font|center|listing|menu|dir|search|summary|details|dialog)(?=[\s/>])", before):
                    foreign = False
                if "annotation-xml" in stack and not re.search(r"<annotation-xml[^>]*(?<![-\w])encoding\s*=\s*(?:\"(?:text/html|application/xhtml\+xml)\"|'(?:text/html|application/xhtml\+xml)'|(?:text/html|application/xhtml\+xml))(?=[\s/>])", html.unescape(source[:match.start()]).lower()):
                    foreign = False
                    end_whole = True
                else:
                    end_whole = False
                foreign = foreign and not ("defs" in stack and "svg" in stack and "mtext" not in stack) and not re.search(r"<mtext(?=[\s/>])[^>]*>\s*<([A-Za-z][^\s/>]*)[^>]*>(?!.*</\1\s*>)", before) and not any(name in {"foreignobject", "annotation-xml"} for name in stack[max(pos for pos, name in enumerate(stack) if name in {"svg", "math"}):]) and any(name in {"text", "mtext", "tspan", "textpath"} for name in stack)
                if foreign:
                    continue
                end = match.end() if end_whole or ("defs" in stack and "svg" in stack and "mtext" not in stack) or foreign or (any(name in {"svg", "math"} for name in stack) and not any(name in {"foreignobject", "annotation-xml"} for name in stack) and not re.search(r"<mtext(?=[\s/>])[^>]*>\s*<([A-Za-z][^\s/>]*)[^>]*>(?!.*</\1\s*>)", before)) else source.find(">", match.start()) + 1
                out.append(source[index:match.start()]); out.append(re.sub(r"[^\n]", " ", source[match.start():end])); index = end; continue
            if any((re.search(r"<" + raw + r"(?=[\s/>])[^>]*>(?!.*</" + raw + r"(?:\s[^>]*)?/?>)", before, flags=re.S)) for raw in ("script", "style", "title", "textarea", "xmp", "iframe", "noembed", "noframes")):
                continue
            out.append(source[index:match.start()]); out.append(mask_comment_keep_raw(match)); index = match.end()
        out.append(source[index:])
        return "".join(out)
    text = mask_comments(text)
    def non_rendered(tag, attrs, inherited=None):
        """@param tag: element name. @param attrs: attribute text. @param inherited: inherited custom properties."""
        if tag in {"script", "style", "template", "title", "iframe", "noembed", "noframes"}:
            return True
        def css_unescape(value):
            """@param value: CSS identifier text."""
            def repl(match):
                """@param match: CSS escape match."""
                if match.group(1):
                    point = int(match.group(1), 16)
                    char = chr(point) if 0 < point <= 0x10FFFF and not 0xD800 <= point <= 0xDFFF else "\ufffd"
                else:
                    char = match.group(2)
                return "\ue000" if char in " \t\n\r\f!;:()[]{},\"'/*" else char
            return re.sub(r"\\(?:([0-9a-fA-F]{1,6})(?:\r\n|[ \t\n\r\f])?|(.))", repl, value, flags=re.S)
        def declarations(value):
            """@param value: style attribute text."""
            out, buf, quote, depth, index = [], [], None, 0, 0
            while index < len(value):
                char = value[index]
                if quote:
                    buf.append(char)
                    if char == "\\" and index + 1 < len(value):
                        buf.append(value[index + 1]); index += 1
                    elif char == quote:
                        quote = None
                elif value.startswith("/*", index):
                    close = value.find("*/", index + 2)
                    buf.append(" ")
                    index = len(value) if close < 0 else close + 1
                elif char in "\"'":
                    quote = char; buf.append(char)
                elif char == "\\" and index + 1 < len(value):
                    buf.append(value[index:index + 2]); index += 1
                elif char == "(":
                    depth += 1; buf.append(char)
                elif char == ")":
                    depth = max(0, depth - 1); buf.append(char)
                elif char == ";" and not depth:
                    out.append("".join(buf)); buf = []
                else:
                    buf.append(char)
                index += 1
            out.append("".join(buf))
            return out
        hidden, display, seen, custom, until_found, visibility, css_vis = False, None, set(), {name: (val, False) for name, (val, _) in (inherited or {}).items()}, False, None, None
        for attr in re.finditer(r"(?:^|(?<=[ \t\n\f\r /]))([A-Za-z_:][\w:.-]*)(?=[ \t\n\f\r=/>]|$)(?:[ \t\n\f\r]*=[ \t\n\f\r]*(?:\"([^\"]*)\"|'([^']*)'|([^ \t\n\f\r\"'=<>`]+)))?", attrs):
            name = attr.group(1).lower()
            if name in seen:
                continue
            seen.add(name)
            if name == "hidden":
                hidden = True
                val = next((group for group in attr.groups()[1:] if group is not None), "")
                until_found = html.unescape(val).lower() == "until-found"
            if name != "style":
                continue
            value = next((group for group in attr.groups()[1:] if group is not None), "")
            parsed = []
            for declaration in declarations(html.unescape(value)):
                prop, sep, val = declaration.partition(":")
                if sep:
                    name = css_unescape(prop.strip(" \t\n\r\f"))
                    parsed.append((name if name.startswith("--") else name.lower(), val.strip(" \t\n\r\f")))
            for prop, val in parsed:
                if prop.startswith("--"):
                    clean = css_unescape(val)
                    imp = bool(re.search(r"![ \t\n\r\f]*important$", clean, flags=re.I))
                    clean = re.sub(r"![ \t\n\r\f]*important$", "", clean, flags=re.I).strip(" \t\n\r\f")
                    if clean.lower() in {"inherit", "unset"} and prop in (inherited or {}):
                        custom[prop] = (inherited or {})[prop]
                    elif clean.lower() in {"inherit", "unset"}:
                        custom[prop] = ("initial", imp)
                    elif prop not in custom or imp or not custom[prop][1]:
                        custom[prop] = (clean, imp)
            graph = {name: set(re.findall(r"var\(\s*(--[\w-]+)", val[0], flags=re.I)) for name, val in custom.items()}
            def reaches(start, target, seen):
                """@param start: property name. @param target: property name. @param seen: visited names."""
                return target in graph.get(start, set()) or any(dep not in seen and reaches(dep, target, seen | {dep}) for dep in graph.get(start, set()))
            cyclic = {name for name in graph if reaches(name, name, {name})}
            def resolve(val, seen=()):
                """@param val: display value. @param seen: custom properties in use."""
                out, index = [], 0
                while True:
                    match = re.search(r"var\(", val[index:], flags=re.I)
                    if not match:
                        out.append(val[index:]); return "".join(out)
                    start = index + match.start()
                    out.append(val[index:start])
                    depth, scan = 1, start + 4
                    while scan < len(val) and depth:
                        depth += (val[scan] == "(") - (val[scan] == ")")
                        scan += 1
                    inner = val[start + 4:scan - 1] if depth == 0 else val[start + 4:]
                    name, sep, fallback = inner.partition(",")
                    name = css_unescape(name.strip(" \t\n\r\f"))
                    if name in seen or name in cyclic or custom.get(name, ("",))[0].lower() == "initial":
                        result = "\ue000"
                    elif name in custom:
                        result = resolve(custom[name][0], seen + (name,))
                    elif sep:
                        result = resolve(fallback.strip(" \t\n\r\f"), seen)
                    else:
                        result = "\ue000" if seen else "initial"
                    if "\ue000" in result and sep and name not in seen:
                        result = resolve(fallback.strip(" \t\n\r\f"), seen)
                    out.append(result)
                    index = scan
            for prop, raw in parsed:
                if prop not in {"display", "all", "content-visibility", "visibility"}:
                    continue
                val = css_unescape(raw)
                important = bool(re.search(r"![ \t\n\r\f]*important$", val, flags=re.I))
                val = re.sub(r"![ \t\n\r\f]*important$", "", val, flags=re.I).strip(" \t\n\r\f")
                known_env = {"safe-area-inset-top", "safe-area-inset-right", "safe-area-inset-bottom", "safe-area-inset-left", "safe-area-max-inset-top", "safe-area-max-inset-right", "safe-area-max-inset-bottom", "safe-area-max-inset-left", "titlebar-area-x", "titlebar-area-y", "titlebar-area-width", "titlebar-area-height", "keyboard-inset-top", "keyboard-inset-right", "keyboard-inset-bottom", "keyboard-inset-left", "keyboard-inset-width", "keyboard-inset-height"}
                if re.search(r"var\((?!\s*--[\w-])|env\(\s*(?![-_a-zA-Z])", val, flags=re.I):
                    continue
                env = re.fullmatch(r"env\(\s*([\w-]+)\s*(?:,(.*))?\)", val, flags=re.S | re.I)
                if env:
                    val = env.group(2).strip(" \t\n\r\f") if env.group(2) is not None and env.group(1) not in known_env else "initial"
                had_var = bool(re.search(r"var\(", val, flags=re.I))
                val = css_unescape(resolve(val)).lower().strip(" \t\n\r\f")
                env = re.fullmatch(r"env\(\s*([\w-]+)\s*(?:,(.*))?\)", val, flags=re.S)
                if env:
                    val = env.group(2).strip(" \t\n\r\f") if env.group(2) is not None and env.group(1) not in known_env else "initial"
                tokens = val.split()
                if prop == "visibility" and val in {"visible", "hidden", "collapse", "initial", "unset", "inherit", "revert", "revert-layer"}:
                    if css_vis is None or important or not css_vis[1]:
                        css_vis = (val, important)
                    continue
                if prop == "content-visibility" and val in {"visible", "hidden", "auto", "initial", "unset", "inherit", "revert", "revert-layer"}:
                    if visibility is None or important or not visibility[1]:
                        visibility = ("visible" if val in {"initial", "unset", "inherit"} else "revert" if val.startswith("revert") else val, important)
                    continue
                valid = {"none", "block", "inline", "inline-block", "flex", "inline-flex", "grid", "inline-grid", "contents", "flow-root", "list-item", "table", "inline-table", "table-caption", "table-cell", "table-column", "table-column-group", "table-footer-group", "table-header-group", "table-row", "table-row-group", "ruby", "ruby-base", "ruby-text", "ruby-base-container", "ruby-text-container", "inline-list-item", "run-in", "-webkit-box", "-webkit-inline-box", "-moz-box", "-moz-inline-box", "-ms-flexbox", "-ms-inline-flexbox", "math", "inherit", "initial", "unset", "revert", "revert-layer"}
                outside, inside = {"block", "inline", "run-in"}, {"flow", "flow-root", "table", "flex", "grid", "ruby"}
                grammar = len(tokens) == 1 and tokens[0] in valid | {"flow"} or len(tokens) == 2 and (len(set(tokens) & outside) == 1 and len(set(tokens) & (inside | {"list-item"})) == 1 or set(tokens) <= {"flow", "flow-root", "list-item"} and "list-item" in tokens) or len(tokens) == 3 and len(set(tokens) & outside) == 1 and len(set(tokens) & {"flow", "flow-root"}) == 1 and "list-item" in tokens
                if prop == "all":
                    if val not in {"initial", "inherit", "unset", "revert", "revert-layer"}:
                        if not had_var:
                            continue
                        val = "initial"
                    else:
                        val = "revert" if val.startswith("revert") else "initial"
                    if visibility is None or important or not visibility[1]:
                        visibility = (val, important)
                        css_vis = (val, important) if val in {"initial", "unset", "inherit", "revert", "revert-layer"} else css_vis
                elif not grammar:
                    if had_var:
                        val = "initial"
                    else:
                        continue
                if prop == "content-visibility":
                    if val in {"visible", "hidden", "auto"} and (visibility is None or important or not visibility[1]):
                        visibility = (val, important)
                        css_vis = (val, important) if val in {"initial", "unset", "inherit", "revert", "revert-layer"} else css_vis
                    continue
                if display is None or important or not display[1]:
                    display = (val, important)
        return bool(css_vis and css_vis[0] in {"hidden", "collapse"}) or bool(display and display[0] == "none") or bool(visibility and visibility[0] == "hidden") or bool(until_found and visibility and visibility[0] == "revert") or (hidden and ((until_found and not (visibility and visibility[0] in {"visible", "auto", "initial"})) or (not until_found and (display is None or display[0].startswith("revert")))))
    def mask_non_rendered(source):
        """@param source: documentation text."""
        tag_re = _TagScanner()
        def keep_encoding(m):
            """@param m: attribute match."""
            return m.group(0) if m.group(0).lower().startswith("encoding") else " "
        def css_escape(m):
            """@param m: CSS escape match."""
            return chr(int(m.group(1), 16))
        void = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr"}
        raw = {"script", "style", "template", "title", "textarea", "xmp", "iframe", "noembed", "noframes", "plaintext"}
        out, index, stack = [], 0, []
        while True:
            match = tag_re.search(source, index)
            if not match:
                out.append(source[index:])
                return "".join(out)
            tag = match.group(2).lower()
            inherited = {}
            for _, props in stack:
                inherited.update(props)
            names = [name for name, _ in stack]
            svg_defs = "svg" in names and "defs" in names and (("foreignobject" not in names) or max(pos for pos,name in enumerate(names) if name=="svg") > max(pos for pos,name in enumerate(names) if name=="foreignobject")) and max(pos for pos, name in enumerate(names) if name == "svg") < max(pos for pos, name in enumerate(names) if name == "defs")
            ann = list(re.finditer(r"<annotation-xml([^>]*)>", source[:match.start()], flags=re.I))
            # @param m: Regex match.
            enc = re.search(r"(?:^|\s)encoding\s*=\s*(\"[^\"]*\"|'[^']*'|[^\s>]+)", re.sub(r"[A-Za-z_:][\w:.-]*\s*=\s*(?:\"[^\"]*\"|'[^']*')", lambda m: m.group(0) if m.group(0).lower().startswith("encoding") else " ", ann[-1].group(1)), flags=re.I) if ann else None
            annotation_html = bool(enc and html.unescape(enc.group(1)[1:-1] if enc.group(1)[:1] in "\"'" else enc.group(1)).strip("\"'").lower() in {"text/html", "application/xhtml+xml"})
            integration = any(name in {"foreignobject", "mtext"} for name in names) or ("annotation-xml" in names and annotation_html)
            if not match.group(1) and tag in {"xmp", "plaintext", "textarea"} and ((any(name in {"svg", "math"} for name in names) and not integration) or svg_defs):
                close = re.search(r"</" + tag + r"(?:\s[^>]*)?/?>", source[match.end():], flags=re.I)
                end = match.end() + close.end() if close else len(source)
                out.append(source[index:match.start()]); out.append(re.sub(r"[^\n]", " ", source[match.start():end])); index = end; continue
            if not match.group(1) and tag in {"xmp", "plaintext", "textarea"} and (not any(name in {"svg", "math"} for name in names) or integration) and not svg_defs and not non_rendered(tag, match.group(3), inherited):
                close = re.search(r"</" + tag + r"(?:\s[^>]*)?/?>", source[match.end():], flags=re.I)
                end = len(source) if tag == "plaintext" else match.end() + close.end() if close else len(source)
                out.append(source[index:end]); index = end; continue
            if not match.group(1) and not bool(re.search(r"(?:\s|\"|')/>$|^<[A-Za-z][^\s/>]*/>$", match.group(0))) and ((tag == "defs" and any(name == "svg" for name, _ in stack) and not (any(name == "foreignobject" for name, _ in stack) and max(pos for pos,(name,_) in enumerate(stack) if name=="svg") < max(pos for pos,(name,_) in enumerate(stack) if name=="foreignobject"))) or (tag == "annotation-xml" and any(name == "math" for name, _ in stack) and (not any(name in {"mtext", "mi", "mo", "mn", "ms", "annotation-xml"} for name, _ in stack) or max(pos for pos,(name,_) in enumerate(stack) if name=="math") > max(pos for pos,(name,_) in enumerate(stack) if name in {"mtext", "mi", "mo", "mn", "ms", "annotation-xml"})) and (not (enc2 := re.search(r"(?<![-\w])encoding\s*=\s*(\"[^\"]*\"|'[^']*'|[^\s>]+)", re.sub(r"[A-Za-z_:][\w:.-]*\s*=\s*(?:\"[^\"]*\"|'[^']*')", keep_encoding, match.group(3)), flags=re.I)) or html.unescape(enc2.group(1).strip("\"'")).lower() not in {"text/html", "application/xhtml+xml"}))):
                depth, scan, end, nested = 1, match.end(), len(source), []
                while True:
                    inner = tag_re.search(source, scan)
                    if not inner:
                        break
                    scan = inner.end()
                    if inner.group(1) and inner.group(2).lower() in [n for n, _ in stack] + ["svg", "math"] and inner.group(2).lower() not in nested and depth == 1 and not any(name in {"foreignobject", "mtext"} for name in nested):
                        end = inner.start(); break
                    if not inner.group(1):
                        nested.append(inner.group(2).lower())
                    elif inner.group(2).lower() in nested:
                        nested.remove(inner.group(2).lower())
                    if inner.group(2).lower() == tag and (inner.group(1) or not bool(re.search(r"(?:\s|\"|')/>$|^<[A-Za-z][^\s/>]*/>$", inner.group(0)))):
                        depth += -1 if inner.group(1) else 1
                        if not depth:
                            end = inner.end(); break
                segment = source[match.start():end]
                def font_attrs(attrs):
                    """@param attrs: font attribute text."""
                    pos, names = 0, []
                    while pos < len(attrs):
                        while pos < len(attrs) and attrs[pos] in " \t\n\f\r/":
                            pos += 1
                        match = re.match(r"=(?=[ \t\n\f\r/=>]|$)|=?[^ \t\n\f\r/=>]+", attrs[pos:])
                        if not match:
                            break
                        names.append(match.group(0).lower()); pos += match.end()
                        while pos < len(attrs) and attrs[pos] in " \t\n\f\r":
                            pos += 1
                        if pos < len(attrs) and attrs[pos] == "=":
                            pos += 1
                            while pos < len(attrs) and attrs[pos] in " \t\n\f\r":
                                pos += 1
                            if pos < len(attrs) and attrs[pos] in "\"'":
                                quote = attrs[pos]; pos += 1
                                while pos < len(attrs) and attrs[pos] != quote:
                                    pos += 1
                                pos += 1
                            else:
                                while pos < len(attrs) and attrs[pos] not in " \t\n\f\r>":
                                    pos += 1
                    return names
                breakout = next((m for m in tag_re.finditer(segment) if not m.group(1) and m.group(2).lower() in {"b","big","blockquote","body","br","center","code","dd","div","dl","dt","em","embed","font","h1","h2","h3","h4","h5","h6","head","hr","i","img","li","listing","menu","meta","nobr","ol","p","pre","ruby","s","small","span","strong","strike","sub","sup","table","tt","u","ul","var"} and (m.group(2).lower() != "font" or any(name in {"color","face","size"} for name in font_attrs(m.group(3))))), None)
                out.append(source[index:match.start()])
                if breakout:
                    out.append(re.sub(r"[^\n]", " ", segment[:breakout.start()]) + mask_non_rendered(segment[breakout.start():]))
                else:
                    out.append(re.sub(r"[^\n]", " ", segment))
                index = end; continue
            if match.group(1):
                for pos in range(len(stack) - 1, -1, -1):
                    if stack[pos][0] == tag:
                        del stack[pos:]; break
            if match.group(1) or tag in void or (bool(re.search(r"(?:\s|\"|')/>$|^<[A-Za-z][^\s/>]*/>$", match.group(0))) and any(name in {"svg", "math"} for name, _ in stack)) or not non_rendered(tag, match.group(3), inherited):
                if not match.group(1) and tag not in void and not bool(re.search(r"(?:\s|\"|')/>$|^<[A-Za-z][^\s/>]*/>$", match.group(0))):
                    if stack and ((tag == "li" and stack[-1][0] == "li") or (tag in {"dt", "dd"} and stack[-1][0] in {"dt", "dd"}) or (tag in {"h1", "h2", "h3", "h4", "h5", "h6"} and stack[-1][0] in {"h1", "h2", "h3", "h4", "h5", "h6"}) or stack[-1][0] == "p"):
                        stack.pop()
                    style = re.search(r"(?:^|[ \t\n\f\r /])style(?=[ \t\n\f\r=/>]|$)[ \t\n\f\r]*=[ \t\n\f\r]*(?:\"([^\"]*)\"|'([^']*)'|([^ \t\n\f\r>]+))", match.group(3), flags=re.I)
                    props = {}
                    if style:
                        css = re.sub(r"/\*.*?\*/", " ", html.unescape(next(g for g in style.groups() if g is not None)), flags=re.S)
                        for name, val in re.findall(r"(--[\w\\-]+)\s*:\s*([^;]+)", css):
                            # @param m: CSS escape match.
                            # @param m: CSS escape match.
                            name = re.sub(r"\\([0-9a-fA-F]{1,6})[ \t]?", lambda m: chr(int(m.group(1), 16)), name)
                            # @param m: CSS escape match.
                            val = re.sub(r"\\(.)", r"\1", re.sub(r"\\([0-9a-fA-F]{1,6})[ \t]?", lambda m: chr(int(m.group(1), 16)), val))
                            imp = bool(re.search(r"!\s*important$", val.strip(), flags=re.I))
                            val = re.sub(r"!\s*important$", "", val.strip(), flags=re.I).strip()
                            if name not in props or imp or not props[name][1]:
                                props[name] = (val, imp)
                    for name in list(props):
                        val, imp = props[name]
                        if val.lower() in {"inherit", "unset"}:
                            props[name] = inherited.get(name, ("initial", imp))
                        else:
                            for _ in range(8):
                                # @param m: var match.
                                sub = re.sub(r"var\(\s*(--[\w-]+)\s*(?:,([^)]*))?\)", lambda m: (props.get(m.group(1), inherited.get(m.group(1), ((m.group(2) or "initial").strip(), False)))[0]), val, flags=re.I)
                                if sub == val:
                                    break
                                val = sub
                            props[name] = (val, imp)
                    stack.append((tag, props))
                out.append(source[index:match.end()])
                index = match.end()
                continue
            depth, end, scan, list_depth, button_depth, script_escape, seen_start, scope_depth, inner_counts = 1, len(source), match.end(), 0, 0, 0, 0, [], {}
            if tag == "plaintext":
                out.append(source[index:match.start()]); out.append(re.sub(r"[^\n]", " ", source[match.start():])); return "".join(out)
            while True:
                inner = tag_re.search(source, scan)
                if not inner:
                    break
                name = inner.group(2).lower()
                if not inner.group(1) and name in raw and name != tag and tag not in {"script", "style", "title", "textarea", "iframe", "noembed", "noframes"}:
                    def skip_raw(raw_name, pos):
                        """@param raw_name: raw element name. @param pos: scan position."""
                        if raw_name == "plaintext":
                            return len(source)
                        nested, escape = 1, 0
                        while True:
                            close = tag_re.search(source, pos)
                            if raw_name == "script" and close:
                                for token in re.finditer(r"<!--|-->", source[pos:close.start()]):
                                    escape = 1 if token.group(0) == "<!--" and escape == 0 else 0 if token.group(0) == "-->" else escape
                            if not close:
                                return len(source)
                            pos = close.end()
                            close_name = close.group(2).lower()
                            if not close.group(1) and close_name in raw and close_name != raw_name and raw_name == "template":
                                pos = skip_raw(close_name, pos)
                                continue
                            if raw_name == "script" and not close.group(1) and close_name == "script" and escape == 1:
                                escape = 2
                                continue
                            if raw_name == "script" and close.group(1) and close_name == "script" and escape == 2:
                                escape = 1
                                continue
                            if close_name != raw_name:
                                continue
                            if close.group(1):
                                nested -= 1
                                if not nested:
                                    return pos
                            elif raw_name == "template":
                                nested += 1
                    scan = skip_raw(name, inner.end())
                    continue
                if tag == "script":
                    for token in re.finditer(r"<!--|-->", source[scan:inner.start()]):
                        script_escape = 1 if token.group(0) == "<!--" and script_escape == 0 else 0 if token.group(0) == "-->" else script_escape
                if tag == "script" and not inner.group(1) and name == "script" and script_escape == 1:
                    script_escape = 0 if "-->" in source[inner.start():inner.end()] else 2
                    scan = inner.end()
                    continue
                if tag == "script" and inner.group(1) and name == "script" and script_escape == 2:
                    script_escape = 1
                    scan = inner.end()
                    continue
                if tag == "script" and script_escape == 1 and "-->" in source[scan:inner.start()]:
                    script_escape = 0
                if not inner.group(1) and (not scope_depth and (tag != "p" or not button_depth)) and ((tag == "p" and name in {"address", "article", "aside", "blockquote", "details", "div", "dl", "fieldset", "figcaption", "figure", "footer", "form", "h1", "h2", "h3", "h4", "h5", "h6", "center", "dialog", "dir", "header", "hgroup", "hr", "listing", "main", "menu", "nav", "ol", "p", "pre", "search", "section", "summary", "table", "ul", "xmp"}) or (tag == "li" and name == "li" and not list_depth) or (tag in {"dt", "dd"} and name in {"dt", "dd"}) or (tag in {"td", "th"} and name in {"td", "th", "tr"}) or (tag in {"thead", "tbody", "tfoot", "tr", "td", "th", "caption", "colgroup"} and name in {"thead", "tbody", "tfoot", "caption", "colgroup", "tr"}) or (tag == "option" and name in {"option", "optgroup"}) or (tag in {"h1", "h2", "h3", "h4", "h5", "h6"} and name in {"h1", "h2", "h3", "h4", "h5", "h6"} and not seen_start) or (tag == "tr" and name == "tr") or (tag in {"a", "button"} and name == tag)):
                    end = inner.start()
                    break
                if tag == "li" and inner.group(1) and name in {"ul", "ol", "menu"} and not list_depth and depth == 1:
                    end = inner.start(); break
                if tag == "li" and name in {"ul", "ol", "menu"}:
                    if inner.group(1) and depth > 1:
                        depth -= 1
                    list_depth = max(0, list_depth + (-1 if inner.group(1) else 1))
                if tag == "li" and name == "li" and not inner.group(1) and list_depth:
                    depth += 1
                if name == "button":
                    button_depth = max(0, button_depth + (-1 if inner.group(1) else 1))
                if name in {"applet", "caption", "marquee", "object", "table", "td", "th", "template", "svg", "math", "annotation-xml"} and name != tag:
                    if inner.group(1):
                        for pos in range(len(scope_depth) - 1, -1, -1):
                            if scope_depth[pos] == name:
                                del scope_depth[pos:]; break
                    else:
                        scope_depth.append(name)
                if inner.group(1):
                    seen_start = max(0, seen_start - 1)
                elif name not in void:
                    seen_start += 1
                scan = inner.end()
                if not inner.group(1) and name not in void and not (inner.group(0).endswith("/>") and name in {"math", "svg", "foreignobject", "mtext", "mi", "mo", "mn", "ms", "annotation-xml", "defs"}):
                    inner_counts[name] = inner_counts.get(name, 0) + 1
                if inner.group(1) and name != tag and not scope_depth and name in [n for n, _ in stack] and not inner_counts.get(name):
                    end = inner.start(); break
                if inner.group(1) and inner_counts.get(name):
                    inner_counts[name] -= 1
                if inner.group(1):
                    pass
                if name != tag or scope_depth:
                    continue
                if inner.group(1):
                    depth -= 1
                    if not depth:
                        end = inner.end()
                        break
                elif tag not in {"script", "style", "title", "p", "li", "dt", "dd", "tr", "td", "th", "option", "h1", "h2", "h3", "h4", "h5", "h6", "a", "button", "form"}:
                    depth += 1
            out.append(source[index:match.start()])
            segment = source[match.start():end]
            if re.search(r"(?<!content-)visibility\s*:", re.sub(r"\\([0-9a-fA-F]{1,6})[ \t]?", css_escape, html.unescape(match.group(3))), flags=re.I) and non_rendered(tag, match.group(3), inherited) and not non_rendered(tag, re.sub(r"(?<!content-)visibility\s*:[^;'\"]*;?", "", re.sub(r"\\([0-9a-fA-F]{1,6})[ \t]?", css_escape, html.unescape(match.group(3))), flags=re.I), inherited) and tag not in {"script", "style", "template", "title", "iframe", "noembed", "noframes"}:
                parts, pos = [], match.end() - match.start()
                parent_custom = dict(inherited)
                for name, val in re.findall(r"(--[\w\\-]+)\s*:\s*([^;]+)", html.unescape(match.group(3))):
                    # @param m: CSS escape match.
                    name = re.sub(r"\\([0-9a-fA-F]{1,6})[ \t]?", lambda m: chr(int(m.group(1), 16)), name)
                    imp = bool(re.search(r"!\s*important$", val.strip().strip(chr(34)+chr(39)), flags=re.I))
                    val = re.sub(r"!\s*important$", "", val.strip().strip(chr(34)+chr(39)), flags=re.I).strip()
                    if name not in parent_custom or imp or not parent_custom[name][1]:
                        parent_custom[name] = (val, imp)
                found = False
                base_custom = dict(parent_custom)
                for child in tag_re.finditer(segment, pos):
                    parent_custom = dict(base_custom)
                    if child.start() < pos or child.group(1):
                        continue
                    style = re.search(r"(?:^|[ \t\n\f\r /])style(?=[ \t\n\f\r=/>]|$)[ \t\n\f\r]*=[ \t\n\f\r]*(?:\"([^\"]*)\"|'([^']*)'|([^ \t\n\f\r>]+))", child.group(3), flags=re.I)
                    if not style:
                        continue
                    css = re.sub(r"/\*.*?\*/", " ", html.unescape(next(g for g in style.groups() if g is not None)), flags=re.S)
                    open_mids = []
                    for mid in tag_re.finditer(segment[pos:child.start()]):
                        if mid.group(1):
                            for pos2 in range(len(open_mids) - 1, -1, -1):
                                if open_mids[pos2].group(2).lower() == mid.group(2).lower():
                                    del open_mids[pos2:]; break
                        elif bool(re.search(r"(?:\s|\"|')/>$|^<[A-Za-z][^\s/>]*/>$", mid.group(0))):
                            pass
                        else:
                            if open_mids and ((open_mids[-1].group(2).lower() == "p" and mid.group(2).lower() in {"div", "p", "section", "article", "ul", "ol", "table", "form", "blockquote", "pre", "h1", "h2", "h3", "h4", "h5", "h6"}) or (open_mids[-1].group(2).lower() == "li" and mid.group(2).lower() == "li") or (open_mids[-1].group(2).lower() in {"dt", "dd"} and mid.group(2).lower() in {"dt", "dd"}) or (open_mids[-1].group(2).lower() in {"h1", "h2", "h3", "h4", "h5", "h6"} and mid.group(2).lower() in {"h1", "h2", "h3", "h4", "h5", "h6"}) or (open_mids[-1].group(2).lower() in {"td", "th"} and mid.group(2).lower() in {"td", "th", "tr"}) or (open_mids[-1].group(2).lower() in {"a", "button"} and mid.group(2).lower() == open_mids[-1].group(2).lower())):
                                open_mids.pop()
                            open_mids.append(mid)
                    for mid in open_mids:
                        for name, val in re.findall(r"(--[\w\\-]+)\s*:\s*([^;]+)", mid.group(3).replace("&#47;", "/").replace("&#x2f;", "/").replace("&sol;", "/")):
                            # @param m: CSS escape match.
                            name = re.sub(r"\\([0-9a-fA-F]{1,6})[ \t]?", lambda m: chr(int(m.group(1), 16)), name)
                            # @param m: CSS escape match.
                            val = re.sub(r"\\(.)", r"\1", re.sub(r"\\([0-9a-fA-F]{1,6})[ \t]?", lambda m: chr(int(m.group(1), 16)), html.unescape(val)))
                            name = re.sub(r"\\(.)", r"\1", name)
                            imp = bool(re.search(r"!\s*important$", val.strip(), flags=re.I))
                            val = re.sub(r"!\s*important$", "", val.strip(), flags=re.I).strip()
                            if name not in parent_custom or imp or not parent_custom[name][1]:
                                parent_custom[name] = (val.strip().strip(chr(34)+chr(39)), imp)
                    vis, vis_imp = None, False
                    # @param m: CSS escape match.
                    css = re.sub(r"\\(.)", r"\1", re.sub(r"\\([0-9a-fA-F]{1,6})[ \t]?", lambda m: chr(int(m.group(1), 16)), css))
                    for decl in css.split(";"):
                        if ":" in decl and decl.split(":", 1)[0].strip().lower() == "visibility":
                            imp = bool(re.search(r"!\s*important$", decl.strip(), flags=re.I))
                            if vis is None or imp or not vis_imp:
                                vis, vis_imp = re.sub(r"!\s*important$", "", decl.split(":", 1)[1].strip(), flags=re.I).strip().lower(), imp
                    if vis:
                        var = re.match(r"var\(\s*(--[\w-]+)\s*(?:,\s*(.*))?\)$", vis)
                        if var:
                            own = dict(parent_custom)
                            for name, val in re.findall(r"(--[\w-]+)\s*:\s*([^;]+)", css):
                                imp = bool(re.search(r"!\s*important$", val.strip(), flags=re.I))
                                val = re.sub(r"!\s*important$", "", val.strip(), flags=re.I).strip()
                                if name not in own or imp or not own[name][1]:
                                    own[name] = (val, imp)
                            vis = own.get(var.group(1), ((var.group(2) or "").strip().rstrip(")"), False))[0].lower()
                            for _ in range(8):
                                inner_var = re.match(r"var\(\s*(--[\w-]+)\s*(?:,\s*(.*))?\)$", vis)
                                if not inner_var:
                                    break
                                vis = own.get(inner_var.group(1), ((inner_var.group(2) or "").strip().rstrip(")"), False))[0].lower()
                    if vis not in {"visible", "initial"}:
                        continue
                    blocked, seq_custom = False, dict(base_custom)
                    for mid in open_mids:
                        if (mid.group(2).lower() in {"svg", "math"} and not (any(name in {"mtext", "foreignobject"} for name in [m.group(2).lower() for m in open_mids]) or ("annotation-xml" in [m.group(2).lower() for m in open_mids] and "math" in [m.group(2).lower() for m in open_mids]))) or mid.group(2).lower() in {"iframe", "template", "plaintext", "script", "style", "title", "textarea", "xmp"} or (mid.group(2).lower() == "defs" and any(m.group(2).lower() == "svg" for m in open_mids) and not any(m.group(2).lower() == "foreignobject" for m in open_mids)) or (mid.group(2).lower() == "annotation-xml" and not re.search(r"(?:^|\s)encoding\s*=\s*(?:\"(?:text/html|application/xhtml\+xml)\"|'(?:text/html|application/xhtml\+xml)'|(?:text/html|application/xhtml\+xml))(?=[\s/>]|$)", re.sub(r"\w[\w:.-]*\s*=\s*(?:\"[^\"]*\"|'[^']*')", keep_encoding, mid.group(3).replace("&#47;", "/").replace("&#x2f;", "/").replace("&sol;", "/")), flags=re.I)) or (non_rendered(mid.group(2).lower(), mid.group(3), seq_custom) and not (re.search(r"(?<!content-)visibility\s*:\s*(hidden|collapse)", mid.group(3), flags=re.I) and not non_rendered(mid.group(2).lower(), re.sub(r"(?<!content-)visibility\s*:[^;'\"]*;?", "", mid.group(3), flags=re.I), seq_custom))):
                            blocked = True; break
                        for name, val in re.findall(r"(--[\w-]+)\s*:\s*([^;]+)", mid.group(3).replace("&#47;", "/").replace("&#x2f;", "/").replace("&sol;", "/")):
                            seq_custom[name] = (val.strip().strip(chr(34)+chr(39)), False)
                    if blocked:
                        continue
                    depth, vend, scan_pos = 1, child.end() if child.group(2).lower() in void or bool(re.search(r"(?:\s|\"|')/>$|^<[A-Za-z][^\s/>]*/>$", child.group(0))) else len(segment), child.end()
                    while True:
                        inner = tag_re.search(segment, scan_pos)
                        if not inner:
                            break
                        scan_pos = inner.end()
                        if not inner.group(1) and inner.group(2).lower() in {"template", "script", "style", "title", "textarea", "xmp"}:
                            raw_close = re.search(r"</" + inner.group(2).lower() + r"(?:\s[^>]*)?/?>", segment[scan_pos:], flags=re.I)
                            scan_pos = scan_pos + raw_close.end() if raw_close else len(segment)
                            continue
                        child_tag, inner_tag = child.group(2).lower(), inner.group(2).lower()
                        if not inner.group(1) and inner_tag in {"div", "p", "section", "article", "ul", "ol", "table", "form", "blockquote", "pre", "address", "aside", "details", "dialog", "dl", "fieldset", "figure", "footer", "header", "main", "menu", "nav", "search", "summary", "xmp", "center"} and any(m.group(2).lower() == "p" for m in open_mids):
                            vend = inner.start(); break
                        if not inner.group(1) and ((child_tag == "p" and inner_tag in {"div", "p", "section", "article", "ul", "ol", "table", "form", "blockquote", "pre", "h1", "h2", "h3", "h4", "h5", "h6", "address", "aside", "details", "dialog", "dl", "fieldset", "figcaption", "figure", "footer", "header", "hgroup", "hr", "listing", "main", "menu", "nav", "search", "summary", "xmp", "center", "dir"}) or (child_tag == "li" and inner_tag == "li") or (child_tag in {"dt", "dd"} and inner_tag in {"dt", "dd"}) or (child_tag in {"h1", "h2", "h3", "h4", "h5", "h6"} and inner_tag in {"h1", "h2", "h3", "h4", "h5", "h6"}) or (child_tag in {"a", "button"} and inner_tag == child_tag) or (child_tag == "option" and inner_tag in {"option", "optgroup"}) or (child_tag in {"td", "th"} and inner_tag in {"td", "th", "tr", "caption", "colgroup", "thead", "tbody", "tfoot"}) or (child_tag == "tr" and inner_tag == "tr") or (child_tag in {"thead", "tbody", "tfoot"} and inner_tag in {"thead", "tbody", "tfoot"})):
                            vend = inner.start(); break
                        if inner.group(1) and (inner_tag in {"table", "select", "ul", "ol", "menu", "dl", "div", "foreignobject", "annotation-xml", "math", "svg"} or inner_tag in [m.group(2).lower() for m in open_mids]):
                            vend = inner.start(); break
                        if inner_tag != child_tag:
                            continue
                        depth += -1 if inner.group(1) else 1
                        if not depth:
                            vend = inner.end(); break
                    parts.append(re.sub(r"[^\n]", " ", segment[pos:child.start()]))
                    child_segment = segment[child.start():vend]
                    parts.append(re.sub(r"[^\n]", " ", child_segment) if non_rendered(child.group(2).lower(), child.group(3), parent_custom) else mask_non_rendered(child_segment))
                    pos, found = vend, True
                if found:
                    parts.append(re.sub(r"[^\n]", " ", segment[pos:]))
                    out.append(re.sub(r"[^\n]", " ", segment[:match.end() - match.start()]) + "".join(parts)); index = end; continue
            out.append(re.sub(r"[^\n]", " ", segment))
            index = end
    text = mask_non_rendered(text)
    def mask_tags(source):
        """@param source: documentation text."""
        scanner, out, index = _TagScanner(), [], 0
        for match in scanner.finditer(source):
            if match.start() < index:
                continue
            out.append(source[index:match.start()])
            if not match.group(1) and match.group(2).lower() in {"code", "pre"} and not match.group(0).rstrip().endswith("/>"):
                close = next((item for item in scanner.finditer(source, match.end()) if item.group(1) and item.group(2).lower() == match.group(2).lower()), None)
                end = close.end() if close else len(source)
                body = source[match.end():close.start() if close else len(source)]
                name = re.fullmatch(r"\[?\*{0,2}(?:r#)?(?:\$?[_$]*[^\W\d_][\w$\u0300-\u036f]*|\$?\d+|\$@|\$\*|\$|_)(?:=[^\]\s]*)?\*?\]?", body.strip())
                if name and re.search(r"@param[ \t]+$", source[:match.start()]):
                    out.append(" " * (match.end() - match.start()) + body + " " * (end - match.end() - len(body)))
                else:
                    out.append(re.sub(r"[^\n]", " ", source[match.start():end]))
                index = end
            else:
                out.append(re.sub(r"[^\n]", " ", match.group(0)))
                index = match.end()
        bad = scanner.unterminated(source, index)
        if bad is not None:
            out.append(source[index:bad]); out.append(re.sub(r"[^\n]", " ", source[bad:])); index = len(source)
        out.append(source[index:])
        return "".join(out)
    text = mask_tags(text)

    out = []
    index = 0
    while index < len(text):
        if text.startswith("\\\\", index):
            out.append("\\\\")
            index += 2
            continue
        if text.startswith("\\`", index) or text.startswith("\\@param", index):
            out.append(" ")
            index += 2
            continue
        char = text[index]
        if char == "`" or text.startswith("~~~", index):
            run = len(text[index:]) - len(text[index:].lstrip(char))
            closing = -1
            position = index + run
            while position < len(text) and (run < 3 or text[position] != "\n"):
                if text[position] != char:
                    position += 1
                    continue
                end = position + len(text[position:]) - len(text[position:].lstrip(char))
                if end - position == run:
                    closing = position
                    break
                position = end
            if closing < 0:
                out.append(text[index:index + run])
                index += run
                continue
            content = text[index + run:closing]
            blank = not any(item.isalnum() for item in content)
            name_span = re.fullmatch(r"\[?\*{0,2}(?:r#)?(?:\$?[_$]*[^\W\d_][\w$\u0300-\u036f]*|\$?\d+|\$@|\$\*|\$|_)(?:=[^\]\s]*)?\*?\]?", content.strip()) and re.search(r"@param[ \t]+$", "".join(out))
            out.append(" " * run + content + " " * run if name_span else " " * (closing + run - index) if blank else "code".ljust(closing + run - index))
            index = closing + run
            continue
        out.append(char)
        index += 1
    return "".join(out)


def documented_params(doc):
    """@param doc: documentation comment text."""
    doc = mask_doc_code(doc)
    name = r"\[?\*{0,2}(?:r#)?(\$?[_$]*[^\W\d_][\w$\u0300-\u036f]*|\$?\d+|\$@|\$\*|\$|_)(?:=[^\]\s]*)?\]?"
    found = []
    for pattern in (
        r"@param[ \t]+(?:\{(?:[^{}]|\{(?:[^{}]|\{[^{}]*\})*\})*\}[ \t]*)?" + name + r"[ \t]*[-:\u2014][ \t]*(?=\S*[^\W_])\S",
        r"(?:^|[;\n]|/\*\*?|\"\"\"|\'\'\')[ \t]*(?:///?|#|\*)?[ \t]*@param[ \t]+(?:\{(?:[^{}]|\{(?:[^{}]|\{[^{}]*\})*\})*\}[ \t]*)?" + name + r"[ \t]+(?=\S*[^\W_])(?![@\-:\u2014])\S",
    ):
        for match in re.finditer(pattern, doc, re.M):
            value = match.group(1).split(".")[0]
            if value not in found:
                found.append(value)
    return found


def check_functions(path, lines, changed, code_lines=None):
    """@param path: source path. @param lines: source lines. @param changed: changed lines. @param code_lines: masked code lines."""
    findings = []
    functions = find_functions(path, lines, code_lines)
    for name, start, end, params, doc, doc_range, *_ in functions:
        doc_start, doc_end = (doc_range[0], doc_range[1]) if doc_range else (start, end)
        if not intersects(min(start, doc_start), max(end, doc_end), changed):
            continue
        if doc_range and doc_start < start < doc_end and doc_end - doc_start + 1 > 2:
            findings.append(Finding(str(path), doc_start, "C001", "parameter documentation is split across multiple documentation units"))
        documented = documented_params(doc)
        for param in params:
            if param not in documented:
                findings.append(Finding(str(path), start, "C003", f"{name} missing @param {param}"))
        for param in documented:
            if param in params:
                continue
            nested = any(
                doc_range and other_doc_range and other_doc == doc and other_doc_range[:2] == doc_range[:2] and (len(doc_range) < 3 or len(other_doc_range) < 3 or other_doc_range[2] == doc_range[2]) and param in other_params
                for _, other_start, _, other_params, other_doc, other_doc_range, *_ in functions
            )
            if not nested and param not in {"self", "cls", "this"}:
                findings.append(Finding(str(path), start, "C004", f"{name} has unknown @param {param}"))
    return findings


def decode_git_path(raw):
    """@param raw: raw diff path."""
    raw = raw.strip().split("\t")[0]
    if raw.startswith('"') and raw.endswith('"'):
        body = raw[1:-1]
        data = bytearray()
        index = 0
        while index < len(body):
            char = body[index]
            if char == "\\" and index + 1 < len(body):
                nxt = body[index + 1]
                if nxt in "01234567":
                    digits = body[index + 1:index + 4]
                    digits = re.match(r"[0-7]{1,3}", digits).group(0)
                    data.append(int(digits, 8))
                    index += 1 + len(digits)
                    continue
                data.extend({"n": b"\n", "t": b"\t", "r": b"\r"}.get(nxt, nxt.encode()))
                index += 2
            else:
                data.extend(char.encode())
                index += 1
        raw = data.decode(errors="ignore")
    return raw[2:] if raw.startswith(("a/", "b/")) else raw


def parse_diff_details(text):
    """@param text: unified diff text."""
    changed = {}
    added = {}
    full_scan = set()
    renamed_from = {}
    current = None
    old_path = None
    line_number = 0
    remaining_old = 0
    remaining_new = 0
    for line in _split_lines(text):
        if remaining_old > 0 or remaining_new > 0:
            if line.startswith("\\"):
                continue
            if line.startswith("+"):
                if current:
                    changed.setdefault(current, set()).add(line_number)
                    added.setdefault(current, []).append(line[1:])
                line_number += 1
                remaining_new -= 1
            elif line.startswith("-"):
                if current:
                    changed.setdefault(current, set()).add(max(line_number, 1))
                remaining_old -= 1
            else:
                line_number += 1
                remaining_old -= 1
                remaining_new -= 1
            continue
        if line.startswith("diff --git "):
            rest = line[11:]
            quoted = re.match(r'("(?:[^"\\]|\\.)*") ("(?:[^"\\]|\\.)*")$', rest)
            if quoted:
                old_path = decode_git_path(quoted.group(1))
                current = decode_git_path(quoted.group(2))
            else:
                match = re.match(r'a/(.+) b/(.+)$', rest)
                if match and match.group(1) != match.group(2):
                    parts = rest.split(" b/")
                    for index in range(1, len(parts)):
                        left = " b/".join(parts[:index])[2:]
                        right = " b/".join(parts[index:])
                        if left == right:
                            match = re.match(r'a/(.+) b/(.+)$', "a/" + left + " b/" + right)
                            break
                current = decode_git_path("b/" + match.group(2)) if match else None
                old_path = decode_git_path("a/" + match.group(1)) if match else None
        elif line.startswith("rename from ") or line.startswith("copy from "):
            old_path = decode_git_path(line.split(" from ", 1)[1])
        elif line.startswith("rename to ") or line.startswith("copy to "):
            current = decode_git_path(line.split(" to ", 1)[1])
            changed.setdefault(current, {1})
            full_scan.add(current)
            if old_path:
                renamed_from[current] = old_path
        elif line.startswith("old mode ") or line.startswith("new mode "):
            if current:
                changed.setdefault(current, {1})
                full_scan.add(current)
        elif line.startswith("--- "):
            raw = decode_git_path(line[4:])
            old_path = None if raw == "/dev/null" else raw
        elif line.startswith("+++ "):
            raw = decode_git_path(line[4:])
            if raw == "/dev/null":
                if old_path:
                    changed.setdefault(old_path, {1})
                current = None
            else:
                current = raw
                changed.setdefault(current, set())
        elif line.startswith("Binary files ") and " differ" in line:
            match = re.search(r"Binary files (?:a/)?(.+?) and (?:b/)?(.+?) differ", line)
            if match:
                changed.setdefault(match.group(2), {1})
                full_scan.add(match.group(2))
        elif line.startswith("@@"):
            match = re.search(r"-(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))?", line)
            if match:
                remaining_old = int(match.group(2) or 1)
                line_number = int(match.group(3))
                remaining_new = int(match.group(4) or 1)
    return changed, added, full_scan, renamed_from


def parse_diff(text):
    """@param text: unified diff text."""
    return parse_diff_details(text)[0]


def scan_file(path, changed, suffix_override=None):
    """@param path: source path. @param changed: changed lines or None. @param suffix_override: forced suffix."""
    raw = path.read_text(errors="ignore").lstrip("\ufeff")
    marks = {}
    normalized = []
    for char in unicodedata.normalize("NFC", raw):
        if unicodedata.category(char).startswith("M"):
            marks.setdefault(char, "a" + str(len(marks)))
            normalized.append(marks[char])
        else:
            normalized.append(char)
    lines = _split_lines("".join(normalized))
    suffix = suffix_override or canonical_suffix(path)
    masked = mask_python_strings(lines) if suffix == ".py" else mask_multiline(lines, suffix)
    code_lines = mask_line_comments(mask_block_comments(masked, suffix), suffix)
    probe = path.with_name(path.name + suffix_override) if suffix_override else path
    findings = check_line_comments(probe, masked, changed)
    findings.extend(check_block_comments(probe, masked, changed, lines))
    findings.extend(check_functions(probe, lines, changed, code_lines))
    if suffix_override:
        findings = [Finding(str(path), item.line, item.code, item.message) for item in findings]
    # @param item: finding.
    return sorted(set(findings), key=lambda item: (item.path, item.line, item.code, item.message))


def decode_rust_string(value):
    """@param value: Rust string literal content."""
    def decode_match(match):
        """@param match: escape match."""
        return chr(int(match.group(1), 16))
    value = re.sub(r"\\u\{([0-9a-fA-F]+)\}", decode_match, value)
    value = re.sub(r"\\x([0-9a-fA-F]{2})", decode_match, value)
    value = value.replace("\\\n", "").replace("\\t", "\t").replace('\\"', '"')
    return value.replace("\\\\", "\\")




def rust_strip_comments(text):
    """@param text: Rust source text."""
    chars = list(text)
    index = 0
    while index < len(text):
        if text.startswith("//", index):
            stop = text.find("\n", index)
            stop = len(text) if stop < 0 else stop
            chars[index:stop] = " " * (stop - index)
            index = stop
        elif text.startswith("/*", index):
            depth = 1
            stop = index + 2
            while stop < len(text) and depth:
                if text.startswith("/*", stop):
                    depth += 1
                    stop += 2
                elif text.startswith("*/", stop):
                    depth -= 1
                    stop += 2
                else:
                    stop += 1
            for position in range(index, stop):
                if chars[position] != "\n":
                    chars[position] = " "
            index = stop
        else:
            raw = raw_string(text, index)
            if raw:
                terminator = '"' + raw.group(1)
                stop = text.find(terminator, index + len(raw.group(0)))
                index = len(text) if stop < 0 else stop + len(terminator)
            elif text[index] == '"':
                index += 1
                while index < len(text):
                    if text[index] == "\\":
                        index += 2
                    elif text[index] == '"':
                        index += 1
                        break
                    else:
                        index += 1
            else:
                index += 1
    return "".join(chars)


def rust_include_target(span):
    """@param span: original include macro text."""
    span = rust_strip_comments(span)
    if "env!" in span:
        return None
    strings = [decode_rust_string(part) for part in re.findall(r'(?:r#*)?"([^"]*)"#*', span)]
    if not strings:
        return None
    return "".join(strings) if "concat!" in span else strings[0]


def rust_attribute_start(code, pos):
    """@param code: masked Rust source. @param pos: declaration offset."""
    start = pos
    while True:
        before = code[:start].rstrip()
        if not before.endswith("]"):
            return start
        depth = 0
        index = len(before) - 1
        while index >= 0:
            if before[index] == "]":
                depth += 1
            elif before[index] == "[":
                depth -= 1
                if depth == 0:
                    break
            index -= 1
        if index < 1 or before[index - 1] != "#":
            return start
        start = index - 1


def rust_declaration_start(code, pos):
    """@param code: masked Rust source. @param pos: module keyword offset."""
    visibility = re.search(r"\bpub(?:\s*\([^)]*\))?\s+$", code[:pos])
    return rust_attribute_start(code, visibility.start() if visibility else pos)


def rust_path_values(span):
    """@param span: original declaration text."""
    return [decode_rust_string(value) for value in re.findall(r'\bpath\s*=\s*(?:r#*)?"([^"]+)"#*', rust_strip_comments(span))]


def rust_inline_modules(code, original, pos):
    """@param code: masked Rust source. @param original: original Rust source. @param pos: declaration offset."""
    stack = []
    depth = 0
    token = re.compile(r"\bmod\s+(?:r#)?(\w+)\s*\{|[{}]")
    for match in token.finditer(code[:pos]):
        if match.group(1):
            depth += 1
            start = rust_declaration_start(code, match.start())
            span = (code.count("\n", 0, start) + 1, code.count("\n", 0, match.end()) + 1)
            stack.append((match.group(1), depth, span, rust_path_values(original[start:match.end()])))
        elif match.group(0) == "{":
            depth += 1
        else:
            if stack and stack[-1][1] == depth:
                stack.pop()
            depth -= 1
    return stack


def rust_enclosing_item_spans(code, pos):
    """@param code: masked Rust source. @param pos: declaration offset."""
    stack = []
    pairs = {")": "(", "]": "[", "}": "{"}
    segment_start = 0
    for index, char in enumerate(code[:pos]):
        if char in "([{":
            span = None
            segment = code[segment_start:index]
            found = rust_item_match(segment)
            if found and (char == "{" or found[0] == "const"):
                keyword = segment_start + found[1].start()
                qualifier = re.search(r"(?:\b(?:pub(?:\s*\([^)]*\))?|async|unsafe|const|extern(?:\s+[A-Za-z_]\w*)?|default)\s+)+$", code[:keyword])
                start = rust_attribute_start(code, qualifier.start() if qualifier else keyword)
                span = (code.count("\n", 0, start) + 1, code.count("\n", 0, index) + 1)
            stack.append((char, span, segment_start))
            segment_start = index + 1
        elif char in pairs:
            if stack and stack[-1][0] == pairs[char]:
                restored = stack.pop()[2]
                following = code[index + 1:pos].lstrip()[:1]
                segment_start = restored if char != "}" or following in ">)],.+-*/%&|^<>=!?:" else index + 1
        elif char == ";":
            segment_start = index + 1
    return [span for _, span, _ in stack if span]


def include_declarations(path, enclosing=True):
    """@param path: Rust source path. @param enclosing: also give the lines of the items around each declaration."""
    raw = path.read_text(errors="ignore").lstrip("\ufeff")
    if "include" not in raw and not re.search(r"\bmod\s+[^\s;/{]+\s*[;/]|\bmod\s*/", raw):
        return []
    marks = {}
    normalized = []
    for char in unicodedata.normalize("NFC", raw):
        if unicodedata.category(char).startswith("M"):
            marks.setdefault(char, "a" + str(len(marks)))
            normalized.append(marks[char])
        else:
            normalized.append(char)
    lines = _split_lines("".join(normalized))
    masked = mask_multiline(lines, ".rs")
    code = "\n".join(mask_line_comments(mask_block_comments(masked, ".rs"), ".rs"))
    original = "\n".join(lines)
    declarations = []
    pairs = {"(": ")", "{": "}", "[": "]"}
    for match in re.finditer(r"\binclude\s*!\s*([\(\{\[])", code):
        opener = match.end() - 1
        depth = 0
        end = len(code)
        for index in range(opener, len(code)):
            if code[index] == match.group(1):
                depth += 1
            elif code[index] == pairs[match.group(1)]:
                depth -= 1
                if depth == 0:
                    end = index + 1
                    break
        if code[end:end + 20].lstrip().startswith(";"):
            end = code.index(";", end) + 1
        start = rust_attribute_start(code, match.start())
        target = rust_include_target(original[match.start():end])
        own_span = (code.count("\n", 0, start) + 1, code.count("\n", 0, end) + 1)
        span = tuple([own_span] + (rust_enclosing_item_spans(code, match.start()) if enclosing else []))
        declarations.append((target, span))
    for match in re.finditer(r"\bmod\s+(?:r#)?(\w+)\s*;", code):
        start = rust_declaration_start(code, match.start())
        own_span = (code.count("\n", 0, start) + 1, code.count("\n", 0, match.end()) + 1)
        inline = rust_inline_modules(code, original, match.start())
        spans = tuple([own_span] + (rust_enclosing_item_spans(code, match.start()) if enclosing else []))
        base = path.parent if path.stem in {"lib", "main", "mod"} else path.parent / path.stem
        folders = [base]
        for position, (name, _, _, path_values) in enumerate(inline):
            if path_values and position == 0:
                folders = [path.parent / value for value in path_values]
            elif path_values:
                folders = [folder / value for folder in folders for value in path_values]
            else:
                folders = [folder / name for folder in folders]
        own_paths = rust_path_values(original[start:match.end()])
        candidate_groups = []
        if own_paths:
            for value in own_paths:
                if inline:
                    candidate_groups.extend([[folder / value] for folder in folders])
                else:
                    candidate_groups.append([path.parent / value, base / value])
        else:
            for folder in folders:
                candidates = [folder / (match.group(1) + ".rs"), folder / match.group(1) / "mod.rs"]
                if not inline and path.stem not in {"lib", "main", "mod"}:
                    candidates.extend([path.parent / (match.group(1) + ".rs"), path.parent / match.group(1) / "mod.rs"])
                candidate_groups.append(candidates)
        for candidates in candidate_groups:
            target = None
            for candidate in candidates:
                if candidate.is_file():
                    try:
                        target = str(candidate.relative_to(path.parent))
                    except ValueError:
                        target = str(candidate)
                    break
            declarations.append((target, spans))
    # @param item: declaration tuple.
    return sorted(declarations, key=lambda item: item[1][0][0])


def names_a_file(raw):
    """Whether a Rust source can take in a file that is no Rust source by its name. @param raw: source text."""
    return bool(re.search(r"\binclude\b|\bpath\b(?:\s|/\*.*?\*/|//[^\n]*\n)*=", raw, re.S))


def include_targets(path):
    """@param path: source path."""
    targets = []
    for target, _ in include_declarations(path, enclosing=False):
        if target and target not in targets:
            targets.append(target)
    return targets


def scan_included(path, seen, changed=None):
    """@param path: source path. @param seen: visited real paths. @param changed: changed lines."""
    findings = []
    for include, spans in include_declarations(path):
        if not include or (changed is not None and not any(start <= line <= end for start, end in spans for line in changed)):
            continue
        target = (Path(include) if Path(include).is_absolute() else path.parent / include).resolve()
        if not target.is_file() or target in seen:
            continue
        seen.add(target)
        findings.extend(scan_file(target, None, ".rs"))
        findings.extend(scan_included(target, seen))
    return findings


def main(argv=None):
    """@param argv: optional command-line arguments."""
    args = parse_args(argv)
    findings = []
    if args.diff:
        root = Path(args.root)
        changed, added, full_scan, renamed_from = parse_diff_details(Path(args.diff).read_text(errors="ignore"))
        moved_source = {name for name, old in renamed_from.items() if is_source(root / old) and not excluded(Path(old), args.exclude)}
        source_changed = [name for name in changed if is_source(root / name) and (not excluded(Path(name), args.exclude) or name in moved_source)]
        docs_changed = [name for name in changed if is_documentation(Path(name), args.exclude) and any(len(re.sub(r"[^A-Za-z0-9]", "", line)) >= 10 and not line.strip().startswith("<!--") for line in added.get(name, []))]
        reason = (args.doc_impact_reason or "").strip()
        if source_changed and not docs_changed and not (len(reason) >= 12 and re.search(r"(ticket|issue|pr|reviewer|approved)[:# ]", reason, re.I)):
            findings.append(Finding(args.diff, 1, "C006", "code changed without documentation or approved no-impact reason"))
        whole = {(root / name).resolve() for name in full_scan if name.endswith(".rs") and name in source_changed}
        for name, lines in changed.items():
            path = root / name
            if path.is_symlink():
                target = path.resolve()
                if target.is_file():
                    findings.extend(scan_file(target, None, ".rs"))
                    findings.extend(scan_included(target, {target}))
                elif target.is_dir():
                    seen_dirs = set()
                    stack = [target]
                    while stack:
                        directory = stack.pop()
                        if directory in seen_dirs:
                            continue
                        seen_dirs.add(directory)
                        for child in sorted(directory.iterdir()):
                            resolved = child.resolve()
                            if resolved.is_dir():
                                stack.append(resolved)
                            elif resolved.is_file() and is_source(resolved):
                                findings.extend(scan_file(resolved, None, ".rs" if child.is_symlink() else None))
                                findings.extend(scan_included(resolved, {resolved}))
            elif path.is_file() and is_source(path) and (not excluded(Path(name), args.exclude) or name in moved_source):
                findings.extend(scan_file(path, None if name in full_scan else lines))
                findings.extend(scan_included(path, whole | {path.resolve()}, None if name in full_scan else lines))
                if re.search(r'include\s*!\s*[\(\{\[]\s*(?:concat!\s*\([^)]*env!|[A-Za-z_]\w*\s*[\)\}\]])', path.read_text(errors="ignore")):
                    findings.append(Finding(str(path), 1, "C005", "unresolved include target requires reviewer classification"))
        changed_targets = {(root / name).resolve() for name in changed if (root / name).is_file()}
        unread = {target for target in changed_targets if not is_source(target)}
        for candidate in collect_paths([str(root)], args.exclude) if unread else []:
            if path_suffix(candidate) in SOURCE_SUFFIXES - {".rs", ".inc"} or not names_a_file(candidate.read_text(errors="ignore")):
                continue
            for include in include_targets(candidate):
                target = (candidate.parent / include).resolve()
                if target in unread:
                    findings.extend(scan_file(target, None, ".rs"))
    else:
        for path in collect_paths(args.paths or ["."], args.exclude):
            findings.extend(scan_file(path, None))
    # @param item: finding.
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
