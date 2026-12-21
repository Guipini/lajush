#!/usr/bin/env python3
"""@param argv: optional command-line arguments."""

import argparse
import ast
import fnmatch
import io
import json
import re
import sys
import tokenize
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
    ".7z", ".a", ".bin", ".bz2", ".class", ".csv", ".dat", ".diff", ".dll",
    ".dylib", ".err", ".example", ".expected", ".gif", ".golden", ".gz",
    ".ico", ".jar", ".jpeg", ".jpg", ".json", ".jsonl", ".lock", ".log",
    ".map", ".o", ".obj", ".out", ".patch", ".pdf", ".png", ".probes",
    ".aac", ".avi", ".flac", ".m4a", ".mkv", ".mov", ".mp3", ".mp4",
    ".ogg", ".opus", ".wav", ".webm",
    ".pyc", ".pyo", ".sample", ".snap", ".snapshot", ".so", ".svg", ".tar",
    ".tsv", ".wasm", ".webp", ".xz", ".zip",
}
DOC_SUFFIXES = {".adoc", ".md", ".mdc", ".rst", ".txt"}
DOC_BASENAMES = ("readme", "changelog", "contributing", "security", "support")
UNQUALIFIED_DOC_DIRS = {"build", "dist", "fixtures", "generated", "node_modules", "target", "vendor"}
HASH_SUFFIXES = {".ex", ".exs", ".ps1", ".py", ".rb", ".sh", ".toml", ".yaml", ".yml"}
DIRECTIVE_PATTERNS = tuple(re.compile(pattern) for pattern in (
    r"spdx-license-identifier:\s*\(?[a-z0-9.+-]+(\s+(and|or|with)\s+\(?[a-z0-9.+-]+\)?)*\)?$",
    r"spdx-filecopyrighttext:\s*copyright\s+(\(c\)\s*)?\d{4}([-\u2013,]\s*\d{4})?\s+(?:[\w&'()-]+[ ]?){1,2}\.?$",
    r"copyright\s+(\(c\)\s*)?\d{4}([-\u2013,]\s*\d{4})?\s+(?:[\w&'()-]+[ ]?){1,2}\.?$",
    r"copyright\s+(\(c\)\s*)?\d{4}([-\u2013,]\s*\d{4})?\s+(?:[\w&'()-]+[ ]?){0,2}(inc|ltd|llc|foundation|team|project|contributors|gmbh|s\.a\.|b\.v\.)\.?$",
    r"licensed under (the )?(mit|isc|unlicense|zlib|apache(?: license)?(?:,? version [\d.]+)?|bsd(?: [\d]-clause)?|gnu (?:lesser |affero )?general public license(?: v?[\d.]+)?|mozilla public license(?: [\d.]+)?|eclipse public license(?: [\d.]+)?|boost software license(?: [\d.]+)?)( license| licence)?\.?$",
    r"all rights reserved\.?$",
    r"@(param|throws|exception)\s+(\{(?:[^{}]|\{(?:[^{}]|\{[^{}]*\})*\})*\}\s*)?\[?\*{0,2}\$?([a-z_]\w*|\d+|@|\*)(=[^\]]*)?\]?(?=[\s\-:=]|$)",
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
            first = path.read_text(errors="ignore").splitlines()[0]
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
                first = path.read_text(errors="ignore").lstrip("\ufeff").splitlines()[0]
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
        first = path.read_text(errors="ignore").splitlines()[0]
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
                if suffix == ".sh" and terminator == '"':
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
            raw = re.match(r'(?:br|r)(#+)"', line[index:]) if suffix == ".rs" else None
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
                while stop < len(line):
                    if line[stop] == "\\" and not (quote == "'" and suffix in {".ps1", ".sh"}):
                        stop += 2
                    elif line[stop] == quote:
                        stop += 1
                        break
                    else:
                        stop += 1
                chars[index:stop] = " " * (stop - index)
                if suffix == ".sh" and quote in {"'", '"'} and (stop > len(line) or line[stop - 1] != quote):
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
    return "".join(chars).splitlines()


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
            item = comments[position]
            if item and not lines[position][:item[0]].strip():
                return True
            stripped = lines[position].strip()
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
                while probe < len(lines) and re.match(r"\s*(#\[|@\w+)", lines[probe]):
                    depth = sum(lines[probe].count(mark) for mark in "([") - sum(lines[probe].count(mark) for mark in ")]")
                    probe += 1
                    while probe < len(lines) and depth > 0:
                        depth += sum(lines[probe].count(mark) for mark in "([") - sum(lines[probe].count(mark) for mark in ")]")
                        probe += 1
                while probe < len(lines) and not lines[probe].strip():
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
        allowed = allowed_directive(comment[3])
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
            while probe < len(lines) and re.match(r"\s*(#\[|@\w+)", lines[probe]):
                depth = lines[probe].count("(") - lines[probe].count(")")
                probe += 1
                while depth > 0 and probe < len(lines):
                    depth += lines[probe].count("(") - lines[probe].count(")")
                    probe += 1
            following = lines[probe] if probe < len(lines) else ""
            allowed = not re.match(r"\s*(if|while|for|switch|catch|match)\b", following) and bool(re.search(
                r"\b(func|def|fn|function)\b|^\s*[\w.-]+\s*\(\s*\)|^\s*(?:abstract\s+)?\w+\s*\([^)]*\)\s*(?:\{|:[^;{]+;|[\w*\[\].,() ]+$)|=\s*(?:async\s*)?(?:move\s+)?(?:func|function|fn|\(|\|)|=>|lambda\b|\btype\s+\w+\s*(?:=|\[)|^\s*(?:export\s+)?(?:const|let|var)\s+\w+\s*(?::[^=]+)?=\s*(?:async\s*)?(?:function|func|\(|\w+\s*=>)",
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
        if not allowed:
            findings.append(Finding(str(path), number, "C002", "summary or explanatory plain comment is prohibited"))
    return findings


def check_block_comments(path, lines, changed, original=None):
    """@param path: source path. @param lines: masked lines. @param changed: changed lines. @param original: original lines."""
    findings = []
    text = "\n".join(lines)
    if canonical_suffix(path) in HASH_SUFFIXES or canonical_suffix(path) in {".bat", ".html"}:
        spans = []
    else:
        spans = []
    if canonical_suffix(path) == ".rs":
        index = 0
        while True:
            start_at = text.find("/*", index)
            if start_at < 0:
                break
            depth = 1
            position = start_at + 2
            while position < len(text) and depth:
                if text.startswith("/*", position):
                    depth += 1
                    position += 2
                elif text.startswith("*/", position):
                    depth -= 1
                    position += 2
                else:
                    position += 1
            spans.append((start_at, position))
            index = position
    elif canonical_suffix(path) in HASH_SUFFIXES or canonical_suffix(path) in {".bat", ".html"}:
        spans = []
    else:
        spans = [(match.start(), match.end()) for match in re.finditer(r"/\*.*?\*/", text, re.S)]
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
        if doc_block and "@param" not in match.group(0):
            following = "\n".join((original or lines)[end:end + 3])
            if not re.search(r"\b(function|class|interface|type|const|let|var|export|fn|func|def)\b|^\s*\w+\s*\([^)]*\)\s*(?::[^;{]+)?\{", following, re.M) or re.search(r"\b(?:const|let|var)\s+\w+\s*=\s*\d", following):
                doc_block = False
        if not doc_block and intersects(start, end, changed):
            body_lines = [line.strip().lstrip("*").strip() for line in match.group(0)[2:-2].splitlines()]
            body_lines = [line for line in body_lines if line]
            if not body_lines or not all(allowed_directive(line) for line in body_lines):
                findings.append(Finding(str(path), start, "C002", "summary or explanatory block comment is prohibited"))
    if canonical_suffix(path) == ".rs":
        for number, line in enumerate(original or lines, 1):
            match = re.search(r'#\[(?:doc|cfg_attr\([^]]*doc)\s*=\s*(?:concat!\s*\()?"((?:[^"\\]|\\.)*)"', line)
            embedded = line.count("\\n") + line.count("\\u{000a}") + line.count("\\u{a}")
            if match and embedded >= 2 and intersects(number, number, changed):
                findings.append(Finding(str(path), number, "C001", "comment block exceeds two lines"))
    for pattern in (r"<!--.*?-->", r"--\[\[.*?\]\]"):
        for match in re.finditer(pattern, text, re.S):
            start = text.count("\n", 0, match.start()) + 1
            end = text.count("\n", 0, match.end()) + 1
            if end - start + 1 > 2 and intersects(start, end, changed):
                findings.append(Finding(str(path), start, "C001", "comment block exceeds two lines"))
            if intersects(start, end, changed):
                findings.append(Finding(str(path), start, "C002", "summary or explanatory block comment is prohibited"))
    if canonical_suffix(path) == ".rs":
        joined = "\n".join(original or lines)
        for match in re.finditer(r'#\[(?:cfg_attr\([^]]*,\s*)?doc\s*=\s*(?:concat!\s*\((.*?)\)|r#"(.*?)"#|include_str!\s*\(\s*"([^"]+)"\s*\))', joined, re.S):
            if match.group(3):
                name = match.group(3)
                target = (path.parent / name)
                content = target.read_text(errors="ignore") if target.is_file() else ""
                embedded = content.count("\n")
            elif match.group(2) is not None:
                embedded = match.group(2).count("\n")
            else:
                embedded = (match.group(1) or "").count("\\n") + (match.group(1) or "").count("\\u{a}") + (match.group(1) or "").count("\\x0a") + (match.group(1) or "").lower().count("\\u{000a}")
            start = joined.count("\n", 0, match.start()) + 1
            if embedded >= 2 and intersects(start, start, changed):
                findings.append(Finding(str(path), start, "C001", "comment block exceeds two lines"))
    if canonical_suffix(path) == ".ps1":
        for match in re.finditer(r"<#.*?#>", text, re.S):
            start = text.count("\n", 0, match.start()) + 1
            end = text.count("\n", 0, match.end()) + 1
            if end - start + 1 > 2 and intersects(start, end, changed):
                findings.append(Finding(str(path), start, "C001", "comment block exceeds two lines"))
            body_lines = [line.strip() for line in match.group(0)[2:-2].splitlines() if line.strip()]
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
    return re.findall(r"[_$][\w$]*|[^\W\d_][\w$]*", text.replace("r#", ""))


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
            pattern = value.rsplit(":", 1)[0] if "{" in value.split(":", 1)[0] else value.split(":", 1)[0]
            found = [name for name in identifiers(pattern) if name not in {"mut", "ref", "self"}]
            if "@" in pattern:
                found = [name for name in found if not name[:1].isupper()]
            if ("{" in pattern or "(" in pattern) and "@" not in pattern and found and not pattern.strip().startswith(("{", "(")):
                found = found[1:]
            names.extend(found if "{" in pattern or "(" in pattern or pattern.strip()[:1] in "{(" else found[-1:])
            if pattern.strip() == "_":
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
    for index in range(start, min(len(lines), start + 1000)):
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
        if lines[index].strip().startswith("#[doc") or "doc =" in lines[index] or "doc=" in lines[index]:
            break
        index -= 1
    if index >= 0 and lines[index].strip().endswith(")]"):
        probe = index
        while probe >= 0 and "#[" not in lines[probe]:
            probe -= 1
        if 0 <= probe < index:
            index = probe - 1
    collected = []
    while index >= 0:
        comment = line_comment(lines[index], suffix)
        block = lines[index].strip()
        if comment and not lines[index][:comment[0]].strip():
            collected.append((index + 1, lines[index]))
            index -= 1
        elif re.match(r"#\[|@\w+", block) and collected:
            index -= 1
        elif block.startswith("#[doc") or (block.startswith("#[cfg_attr") and "doc" in block):
            collected.append((index + 1, lines[index]))
            index -= 1
        elif block.startswith(("*", "/*", "<#")) or block.endswith("*/"):
            collected.append((index + 1, lines[index]))
            index -= 1
            if block.startswith(("/*", "<#")) and not (block.startswith("/*") and block.endswith("*/")):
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
        return [
            re.compile(r"\bfn\s+(?:r#)?([^\W\d_]\w*)\s*(?:<.+>)?\s*\("),
            re.compile(r"\btype\s+([A-Za-z_]\w*)\s*=\s*(?:unsafe\s+)?(?:extern\s+\S+\s+)?fn\s*\("),
            re.compile(r"(?:\b(?:let|static|const)\s+(?:mut\s+)?|\b)([A-Za-z_]\w*)\s*(?::[^=;]+)?=\s*(?:Box::new\s*\(\s*)?(?:move\s*)?(?:\||$)"),
            re.compile(r"\blet\s+\([^)]*\)\s*=\s*\(?(closure)(?=\|)"),
            re.compile(r"\bmacro(?:_rules!)?\s+([A-Za-z_]\w*)"),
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
    for line, code_line in zip(text.splitlines(), code_text.splitlines()):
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
            if suffix == ".rs" and pattern is patterns[2]:
                joined = "\n".join(code_lines[index:index + 6])
                closure = re.search(r"\|([^|]*)\|", joined[match.start():], re.S)
                if closure:
                    doc, doc_range = preceding_doc(lines, index, suffix)
                    functions.append((match.group(1), index + 1, index + 1, parameter_names(closure.group(1), suffix), doc, doc_range))
                continue
            if suffix == ".rs" and re.match(r"macro(?:_rules!)?\b", code[match.start():]):
                body = "\n".join(code_lines[index:index + 10000])
                params = sorted(set("$" + name for name in re.findall(r"\$([A-Za-z_]\w*)\s*:", body)))
                doc, doc_range = preceding_doc(lines, index, suffix)
                functions.append((match.group(1), index + 1, index + 1, params, doc, doc_range))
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
                for probe in range(end_line, min(len(lines), end_line + 400)):
                    masked = code_lines[probe]
                    depth += masked.count("{") - masked.count("}")
                    started = started or "{" in masked
                    body_end = probe + 1
                    if started and depth <= 0:
                        break
                    if not started and ";" in masked:
                        break
            doc, doc_range = preceding_doc(lines, index, suffix)
            same_line = re.search(r"/\*.*?\*/", lines[index][:open_index])
            if same_line and "@param" in same_line.group(0):
                doc = "\n".join(part for part in (doc, same_line.group(0)) if part)
                doc_range = doc_range or (index + 1, index + 1)
            if suffix == ".py":
                py_doc, py_range = python_doc(lines, end_line)
                if py_doc:
                    doc = "\n".join(part for part in (doc, py_doc) if part)
                    doc_range = (min(doc_range[0], py_range[0]), max(doc_range[1], py_range[1])) if doc_range else py_range
            functions.append((match.group(1), index + 1, body_end, parameter_names(params_text, suffix), doc, doc_range))
        if suffix == ".rs":
            for closure in re.finditer(r"(?:async\s+)?(?:move\s+)?\|([^|]{1,160})\|", code):
                params_text = closure.group(1).strip()
                if not params_text or any(token in params_text for token in ("==", "&&", "=>", ";")):
                    continue
                if not re.fullmatch(r"[\w\s:,&<>()\[\]{}._#*]+", params_text):
                    continue
                names = parameter_names(params_text, suffix)
                if names and not any(item[1] == index + 1 and item[3] == names for item in functions):
                    doc, doc_range = preceding_doc(lines, index, suffix)
                    functions.append(("closure", index + 1, index + 1, names, doc, doc_range))
            for pointer in re.finditer(r"\b(?:fn|Fn|FnMut|FnOnce)\s*\(", code):
                open_index = pointer.end() - 1
                end = balanced_end(code_lines, index, open_index)
                if not end:
                    continue
                named = [part for part in split_top_level(code[open_index + 1:end[1]]) if ":" in part]
                names = parameter_names(", ".join(named), suffix) if named else []
                if names and not any(item[1] == index + 1 and item[3] == names and item[0] in {"fn", "closure"} for item in functions):
                    doc, doc_range = preceding_doc(lines, index, suffix)
                    functions.append(("fn", index + 1, index + 1, names, doc, doc_range))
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
                same_line = re.search(r"/\*.*?\*/", lines[index][:start_column])
                if same_line and "@param" in same_line.group(0):
                    doc = "\n".join(part for part in (doc, same_line.group(0)) if part)
                    doc_range = doc_range or (index + 1, index + 1)
                functions.append((name, index + 1, end_line + 1, parameter_names(params_text, suffix), doc, doc_range))
    return functions


def documented_params(doc):
    """@param doc: documentation comment text."""
    name = r"\[?\*{0,2}(?:r#)?(\$?[_$]*[^\W\d_]\w*|\$?\d+|\$@|\$\*|_)(?:=[^\]\s]*)?\]?"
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
    for name, start, end, params, doc, doc_range in functions:
        doc_start, doc_end = doc_range or (start, end)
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
                (other_start == start or start <= other_start <= end) and param in other_params
                for _, other_start, _, other_params, _, _ in functions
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
    for line in text.splitlines():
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
    lines = path.read_text(errors="ignore").lstrip("\ufeff").splitlines()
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


def include_targets(path):
    """@param path: source path."""
    text = re.sub(r"/\*.*?\*/", " ", path.read_text(errors="ignore"), flags=re.S)
    targets = [decode_rust_string(m.group(1)) for m in re.finditer(r'include\s*!\s*[\(\{\[]\s*(?:r#*)?"([^"]+)"#*\s*[\)\}\]]', text)]
    for match in re.finditer(r'include\s*!\s*[\(\{\[]\s*concat!\s*\((.*?)\)\s*[\)\}\]]', text, re.S):
        if "env!" not in match.group(1):
            targets.append("".join(decode_rust_string(part) for part in re.findall(r'(?:r#*)?"([^"]*)"#*', match.group(1))))
    targets += [decode_rust_string(m.group(1)) for m in re.finditer(r'#\s*\[\s*(?:cfg_attr\(.*?,\s*)?path\s*=\s*(?:r#*)?"([^"]+)"', text, re.S)]
    inline = [m.group(1) for m in re.finditer(r'\bmod\s+(?:r#)?(\w+)\s*\{', text)]
    for match in re.finditer(r'\bmod\s+(?:r#)?(\w+)\s*;', text):
        name = match.group(1)
        candidates = [path.parent / (name + ".rs"), path.parent / name / "mod.rs", path.parent / path.stem / (name + ".rs"), path.parent / path.stem / name / "mod.rs"]
        for depth in range(1, len(inline) + 1):
            prefix = Path(*inline[:depth])
            candidates += [path.parent / prefix / (name + ".rs"), path.parent / prefix / name / "mod.rs"]
        for candidate in candidates:
            if candidate.is_file():
                targets.append(str(candidate.relative_to(path.parent)))
                break
    return targets


def scan_included(path, seen):
    """@param path: source path. @param seen: visited real paths."""
    findings = []
    for include in include_targets(path):
        target = (path.parent / include).resolve()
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
                findings.extend(scan_included(path, {path.resolve()}))
                if re.search(r'include\s*!\s*[\(\{\[]\s*(?:concat!\s*\([^)]*env!|[A-Za-z_]\w*\s*[\)\}\]])', path.read_text(errors="ignore")):
                    findings.append(Finding(str(path), 1, "C005", "unresolved include target requires reviewer classification"))
        changed_targets = {(root / name).resolve() for name in changed if (root / name).is_file()}
        for candidate in collect_paths([str(root)], args.exclude):
            for include in include_targets(candidate):
                target = (candidate.parent / include).resolve()
                if target in changed_targets and not is_source(target):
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
