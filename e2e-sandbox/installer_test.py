#!/usr/bin/env python3
"""End-to-end test for the one-line installers (install.sh / install.ps1).

Builds a local fixture "release" from a real lajush binary (the CI-built
artifact), then drives the installer through install, a corrupt-checksum
refusal, update by verified download, and uninstall, asserting that no
lajush files, PATH entries or temporary output remain afterwards.

On macOS there is no binary to install: the test asserts install.sh
refuses clearly and installs nothing.

Usage: installer_test.py --binary target/release/lajush[.exe]
       installer_test.py --expect-refusal        (macOS, native)
       installer_test.py --expect-refusal-stubbed (uname stubbed to Darwin;
                                                   synthetic, not native)
"""

import argparse
import hashlib
import os
import platform
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FAILURES = []


def check(name, condition, extra=""):
    print(("PASS " if condition else "FAIL ") + name + ("" if condition else f" {extra}"))
    if not condition:
        FAILURES.append(name)


def user_path_segments(env):
    out = subprocess.run(
        ["powershell", "-NoProfile", "-Command",
         "[Environment]::GetEnvironmentVariable('Path','User')"],
        env=env, capture_output=True, text=True)
    return [seg for seg in out.stdout.strip().split(";") if seg]


def make_release(directory, binary, asset, corrupt=False):
    directory.mkdir(parents=True, exist_ok=True)
    shutil.copy(binary, directory / asset)
    digest = hashlib.sha256((directory / asset).read_bytes()).hexdigest()
    if corrupt:
        digest = "0" * 64
    (directory / "SHA256SUMS").write_text(f"{digest}  {asset}\n")
    return directory.as_uri()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary")
    parser.add_argument("--expect-refusal", action="store_true")
    parser.add_argument("--expect-refusal-stubbed", action="store_true")
    args = parser.parse_args()

    windows = platform.system() == "Windows"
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
                       "LAJUSH_NO_CLIENT_INSTALL", "LAJUSH_FORCE_DOWNLOAD"):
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
        # The installer's PATH step must not see the prefix already on PATH.
        env["PATH"] = os.pathsep.join(
            p for p in env.get("PATH", "").split(os.pathsep) if str(prefix) not in p
        )

        def run_installer(mode, extra_env=None):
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
            print("FAILURES", FAILURES)
            return 1 if FAILURES else 0

        binary = Path(args.binary).resolve()
        program = prefix / "bin" / ("lajush.exe" if windows else "lajush")
        good = make_release(td / "release", binary, asset)
        bad = make_release(td / "release-bad", binary, asset, corrupt=True)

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

        result = run_installer("update", {
            "LAJUSH_RELEASE_BASE_URL": good, "LAJUSH_FORCE_DOWNLOAD": "1"})
        check("update by verified download",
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

    print("FAILURES", FAILURES)
    return 1 if FAILURES else 0


if __name__ == "__main__":
    sys.exit(main())
