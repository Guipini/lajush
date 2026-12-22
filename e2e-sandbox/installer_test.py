#!/usr/bin/env python3
"""End-to-end test for the one-line installers (install.sh / install.ps1).
Usage: installer_test.py --binary <path> | --expect-refusal | --expect-refusal-stubbed"""

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PINNED_RELEASE = "v0.0.10"
FAILURES = []


def check(name, condition, extra=""):
    """@param name - check label; @param condition - pass condition; @param extra - failure detail."""
    print(("PASS " if condition else "FAIL ") + name + ("" if condition else f" {extra}"))
    if not condition:
        FAILURES.append(name)


def user_path_segments(env):
    """@param env - environment for PowerShell."""
    out = subprocess.run(
        ["powershell", "-NoProfile", "-Command",
         "[Environment]::GetEnvironmentVariable('Path','User')"],
        env=env, capture_output=True, text=True)
    return [seg for seg in out.stdout.strip().split(";") if seg]


def make_release(directory, binary, asset, corrupt=False,
                 corrupt_script=False, omit_script=False):
    """@param directory - fixture dir; @param binary - program; @param asset - asset name; @param corrupt - bad program digest; @param corrupt_script - bad script digest; @param omit_script - drop script entry."""
    directory.mkdir(parents=True, exist_ok=True)
    shutil.copy(binary, directory / asset)
    digest = hashlib.sha256((directory / asset).read_bytes()).hexdigest()
    if corrupt:
        digest = "0" * 64
    lines = [f"{digest}  {asset}"]
    for script in ("install.sh", "install.ps1"):
        shutil.copy(ROOT / script, directory / script)
        if omit_script:
            continue
        script_digest = hashlib.sha256(
            (directory / script).read_bytes()).hexdigest()
        if corrupt_script:
            script_digest = "0" * 64
        lines.append(f"{script_digest}  {script}")
    (directory / "SHA256SUMS").write_text("\n".join(lines) + "\n")
    return directory.as_uri()


def make_fake_gh(directory, windows, code=0):
    """@param directory - stub dir; @param windows - write gh.cmd when true; @param code - exit code."""
    directory.mkdir(parents=True, exist_ok=True)
    if windows:
        (directory / "gh.cmd").write_text(
            '@echo %*>>"%LAJUSH_FAKE_GH_LOG%"\r\n'
            f"@exit /b {code}\r\n")
    else:
        gh = directory / "gh"
        gh.write_text("#!/bin/sh\n"
                      "printf '%s\\n' \"$*\" >> \"$LAJUSH_FAKE_GH_LOG\"\n"
                      f"exit {code}\n")
        gh.chmod(0o755)
    return directory


def bootstrap_line(windows):
    """@param windows - select the PowerShell one-liner when true."""
    script = "install.ps1" if windows else "install.sh"
    for line in (ROOT / "README.md").read_text().splitlines():
        if "LAJUSH_BOOTSTRAP_BASE_URL" in line and script in line:
            return line.strip()
    raise AssertionError(f"no pinned bootstrap one-liner for {script} in README")


def workflow_curl_lines(directory):
    """@param directory - workflow directory to scan for curl downloads."""
    lines = []
    workflows = sorted([*directory.glob("*.yml"),
                        *directory.glob("*.yaml")])
    for workflow in workflows:
        logical = ""
        for raw in workflow.read_text().splitlines():
            logical += raw
            trailing = len(raw) - len(raw.rstrip("\\"))
            if trailing % 2 == 1:
                logical = logical[:-1]
                continue
            lines.append(" ".join(logical.split()))
            logical = ""
        if logical:
            lines.append(" ".join(logical.split()))
    return [line for line in lines
            if "curl " in line and not line.startswith("#")]


def curl_downloads_pinned(lines):
    """@param lines - curl download lines that must carry both HTTPS pins."""
    return bool(lines) and all(
        '--proto "=https" --proto-redir "=https"' in line for line in lines)


def job_timeouts(text):
    """@param text - workflow YAML text."""
    timeouts = {}
    job = None
    in_jobs = False
    for line in text.splitlines():
        if line == "jobs:":
            in_jobs = True
            continue
        if in_jobs and line and not line.startswith(" "):
            break
        match = re.match(r"  ([A-Za-z0-9_-]+):$", line) if in_jobs else None
        if match:
            job = match.group(1)
            timeouts[job] = None
            continue
        match = re.match(r"    timeout-minutes: (\d+)$", line)
        if match and job is not None:
            timeouts[job] = int(match.group(1))
    return timeouts


def workflow_triggers(text):
    """@param text - workflow YAML text. @returns event to branch tuple or None."""
    triggers = {}
    event = None
    in_on = False
    for line in text.splitlines():
        if line == "on:":
            in_on = True
            continue
        if in_on and line and not line.startswith(" "):
            break
        if not in_on:
            continue
        match = re.match(r"  ([A-Za-z_]+):$", line)
        if match:
            event = match.group(1)
            triggers[event] = None
            continue
        match = re.match(r"    branches: \[([^]]*)\]$", line)
        if match and event is not None:
            triggers[event] = tuple(
                item.strip() for item in match.group(1).split(",") if item.strip())
    return triggers


def workflow_permissions(text):
    """@param text - workflow YAML text."""
    lines = text.splitlines()
    for index, line in enumerate(lines):
        match = re.match(
            r"""["']?permissions["']?\s*:(?:\s+(\S+))?$""",
            line, re.I)
        if not match:
            continue
        if match.group(1):
            return {"*": match.group(1)}
        permissions = {}
        for entry in lines[index + 1:]:
            if not entry.strip() or entry.lstrip().startswith("#"):
                continue
            if not entry.startswith(" "):
                break
            item = re.match(
                r"""  (["']?)([A-Za-z-]+)\1:\s*(["']?)([a-z]+)\3"""
                r"""(?:\s+#.*)?$""", entry, re.I)
            if not item:
                return {"*": "unparsed"}
            permissions[item.group(2).lower()] = item.group(4).lower()
        return permissions
    return None


def job_permissions(text):
    """@param text - workflow YAML text."""
    if re.search(r"""[{,]\s*["']?permissions["']?\s*:""", text, re.I):
        return {"*": "unparsed"}
    jobs = {}
    job = None
    in_jobs = False
    in_permissions = False
    for line in text.splitlines():
        if line == "jobs:":
            in_jobs = True
            continue
        if in_jobs and line and not line.startswith(" "):
            break
        if not in_jobs:
            continue
        match = re.match(r"  ([A-Za-z0-9_-]+):$", line)
        if match:
            job = match.group(1)
            in_permissions = False
            continue
        if (re.match(r"""^[ ]+["']?permissions["']?\s*:""", line, re.I)
                or re.match(r"""^[ ]+\?\s*["']?permissions["']?\s*$""",
                            line, re.I)):
            if line != "    permissions:" or job is None or job in jobs:
                return {"*": "unparsed"}
            jobs[job] = {}
            in_permissions = True
            continue
        if in_permissions:
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            item = re.match(r"      ([a-z-]+): (read|write|none)$", line)
            if item:
                if item.group(1) in jobs[job]:
                    return {"*": "unparsed"}
                jobs[job][item.group(1)] = item.group(2)
                continue
            if line.startswith("      "):
                return {"*": "unparsed"}
            in_permissions = False
    return jobs


def checkout_persist_disabled(text):
    """@param text - workflow YAML text."""
    lines = text.splitlines()
    disabled = []
    for index, line in enumerate(lines):
        if re.search(r"""uses["']?\s*:\s*\*\S+""", line, re.I):
            disabled.append(False)
            continue
        if not re.search(
                r"""uses["']?\s*:\s*(?:&\S+\s+)?["']?"""
                r"""actions/checkout@""", line, re.I):
            continue
        indent = len(line) - len(line.lstrip())
        dash = indent if line.lstrip().startswith("- ") else indent - 2
        values = []
        flow = re.search(
            r"""with["']?\s*:\s*\{([^}]*)\}""",
            re.sub(r'"[^"]*"|\'[^\']*\'', "", line), re.I)
        if flow:
            segment = re.sub(r'"[^"]*"|\'[^\']*\'', "", flow.group(1))
            values += re.findall(
                r"(?:^|,)\s*persist-credentials\s*:\s*(false|true)\b",
                segment, re.I)
        in_with = False
        for entry in lines[index + 1:]:
            if not entry.strip():
                continue
            entry_indent = len(entry) - len(entry.lstrip())
            if entry_indent <= dash:
                break
            if entry_indent == dash + 2:
                in_with = bool(re.match(
                    r"""["']?with["']?\s*:""", entry.strip(), re.I))
                if in_with:
                    flow = re.search(
                        r"""with["']?\s*:\s*\{([^}]*)\}""",
                        re.sub(r'"[^"]*"|\'[^\']*\'', "", entry),
                        re.I)
                    if flow:
                        segment = re.sub(
                            r'"[^"]*"|\'[^\']*\'', "", flow.group(1))
                        values += re.findall(
                            r"(?:^|,)\s*persist-credentials\s*:\s*"
                            r"(false|true)\b", segment, re.I)
                continue
            if in_with and entry_indent == dash + 4:
                item = re.match(
                    r"""["']?persist-credentials["']?\s*:\s*"""
                    r"""(false|true)\b""", entry.strip(), re.I)
                if item:
                    values.append(item.group(1).lower())
        disabled.append([value.lower() for value in values]
                        == ["false"])
    return disabled


def action_refs_pinned(text, pinned):
    """@param text - workflow YAML text.
    @param pinned - exact action reference to commit mapping."""
    refs = []
    key_pattern = re.compile(
        r"""(?:^|[{,]\s*|-\s+)(?P<explicit>\?\s*)?"""
        r"""(?:(?:!(?:<[^>]+>|[^\s{},\]]+)|&[^\s{},\]]+)\s+)?"""
        r"""(?P<key>"(?:\\.|[^"\\])*"|'(?:''|[^'])*'|uses|<<)"""
        r"""\s*(?P<colon>:)?(?=[\s{},\]"'A-Za-z0-9_./@*!&>-]|$)""")
    for line in text.splitlines():
        stripped = line.strip()
        if stripped.startswith("#"):
            continue
        if re.search(r"(?:^|[{,]\s*|-\s+)(?:\?\s*)?\*[^\s:]+\s*:",
                     stripped):
            return False
        for match in key_pattern.finditer(stripped):
            raw_key = match.group("key")
            if raw_key.startswith('"'):
                try:
                    key = json.loads(
                        re.sub(r"\\x([0-9a-fA-F]{2})", r"\\u00\1",
                               raw_key))
                except ValueError:
                    return False
            elif raw_key.startswith("'"):
                key = raw_key[1:-1].replace("''", "'")
            else:
                key = raw_key
            if key == "<<":
                if match.group("colon") or match.group("explicit"):
                    return False
                continue
            if key != "uses":
                continue
            if not match.group("colon"):
                if match.group("explicit"):
                    return False
                continue
            tail = stripped[match.end():].lstrip()
            while True:
                prefix = re.match(
                    r"(?:!(?:<[^>]+>|[^\s{},\]]+)|&[^\s{},\]]+)\s+",
                    tail)
                if not prefix:
                    break
                tail = tail[prefix.end():]
            if tail.startswith('"'):
                value_match = re.match(r'"(?:\\.|[^"\\])*"', tail)
                if not value_match:
                    return False
                try:
                    value = json.loads(value_match.group(0))
                except ValueError:
                    return False
            elif tail.startswith("'"):
                value_match = re.match(r"'(?:''|[^'])*'", tail)
                if not value_match:
                    return False
                value = value_match.group(0)[1:-1].replace("''", "'")
            else:
                value_match = re.match(r"[^\s,}\]#]+", tail)
                if not value_match:
                    return False
                value = value_match.group(0)
            refs.append(value)
    return bool(refs) and all(
        (parsed := re.fullmatch(
            r"([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)@([0-9a-fA-F]{40})",
            ref)) is not None
        and parsed.group(1).lower() in pinned
        and parsed.group(2).lower() == pinned[parsed.group(1).lower()]
        for ref in refs)


def dependabot_updates(text):
    """@param text - Dependabot YAML text."""
    if not re.search(r"^version: 2$", text, re.M):
        return None
    updates = {}
    entry = None
    in_schedule = False
    for line in text.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if line in ("version: 2", "updates:"):
            continue
        match = re.match(
            r'  - package-ecosystem: "([a-z-]+)"$', line)
        if match:
            if match.group(1) in updates:
                return None
            entry = {}
            updates[match.group(1)] = entry
            in_schedule = False
            continue
        if entry is None:
            return None
        if line == "    schedule:":
            in_schedule = True
            continue
        match = re.match(
            r'      interval: "([a-z]+)"$', line) if in_schedule else None
        if match:
            key, value = "interval", match.group(1)
        else:
            in_schedule = False
            match = re.match(
                r'    (directory|target-branch): "([^"]+)"$', line)
            if match:
                key, value = match.group(1), match.group(2)
            else:
                match = re.match(
                    r"    open-pull-requests-limit: (\d+)$", line)
                if not match:
                    return None
                key, value = "open-pull-requests-limit", int(match.group(1))
        if key in entry:
            return None
        entry[key] = value
    return updates or None


def check_pinned_route():
    """No parameters; assert no mutable-branch installer route remains."""
    texts = {name: (ROOT / name).read_text() for name in
             ("README.md", "install.sh", "install.ps1", "docs/releases.md")}
    for name, text in texts.items():
        check(f"no mutable dev installer in {name}",
              "lajush/dev/install" not in text)
    exact = f"releases/download/{PINNED_RELEASE}"
    check("README one-liners pin the exact published release",
          texts["README.md"].count(exact) >= 2)
    check("release docs pin the exact published release",
          exact in texts["docs/releases.md"])
    for name, text in texts.items():
        tags = re.findall(r"releases/download/(v\d+\.\d+\.\d+)", text)
        check(f"no other release tag pinned in {name}",
              all(tag == PINNED_RELEASE for tag in tags), str(tags))
    check("Linux bootstrap pins redirect protocols",
          texts["README.md"].count(
              '--proto "=https,file" --proto-redir "=https"') == 1
          and '--proto-redir "=https,file"' not in texts["README.md"])
    check("Linux installer pins download and redirect protocols",
          "--proto '=https' --proto-redir '=https'" in texts["install.sh"]
          and "--proto '=file' --proto-redir '=file'" in texts["install.sh"])
    workflow_curls = workflow_curl_lines(ROOT / ".github" / "workflows")
    check("workflow curl downloads pin HTTPS and redirects",
          curl_downloads_pinned(workflow_curls), str(workflow_curls))
    expected_timeouts = {
        "bench.yml": {"bench": 180},
        "bench-linux.yml": {"linux": 20},
        "ci.yml": {"test-matrix": 45, "test": 5, "shim": 15,
                       "installer": 30},
        "code-comment-gate.yml": {"code-comments": 10},
        "f20-2.yml": {"windows-startup": 30},
        "format.yml": {"format": 15},
        "macos-refusal.yml": {"refusal": 15},
        "oracle.yml": {"goldens": 30},
        "pages.yml": {"build": 10, "deploy": 10},
        "profile.yml": {"linux": 60},
        "release.yml": {"check": 10, "build": 30, "publish": 30},
        "repeat.yml": {"windows": 120},
        "seamless-repeat.yml": {"linux-20x": 60}}
    workflows = ROOT / ".github" / "workflows"
    found = {path.name for path in
             [*workflows.glob("*.yml"), *workflows.glob("*.yaml")]}
    check("every workflow bounds its job run time",
          found == set(expected_timeouts), str(sorted(found)))
    for name, want in expected_timeouts.items():
        text = (ROOT / ".github" / "workflows" / name).read_text()
        got = job_timeouts(text)
        check(f"{name} jobs bound their run time", got == want, str(got))
    swapped = ("jobs:\n  first:\n    timeout-minutes: 30\n"
               "  second:\n    timeout-minutes: 45\n")
    check("job timeout assertion binds values to job names",
          job_timeouts(swapped) == {"first": 30, "second": 45}
          and job_timeouts(swapped) != {"first": 45, "second": 30},
          str(job_timeouts(swapped)))
    read_only = {"contents": "read"}
    expected_permissions = {
        "bench.yml": read_only,
        "bench-linux.yml": read_only,
        "ci.yml": read_only,
        "code-comment-gate.yml": {"contents": "read",
                                  "pull-requests": "read"},
        "f20-2.yml": read_only,
        "format.yml": read_only,
        "macos-refusal.yml": read_only,
        "oracle.yml": read_only,
        "pages.yml": read_only,
        "profile.yml": read_only,
        "release.yml": {"contents": "read", "actions": "read"},
        "repeat.yml": read_only,
        "seamless-repeat.yml": read_only}
    expected_job_permissions = {name: {} for name in expected_permissions}
    expected_job_permissions["release.yml"] = {"publish": {
        "contents": "write", "id-token": "write",
        "attestations": "write"}}
    check("every workflow declares its token permissions",
          found == set(expected_permissions), str(sorted(found)))
    expected_job_permissions["pages.yml"] = {
        "build": {"contents": "read"},
        "deploy": {"pages": "write", "id-token": "write"}}
    for name, want in expected_permissions.items():
        text = (ROOT / ".github" / "workflows" / name).read_text()
        got = workflow_permissions(text)
        check(f"{name} token permissions are least-privilege",
              got == want
              and job_permissions(text) == expected_job_permissions[name],
              str((got, job_permissions(text))))
        disabled = checkout_persist_disabled(text)
        check(f"{name} checkouts do not persist credentials",
              bool(disabled) and all(disabled), str(disabled))
    expected_triggers = {
        "bench.yml": {"workflow_dispatch": None,
                      "pull_request": ("dev",)},
        "bench-linux.yml": {"push": ("dev",),
                            "pull_request": ("dev",),
                            "workflow_dispatch": None},
        "ci.yml": {"push": ("dev",), "pull_request": ("dev",)},
        "code-comment-gate.yml": {"pull_request": ("dev",),
                                  "pull_request_review": None},
        "f20-2.yml": {"pull_request": ("dev",), "push": ("dev",)},
        "format.yml": {"workflow_dispatch": None},
        "macos-refusal.yml": {"workflow_dispatch": None},
        "oracle.yml": {"workflow_dispatch": None},
        "pages.yml": {"push": ("dev",),
                      "workflow_dispatch": None},
        "profile.yml": {"workflow_dispatch": None},
        "release.yml": {"workflow_dispatch": None},
        "repeat.yml": {"workflow_dispatch": None},
        "seamless-repeat.yml": {"push": ("dev",),
                                "pull_request": ("dev",)}}
    check("every workflow trigger is asserted",
          found == set(expected_triggers), str(sorted(found)))
    for name, want in expected_triggers.items():
        text = (ROOT / ".github" / "workflows" / name).read_text()
        got = workflow_triggers(text)
        check(f"{name} triggers do not duplicate push and pull request",
              got == want, str(got))
    bench_text = (ROOT / ".github" / "workflows" / "bench.yml").read_text()
    for needle in ('"tools/bench_fastsh.py"', '"site/index.html"',
                   '"src/**"', "'100'", "'1000'", "--batch 25",
                   "cancel-in-progress: ${{ github.event_name == "
                   "'pull_request' }}"):
        check(f"bench workflow pins {needle}", needle in bench_text)
    check("workflow trigger assertion catches unscoped push",
          workflow_triggers("on:\n  push:\n  pull_request:\n")
          == {"push": None, "pull_request": None}
          and workflow_triggers(
              "on:\n  push:\n    branches: [dev]\n"
              "  pull_request:\n    branches: [dev]\n")
          == {"push": ("dev",), "pull_request": ("dev",)})
    pinned_actions = {
        "actions/checkout":
            "3d3c42e5aac5ba805825da76410c181273ba90b1",
        "actions/cache":
            "55cc8345863c7cc4c66a329aec7e433d2d1c52a9",
        "actions/upload-artifact":
            "cf430e030ddbb5b0abf93d22962f4752f3646cd9",
        "actions/download-artifact":
            "9000827ccba6bdab643e8b6fd33ac0654aef8333",
        "actions/configure-pages":
            "45bfe0192ca1faeb007ade9deae92b16b8254a0d",
        "actions/upload-pages-artifact":
            "184611a949513b20f61dfa428290541c8711cfdf",
        "actions/deploy-pages":
            "368f82528645a54fb793d4d04e342629a3f51346",
        "actions/attest-build-provenance":
            "4d101475d8b20a2381f78447822ac1eab6504dd8"}
    for name in expected_permissions:
        text = (ROOT / ".github" / "workflows" / name).read_text()
        check(f"{name} actions are pinned to full commits",
              action_refs_pinned(text, pinned_actions))
    release_text = (ROOT / ".github" / "workflows"
                    / "release.yml").read_text()
    attest_pin = pinned_actions["actions/attest-build-provenance"]
    check("release attestation is pinned, retried, covers every asset",
          release_text.count(
              f"uses: actions/attest-build-provenance@{attest_pin}") == 3
          and release_text.count("continue-on-error: true") == 2
          and all(release_text.count(f"            dist/{asset}\n") == 3
                  for asset in ("lajush.exe", "lajush-windows-arm64.exe",
                                "lajush-linux-x86_64",
                                "lajush-linux-aarch64",
                                "install.sh", "install.ps1",
                                "SHA256SUMS"))
          and release_text.index("name: Package")
          < release_text.index("id: attest1")
          < release_text.index("id: attest2")
          < release_text.index("name: Publish"))
    ci_text = (ROOT / ".github" / "workflows" / "ci.yml").read_text()
    updater_text = (ROOT / "src" / "update.rs").read_text()
    check("arm64 build, test and release legs are native and fail-closed",
          "windows-11-arm" in ci_text
          and "ubuntu-24.04-arm" in ci_text
          and "windows-11-arm" in release_text
          and "ubuntu-22.04-arm" in release_text
          and "runner.arch" in ci_text
          and "aarch64|arm64" in texts["install.sh"]
          and "lajush-linux-aarch64" in texts["install.sh"]
          and "PROCESSOR_ARCHITEW6432" in texts["install.ps1"]
          and "lajush-windows-arm64.exe" in texts["install.ps1"]
          and 'const PROGRAM: &str = "lajush-windows-arm64.exe";'
          in updater_text
          and 'const PROGRAM: &str = "lajush-linux-aarch64";'
          in updater_text
          and "sha256sum lajush.exe lajush-windows-arm64.exe "
          "lajush-linux-x86_64 lajush-linux-aarch64 install.sh "
          "install.ps1 > SHA256SUMS" in release_text)
    check("ci aggregator carries the required test check name",
          "\n  test:\n    name: test\n    needs: test-matrix\n"
          in ci_text
          and "if: ${{ !cancelled() }}" in ci_text
          and 'test "$RESULT" = "success"' in ci_text)
    verify = ("gh attestation verify <file> -R UntaDotMy/lajush")
    signer = ("--signer-workflow "
              "UntaDotMy/lajush/.github/workflows/release.yml")
    check("attestation verification is documented for manual checks",
          verify in texts["README.md"] and signer in texts["README.md"]
          and verify in texts["docs/releases.md"]
          and signer in texts["docs/releases.md"])
    signer = ("--signer-workflow "
              "UntaDotMy/lajush/.github/workflows/release.yml")
    for name, probe in (("install.sh", '"$tmp_dir/$ASSET" --version'),
                        ("install.ps1", "& $downloaded --version")):
        text = texts[name]
        check(f"{name} verifies provenance before running the program",
              "attestation verify" in text and signer in text
              and "GitHub CLI (gh) is required" in text
              and "120" in text
              and "did not finish within 120 seconds" in text
              and text.index("attestation verify") < text.index(probe))
    for windows, script in ((False, "install.sh"), (True, "install.ps1")):
        line = bootstrap_line(windows)
        check(f"{script} bootstrap verifies provenance before running it",
              "attestation verify" in line and signer in line
              and "GitHub CLI (gh) is required" in line
              and "did not finish within 120 seconds" in line
              and line.index("attestation verify") < line.rindex(script)
              and f"releases/download/{PINNED_RELEASE}" in line)
    updater = (ROOT / "src" / "update.rs").read_text()
    check("updater verifies provenance before staging a download",
          "verify(part, tag)" in updater
          and "UntaDotMy/lajush/.github/workflows/release.yml" in updater
          and updater.index("verify(part, tag)")
          < updater.index("fn staged_good"))
    check("updater re-verifies an already-staged update before apply",
          "staged_verified(root, release, want, verify)" in updater
          and "verify(&staged, \"the staged update\")?;" in updater
          and "verify(&crate::layout::version_exe(&root, &tag), &tag)" in updater
          and updater.index("verify(&crate::layout::version_exe(&root, &tag), &tag)")
          < updater.index("crate::layout::swap_to(&root, &tag)"))
    checkout_pin = pinned_actions["actions/checkout"]
    check("action pin assertion catches mutable and unknown refs",
          action_refs_pinned(
              f"      - uses: actions/checkout@{checkout_pin}\n",
              pinned_actions)
          and not action_refs_pinned(
              "      - uses: actions/checkout@v7\n", pinned_actions)
          and not action_refs_pinned(
              "      - uses: actions/checkout@" + "0" * 40 + "\n",
              pinned_actions)
          and not action_refs_pinned(
              "      - uses: *checkout\n", pinned_actions)
          and action_refs_pinned(
              f'      - {{uses: "actions/checkout@{checkout_pin}"}}\n',
              pinned_actions)
          and not action_refs_pinned(
              f"      - {{uses: actions/checkout@{checkout_pin}, "
              "uses: actions/checkout@v7}\n", pinned_actions)
          and not action_refs_pinned(
              "      - ? uses: actions/checkout@v7\n", pinned_actions)
          and not action_refs_pinned(
              "      - !!str uses: actions/checkout@v7\n",
              pinned_actions)
          and not action_refs_pinned(
              '      - "us\\u0065s": actions/checkout@v7\n',
              pinned_actions)
          and not action_refs_pinned(
              "      - ? uses\n        : actions/checkout@v7\n",
              pinned_actions)
          and not action_refs_pinned(
              f"      - {{uses: actions/checkout@{checkout_pin}, "
              "<<: *step}\n", pinned_actions)
          and action_refs_pinned(
              f"      - uses: !!str actions/checkout@{checkout_pin}\n",
              pinned_actions))
    swapped_jobs = ("jobs:\n  build:\n    permissions:\n"
                    "      pages: write\n  deploy:\n"
                    "    permissions:\n      contents: read\n")
    check("job permission assertion binds grants to job names",
          job_permissions(swapped_jobs)
          == {"build": {"pages": "write"},
              "deploy": {"contents": "read"}}
          and job_permissions(swapped_jobs)
          != expected_job_permissions["pages.yml"],
          str(job_permissions(swapped_jobs)))
    check("workflow permission assertion catches a missing block",
          workflow_permissions("jobs:\n") is None
          and workflow_permissions("permissions: write-all\n")
          == {"*": "write-all"})
    check("workflow permission assertion reads quoted entries",
          workflow_permissions(
              "permissions:\n  contents: read\n"
              "  actions: write # needed\n")
          == {"contents": "read", "actions": "write"}
          and workflow_permissions(
              "permissions:\n  contents: read\n# note\n"
              '  "actions": "write"\n')
          == {"contents": "read", "actions": "write"}
          and workflow_permissions(
              "permissions:\n  contents: read\n"
              "  actions: [write]\n") == {"*": "unparsed"})
    unparsed = {"*": "unparsed"}
    check("job permission assertion catches quoted and scalar keys",
          job_permissions(
              "jobs:\n  a:\n    permissions : write-all\n") == unparsed
          and job_permissions(
              'jobs:\n  a:\n    "permissions": write-all\n') == unparsed
          and job_permissions(
              "permissions:\n  contents: read\n") == {})
    check("job permission assertion catches flow position",
          job_permissions(
              "jobs: {a: {runs-on: x, permissions: write-all}}\n")
          == unparsed
          and job_permissions(
              "jobs:\n  a:\n    Permissions: write-all\n") == unparsed
          and job_permissions(
              "jobs:\n  a:\n    ? permissions\n    : write-all\n")
          == unparsed)
    publish_only = ("jobs:\n  publish:\n    permissions:\n"
                    "      contents: write\n      id-token: write\n"
                    "      attestations: write\n    steps: []\n")
    check("job permission assertion binds values to the publish job",
          job_permissions(publish_only) == {"publish": {
              "contents": "write", "id-token": "write",
              "attestations": "write"}}
          and job_permissions(publish_only.replace("publish", "build"))
          != {"publish": {"contents": "write", "id-token": "write",
                          "attestations": "write"}}
          and job_permissions(publish_only.replace(
              "attestations: write", "attestations: write\n"
              "      actions: write")) != job_permissions(publish_only)
          and job_permissions(publish_only.replace(
              "id-token: write", "id-token: read"))
          != job_permissions(publish_only))
    two_checkouts = ("steps:\n"
                     "      - uses: actions/checkout@v7\n"
                     "        with:\n"
                     "          persist-credentials: false\n"
                     "      - name: Base\n"
                     "        uses: actions/checkout@v7\n"
                     "        with:\n"
                     "          path: base-src\n")
    check("checkout credential assertion binds to each step",
          checkout_persist_disabled(two_checkouts) == [True, False]
          and checkout_persist_disabled(
              "      - uses: actions/checkout@v7\n"
              "        with:\n"
              "          persist-credentials: true\n") == [False],
          str(checkout_persist_disabled(two_checkouts)))
    check("checkout credential assertion catches quoted uses",
          checkout_persist_disabled(
              "      - uses: actions/checkout@v7\n"
              "        with:\n"
              "          persist-credentials: false\n"
              '      - uses: "actions/checkout@v7"\n') == [True, False]
          and checkout_persist_disabled(
              "      - uses : actions/checkout@v7\n") == [False]
          and checkout_persist_disabled(
              "      - {uses: actions/checkout@v7}\n") == [False])
    check("checkout credential assertion catches anchors and case",
          checkout_persist_disabled(
              "      - uses: &co actions/checkout@v7\n") == [False]
          and checkout_persist_disabled(
              "      - Uses: Actions/Checkout@v7\n") == [False]
          and checkout_persist_disabled(
              "      - uses: *co\n") == [False])
    check("checkout credential assertion ignores flow text fakes",
          checkout_persist_disabled(
              "      - uses: actions/checkout@v7"
              " # {persist-credentials: false}\n") == [False]
          and checkout_persist_disabled(
              "      - uses: actions/checkout@v7\n"
              "        with: # {persist-credentials: false}\n"
              "          fetch-depth: 0\n") == [False]
          and checkout_persist_disabled(
              "      - {uses: actions/checkout@v7, name: "
              '"{persist-credentials: false}"}\n') == [False]
          and checkout_persist_disabled(
              "      - {uses: actions/checkout@v7, env: "
              "{persist-credentials: false}}\n") == [False]
          and checkout_persist_disabled(
              "      - {uses: actions/checkout@v7, with: "
              "{persist-credentials: false}}\n") == [True])
    check("checkout credential assertion requires the with block",
          checkout_persist_disabled(
              "      - uses: actions/checkout@v7\n"
              "        env:\n"
              "          X: |\n"
              "            persist-credentials: false\n") == [False]
          and checkout_persist_disabled(
              "      - uses: actions/checkout@v7\n"
              "        with:\n"
              "          persist-credentials: false\n"
              "          persist-credentials: false\n") == [False])
    with tempfile.TemporaryDirectory() as fixture:
        fixture = Path(fixture)
        (fixture / "pinned.yml").write_text(
            'curl --proto "=https" --proto-redir "=https" -fsSL '
            "https://example.invalid/a\n")
        (fixture / "unpinned.yaml").write_text(
            "curl -fsSL https://example.invalid/b\n")
        scanned = workflow_curl_lines(fixture)
        check("workflow curl assertion scans .yaml files",
              len(scanned) == 2 and not curl_downloads_pinned(scanned),
              str(scanned))
        (fixture / "unpinned.yaml").write_text(
            'curl --proto "=https" \\\n'
            '  --proto-redir "=https" -fsSL https://example.invalid/b\n')
        check("workflow curl assertion joins continued lines",
              curl_downloads_pinned(workflow_curl_lines(fixture)),
              str(workflow_curl_lines(fixture)))
    check("installer downloads bound connection and stall time",
          "--tlsv1.2 --connect-timeout 30 --speed-limit 102400 "
          "--speed-time 10 --max-time \"$download_remaining\" "
          "--continue-at -" in texts["install.sh"]
          and texts["README.md"].count(
              "--connect-timeout 30 --speed-limit 102400 "
              "--speed-time 10 --max-time \"$dl_r\" "
              "--continue-at -") == 1
          and '--proto "=https" --proto-redir "=https" --tlsv1.2 `'
          in texts["install.ps1"]
          and "--connect-timeout 30 --speed-limit 102400 "
          "--speed-time 10 `" in texts["install.ps1"]
          and "--max-time $remaining --continue-at -" in texts["install.ps1"]
          and "--proto '=https' --proto-redir '=https' --tlsv1.2 "
          "--connect-timeout 30 --speed-limit 102400 "
          "--speed-time 10 --max-time $r --continue-at -"
          in texts["README.md"]
          and "TimeoutSec" not in texts["install.ps1"]
          and "TimeoutSec" not in texts["README.md"]
          and "Invoke-WebRequest" not in texts["install.ps1"]
          and "Invoke-WebRequest" not in texts["README.md"])
    check("installer slow-link retry and resume counts are exact",
          texts["install.sh"].count("--continue-at -") == 1
          and texts["install.ps1"].count("--continue-at -") == 1
          and texts["README.md"].count("--continue-at -") == 2
          and texts["README.md"].count('dl "$b/') == 2
          and texts["README.md"].count("dl '") == 2
          and "download_stagnant\" -ge 6" in texts["install.sh"]
          and '"$dl_s" -ge 6' in texts["README.md"]
          and "$stagnant -ge 6" in texts["install.ps1"]
          and "$s -ge 6" in texts["README.md"]
          and "1800 - ($(date +%s) - download_started)" in texts["install.sh"]
          and "1800-($(date +%s)-dl_t)" in texts["README.md"]
          and "1800 - [int]((Get-Date) - $started).TotalSeconds"
          in texts["install.ps1"]
          and "1800-[int]((Get-Date)-$t).TotalSeconds" in texts["README.md"]
          and '"$download_attempt" -lt 100' in texts["install.sh"]
          and '"$dl_n" -lt 100' in texts["README.md"]
          and "$attempt -le 100" in texts["install.ps1"]
          and "$n -le 100" in texts["README.md"]
          and 'Join-Path $env:SystemRoot "System32\\curl.exe"'
          in texts["install.ps1"]
          and "Join-Path $env:SystemRoot 'System32\\curl.exe'"
          in texts["README.md"]
          and "--proto '=file' --proto-redir '=file' -o" in texts["install.sh"])
    updater = (ROOT / "src" / "update.rs").read_text()
    curl_args = updater.split("fn curl_args", 1)[1].split(
        "fn fetch_limits", 1)[0]
    check("updater download bound matches the installers",
          "Duration::from_secs(30 * 60), 100" in updater
          and '"--max-time"' in curl_args
          and curl_args.count('"--continue-at"') == 1
          and curl_args.index('"--continue-at"')
          < curl_args.index("} else {")
          < curl_args.index('"--retry"'))
    check("installers resolve a release download base",
          "releases/download/" in texts["install.sh"]
          and "releases/download/" in texts["install.ps1"])
    check("installers anchor the LAJUSH_VERSION tag grammar",
          "'^v[0-9]+\\.[0-9]+\\.[0-9]+(-(alpha|beta)\\.[0-9]+)?$'"
          in texts["install.sh"]
          and "-cnotmatch '^v[0-9]+\\.[0-9]+\\.[0-9]+(-(alpha|beta)\\.[0-9]+)?\\z'"
          in texts["install.ps1"])
    dependabot_path = ROOT / ".github" / "dependabot.yml"
    dependabot_text = (dependabot_path.read_text()
                       if dependabot_path.exists() else "")
    weekly = {"directory": "/", "target-branch": "dev",
              "interval": "weekly", "open-pull-requests-limit": 3}
    expected_updates = {"github-actions": weekly, "cargo": weekly}
    got_updates = dependabot_updates(dependabot_text)
    check("dependabot proposes weekly action and Cargo updates",
          got_updates == expected_updates, str(got_updates))
    check("dependabot assertion catches drift and duplicates",
          dependabot_updates(dependabot_text.replace(
              '"weekly"', '"daily"', 1)) != expected_updates
          and dependabot_updates(dependabot_text.replace(
              '"dev"', '"main"', 1)) != expected_updates
          and dependabot_updates(
              dependabot_text
              + '  - package-ecosystem: "cargo"\n') is None
          and dependabot_updates(
              dependabot_text + "    ignore: []\n") is None
          and dependabot_updates("version: 1\nupdates: []\n") is None)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary")
    parser.add_argument("--expect-refusal", action="store_true")
    parser.add_argument("--expect-refusal-stubbed", action="store_true")
    args = parser.parse_args()

    windows = platform.system() == "Windows"
    machine = platform.machine().lower()
    assets = {("Windows", "amd64"): "lajush.exe",
              ("Windows", "x86_64"): "lajush.exe",
              ("Windows", "arm64"): "lajush-windows-arm64.exe",
              ("Windows", "aarch64"): "lajush-windows-arm64.exe",
              ("Linux", "x86_64"): "lajush-linux-x86_64",
              ("Linux", "amd64"): "lajush-linux-x86_64",
              ("Linux", "aarch64"): "lajush-linux-aarch64",
              ("Linux", "arm64"): "lajush-linux-aarch64"}
    asset = assets.get((platform.system(), machine))
    if asset is None and not (args.expect_refusal
                              or args.expect_refusal_stubbed):
        check("fixture asset matches the native architecture", False,
              f"{platform.system()} {machine}")
        asset = "lajush.exe" if windows else "lajush-linux-x86_64"

    with tempfile.TemporaryDirectory() as td:
        td = Path(td)
        home = td / "home"
        home.mkdir()
        (home / ".bashrc").write_text("# user rc\n")
        prefix = td / "prefix"
        tmp = td / "tmp"
        tmp.mkdir()

        env = dict(os.environ)
        for leaked in ("CODEX_HOME", "GROK_HOME", "XDG_CONFIG_HOME",
                       "LAJUSH_VERSION", "LAJUSH_MODE", "LAJUSH_NO_PATH",
                       "LAJUSH_NO_CLIENT_INSTALL", "LAJUSH_FORCE_DOWNLOAD",
                       "LAJUSH_BOOTSTRAP_BASE_URL", "LAJUSH_RELEASE_BASE_URL"):
            env.pop(leaked, None)
        env.update(
            HOME=str(home),
            USERPROFILE=str(home),
            APPDATA=str(home / "AppData" / "Roaming"),
            LOCALAPPDATA=str(home / "AppData" / "Local"),
            LAJUSH_PREFIX=str(prefix),
            TMPDIR=str(tmp),
            TEMP=str(tmp),
            TMP=str(tmp),
        )
        env["PATH"] = os.pathsep.join(
            p for p in env.get("PATH", "").split(os.pathsep) if str(prefix) not in p
        )
        gh_log = td / "gh-args.log"
        gh_log.write_text("")
        env["LAJUSH_FAKE_GH_LOG"] = str(gh_log)
        fake_gh = make_fake_gh(td / "fake-gh", windows)
        env["PATH"] = str(fake_gh) + os.pathsep + env["PATH"]

        def run_installer(mode, extra_env=None):
            """@param mode - installer mode; @param extra_env - env overrides."""
            run_env = dict(env)
            if extra_env:
                run_env.update(extra_env)
            if windows:
                cmd = [
                    "powershell", "-NoProfile", "-ExecutionPolicy", "Bypass",
                    "-File", str(ROOT / "install.ps1"), mode,
                ]
            else:
                cmd = ["sh", str(ROOT / "install.sh"), mode]
            return subprocess.run(cmd, env=run_env, capture_output=True, text=True)

        def run_bootstrap(mode, base_url, extra_env=None):
            """@param mode - installer mode; @param base_url - fixture base; @param extra_env - env overrides."""
            run_env = dict(env)
            run_env["LAJUSH_BOOTSTRAP_BASE_URL"] = base_url
            run_env["LAJUSH_MODE"] = mode
            if extra_env:
                run_env.update(extra_env)
            line = bootstrap_line(windows)
            if windows:
                cmd = ["powershell", "-NoProfile", "-ExecutionPolicy",
                       "Bypass", "-Command", line]
            else:
                cmd = ["sh", "-c", line]
            return subprocess.run(cmd, env=run_env, capture_output=True,
                                  text=True)

        check_pinned_route()

        if args.expect_refusal or args.expect_refusal_stubbed:
            extra = None
            if args.expect_refusal_stubbed:
                stub = td / "stub-bin"
                stub.mkdir()
                uname = stub / "uname"
                uname.write_text("#!/bin/sh\n"
                                 "case \"$1\" in -s) echo Darwin;; "
                                 "-m) echo arm64;; *) echo Darwin;; esac\n")
                uname.chmod(0o755)
                extra = {"PATH": str(stub) + os.pathsep + env["PATH"]}
            result = run_installer("install", extra)
            check("macOS refusal exit (stubbed)" if args.expect_refusal_stubbed else "macOS refusal exit", result.returncode != 0, result.stdout + result.stderr)
            check(
                "macOS refusal message",
                "macOS is not supported" in (result.stdout + result.stderr),
                result.stdout + result.stderr,
            )
            check("macOS installs nothing", not (prefix / "bin").exists())
            fixture = td / "bootstrap-fixture"
            fixture.mkdir()
            shutil.copy(ROOT / "install.sh", fixture / "install.sh")
            digest = hashlib.sha256(
                (fixture / "install.sh").read_bytes()).hexdigest()
            (fixture / "SHA256SUMS").write_text(f"{digest}  install.sh\n")
            result = run_bootstrap("install", fixture.as_uri(), extra)
            check("macOS bootstrap refusal exit", result.returncode != 0,
                  result.stdout + result.stderr)
            check("macOS bootstrap refusal message",
                  "macOS is not supported" in (result.stdout + result.stderr),
                  result.stdout + result.stderr)
            check("macOS bootstrap installs nothing",
                  not (prefix / "bin").exists())
            print("FAILURES", FAILURES)
            return 1 if FAILURES else 0

        binary = Path(args.binary).resolve()
        program = prefix / "bin" / ("lajush.exe" if windows else "lajush")
        good = make_release(td / "release", binary, asset)
        bad = make_release(td / "release-bad", binary, asset, corrupt=True)

        for bad_version in ("v0.0.10/../../v0.0.9", "v0.0.10junk",
                            "v0.0.10-alpha", "v0.0.10-rc.1",
                            "v1.2.3\n/../../v0.0.9", "junk\nv1.2.3",
                            "v1.2.3\n", "v١.2.3", "V1.2.3",
                            "v1.2.3-ALPHA.1"):
            result = run_installer("install",
                                   {"LAJUSH_VERSION": bad_version})
            check(f"malformed LAJUSH_VERSION refused: {ascii(bad_version)}",
                  result.returncode != 0
                  and "LAJUSH_VERSION must look like"
                  in (result.stdout + result.stderr)
                  and not program.exists(),
                  result.stdout + result.stderr)

        result = run_installer("install", {"LAJUSH_RELEASE_BASE_URL": good})
        check("install", result.returncode == 0 and program.exists(),
              result.stdout + result.stderr)
        version = subprocess.run([str(program), "--version"],
                                 capture_output=True, text=True)
        check("installed --version", version.returncode == 0
              and version.stdout.startswith("lajush "), version.stdout + version.stderr)
        if windows:
            check("user PATH segment added",
                  str(prefix / "bin") in user_path_segments(env))
        else:
            rc = (home / ".bashrc").read_text()
            check("PATH marker added", "lajush >>>" in rc, rc)

        before = program.read_bytes()
        result = run_installer("install", {"LAJUSH_RELEASE_BASE_URL": bad})
        check("corrupt checksum refused", result.returncode != 0,
              result.stdout + result.stderr)
        check("existing install untouched", program.read_bytes() == before)

        failing_gh = make_fake_gh(td / "failing-gh", windows, code=1)
        failing_path = str(failing_gh) + os.pathsep + env["PATH"]
        result = run_installer("install", {
            "LAJUSH_RELEASE_BASE_URL": good, "PATH": failing_path})
        check("attestation failure refused",
              result.returncode != 0
              and "attestation verification failed"
              in (result.stdout + result.stderr),
              result.stdout + result.stderr)
        check("attestation failure leaves install untouched",
              program.read_bytes() == before)
        result = run_bootstrap("install", good, {"PATH": failing_path})
        check("bootstrap attestation failure refused",
              result.returncode != 0
              and "attestation verification failed"
              in (result.stdout + result.stderr),
              result.stdout + result.stderr)
        check("bootstrap attestation failure leaves install untouched",
              program.read_bytes() == before)
        if not windows:
            bare = td / "bare-bin"
            bare.mkdir()
            for tool in ("sh", "uname", "curl", "mktemp", "awk", "grep", "od",
                         "sha256sum", "shasum", "tr", "date", "wc", "sleep",
                         "chmod", "cp", "mv", "mkdir", "rm", "cat", "ls",
                         "basename", "readlink", "cmp", "rmdir"):
                found = shutil.which(tool)
                if found:
                    (bare / tool).symlink_to(found)
            result = run_installer("install", {
                "LAJUSH_RELEASE_BASE_URL": good, "PATH": str(bare)})
            check("missing gh refused",
                  result.returncode != 0
                  and "GitHub CLI (gh) is required"
                  in (result.stdout + result.stderr),
                  result.stdout + result.stderr)
            check("missing gh leaves install untouched",
                  program.read_bytes() == before)
        seen_gh = gh_log.read_text()
        check("provenance check pins repo and signer workflow",
              "attestation verify" in seen_gh
              and "-R UntaDotMy/lajush" in seen_gh
              and "--signer-workflow "
                  "UntaDotMy/lajush/.github/workflows/release.yml" in seen_gh,
              seen_gh)

        script_name = "install.ps1" if windows else "install.sh"
        tampered = make_release(td / "release-tampered-script", binary,
                                asset, corrupt_script=True)
        result = run_bootstrap("install", tampered)
        check("tampered installer script refused", result.returncode != 0
              and f"SHA-256 mismatch for {script_name}"
              in (result.stdout + result.stderr),
              result.stdout + result.stderr)
        check("tampered script leaves install untouched",
              program.read_bytes() == before)

        missing = make_release(td / "release-missing-script", binary,
                               asset, omit_script=True)
        result = run_bootstrap("install", missing)
        check("missing script checksum entry refused",
              result.returncode != 0
              and "does not list" in (result.stdout + result.stderr),
              result.stdout + result.stderr)
        check("missing entry leaves install untouched",
              program.read_bytes() == before)

        result = run_installer("update", {
            "LAJUSH_RELEASE_BASE_URL": good, "LAJUSH_FORCE_DOWNLOAD": "1"})
        check("update by verified download",
              result.returncode == 0 and program.exists(),
              result.stdout + result.stderr)

        result = run_bootstrap("update", good,
                               {"LAJUSH_FORCE_DOWNLOAD": "1"})
        check("bootstrap update by verified download",
              result.returncode == 0 and program.exists(),
              result.stdout + result.stderr)

        output_dir = tmp / "lajush-output"
        output_dir.mkdir(exist_ok=True)
        (output_dir / "leftover.txt").write_text("x")

        result = run_installer("uninstall")
        check("uninstall", result.returncode == 0, result.stdout + result.stderr)
        check("program removed", not program.exists())
        check("version tree removed", not (prefix / "lib" / "lajush").exists())
        check("temp output removed", not output_dir.exists())
        if windows:
            check("user PATH segment removed",
                  str(prefix / "bin") not in user_path_segments(env))
        else:
            rc = (home / ".bashrc").read_text()
            check("PATH marker removed", "lajush >>>" not in rc and "# user rc" in rc, rc)

        result = run_installer("uninstall")
        check("uninstall idempotent", result.returncode == 0,
              result.stdout + result.stderr)

        result = run_installer("install", {"LAJUSH_RELEASE_BASE_URL": good})
        check("reinstall after uninstall",
              result.returncode == 0 and program.exists(),
              result.stdout + result.stderr)
        result = run_installer("uninstall")
        check("uninstall after reinstall clean",
              result.returncode == 0 and not program.exists()
              and not (prefix / "lib" / "lajush").exists(),
              result.stdout + result.stderr)

        result = run_bootstrap("install", good)
        check("bootstrap fresh install",
              result.returncode == 0 and program.exists(),
              result.stdout + result.stderr)
        result = run_bootstrap("uninstall", good)
        check("bootstrap uninstall clean",
              result.returncode == 0 and not program.exists()
              and not (prefix / "lib" / "lajush").exists(),
              result.stdout + result.stderr)

        if not windows:
            result = run_bootstrap("install", good)
            shells = [program.with_name(name) for name in ("sh", "bash")]
            for shell in shells:
                shutil.copy(program, shell)
            own = {"PATH": str(program.parent) + os.pathsep + env["PATH"]}
            result = run_bootstrap("update", good, {**own, "LAJUSH_FORCE_DOWNLOAD": "1"})
            check("update run by lajush's own sh",
                  result.returncode == 0 and "Installed lajush " in result.stdout,
                  result.stdout + result.stderr)
            result = run_bootstrap("uninstall", good, own)
            check("uninstall run by lajush's own sh",
                  result.returncode == 0 and "lajush uninstalled." in result.stdout
                  and not any(path.exists() for path in (program, *shells)),
                  result.stdout + result.stderr)

    print("FAILURES", FAILURES)
    return 1 if FAILURES else 0


if __name__ == "__main__":
    sys.exit(main())
