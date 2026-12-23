"""Bash's own answers to the scripts in tests/shell/bash.json, which tests/shell.rs replays through lajush: checks them against the bash of this machine, which has to be the version the file names; `--write` records them anew. A script that answers otherwise is asked again alone: one that waits a tenth of a second for another program can be late on a busy machine.
To add a script, append an object with `run` (and `"stdin": true` for a script given on standard input, not after `-c`) to `cases`, then use `--write`. A script that lajush does not yet answer as bash does stands under `differing`."""
import argparse
import concurrent.futures
import functools
import json
import os
import resource
import shutil
import subprocess
import sys
import tempfile

CASES = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "tests", "shell", "bash.json")
BASH = "/bin/bash"
LIMIT = 20
LISTS = ("cases", "differing")
LIMITS = {"CORE": (0, None), "STACK": (8 << 20, None), "NOFILE": (4096, 4096), "NPROC": (10_000, 10_000), "SIGPENDING": (10_000, 10_000), "MEMLOCK": (1 << 20, 1 << 20)}


def answer(shell, case, prefix=()):
    """What a shell answers to a case in a folder of its own: output, status, and whether it wrote to standard error; None when it does not end.
    @param shell: the program; @param case: `run` and perhaps `stdin`; @param prefix: words before the program's own, such as `setpriv`."""
    folder = tempfile.mkdtemp(prefix="shell-case-")
    os.chmod(folder, 0o777)
    env = {"PATH": "/usr/bin:/bin", "HOME": folder, "LC_ALL": "C.UTF-8", "TZ": "UTC"}
    by_stdin = case.get("stdin", False)
    words = [*prefix, shell, *(["--norc", "--noprofile"] if by_stdin else ["-c", case["run"]])]
    given = case["run"].encode() if by_stdin else b""
    try:
        done = subprocess.run(words, input=given, capture_output=True, cwd=folder, env=env, timeout=LIMIT, start_new_session=True, check=False)
    except subprocess.TimeoutExpired:
        return None
    finally:
        shutil.rmtree(folder, ignore_errors=True)
    try:
        text = done.stdout.decode().replace(folder, "<D>")
    except UnicodeDecodeError:
        return None
    return {"out": text, "status": done.returncode, "err": bool(done.stderr)}


def set_limits():
    """Give this process, and so the shells it starts, the limits that `ulimit` prints in the answers: a machine's own depend on its memory and settings."""
    for name, (soft, hard) in LIMITS.items():
        kind = getattr(resource, f"RLIMIT_{name}")
        resource.setrlimit(kind, (soft, resource.getrlimit(kind)[1] if hard is None else hard))


def dump(recorded):
    """The file's text, one case to a line. @param recorded: bash's version, and the two lists of cases with their answers."""
    lists = (f'"{name}": [\n' + ",\n".join(json.dumps(case, ensure_ascii=False) for case in recorded[name]) + "\n]" for name in LISTS)
    return "{" + ", ".join([f'"bash": {json.dumps(recorded["bash"])}', *lists]) + "}\n"


def main():
    """Check or record; the exit status is 1 when an answer differs."""
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--write", action="store_true", help="record the answers of this machine's bash")
    options = parser.parse_args()
    with open(CASES, encoding="utf-8") as file:
        recorded = json.load(file)
    version = subprocess.run([BASH, "-c", "echo $BASH_VERSION"], capture_output=True, text=True, check=True).stdout.strip()
    if version != recorded["bash"]:
        sys.exit(f"this bash is {version}; the answers are those of {recorded['bash']}")
    set_limits()
    cases = [case for name in LISTS for case in recorded[name]]
    with concurrent.futures.ThreadPoolExecutor(os.cpu_count()) as pool:
        answers = list(pool.map(functools.partial(answer, BASH), cases))
    wrong = 0
    for case, now in zip(cases, answers):
        asked = {key: case[key] for key in ("run", "stdin") if key in case}
        if now is None or {**asked, **now} != case:
            now = answer(BASH, case)
        if now is None:
            sys.exit(f"no answer to {asked}")
        if {**asked, **now} != case:
            wrong += 1
            print(f"{asked}\n  recorded {({key: case.get(key) for key in now})}\n  now      {now}")
            case.clear()
            case.update(asked, **now)
    if options.write:
        with open(CASES, "w", encoding="utf-8") as file:
            file.write(dump(recorded))
    print(f"{len(cases)} cases, {wrong} {'recorded anew' if options.write else 'differ'}")
    sys.exit(bool(wrong) and not options.write)


if __name__ == "__main__":
    main()
