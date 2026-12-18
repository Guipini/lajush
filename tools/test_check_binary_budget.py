#!/usr/bin/env python3
"""Tests for check_binary_budget.py; run directly, exit 0 on success.
@param argv - unused; @returns process exit code.
"""
import importlib.util
import os
import sys
import tempfile


def load_module():
    """@returns the check_binary_budget module loaded from beside this file.
    """
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check_binary_budget.py")
    spec = importlib.util.spec_from_file_location("check_binary_budget", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    """@returns 0 when every assertion passes.
    """
    gate = load_module()
    with tempfile.TemporaryDirectory() as root:
        binary = os.path.join(root, "fake-bin")
        with open(binary, "wb") as handle:
            handle.write(b"x" * 4096)
        assert gate.main([binary, "--max-bytes", "4096"]) == 0
        assert gate.main([binary, "--max-bytes", "4095"]) == 1
        assert gate.main([binary, "--max-gzip-bytes", "100000", "--max-rss-kib", "1048576",
                          "--runs", "2", "--", sys.executable, "-c", "pass"]) == 0
        fixture = os.path.join(root, "fixture")
        total = gate.generate_fixture(fixture, 8)
        assert total > 0
        written = sum(len(files) for _, _, files in os.walk(fixture))
        assert written == 8, written
    print("test_check_binary_budget: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
