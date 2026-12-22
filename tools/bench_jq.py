"""Times the built-in jq against native builds of jq and prints a Markdown table: python3 tools/bench_jq.py LAJUSH [NAME=JQ ...]"""

import argparse
import json
import os
import shlex
import statistics
import subprocess
import sys
import tempfile
import time

COMMANDS = [
    "-n 1",
    "length big.json",
    "-c . big.json",
    ". big.json",
    "-c . lines.json",
    "-c '.[]' big.json",
    "-c 'map(select(.id > 5))|length' big.json",
    "-c 'group_by(.tags[1])|length' big.json",
    "-c --stream . big.json",
    "-r '.[]|.name|ascii_downcase|test(\"9+\")' big.json",
    "-n 'reduce range(1000000) as $i (0; . + $i)'",
    "-n '[range(300000)]|sort|length'",
    "-c '.[0]' huge.json",
]


def rows(count):
    """@param count: how many objects to make."""
    return [{"id": at, "name": f"Name {at}", "tags": ["a", f"t{at % 7}", {"deep": [at, at + 1]}], "v": at * 1.5} for at in range(count)]


def fixtures(folder):
    """@param folder: where to write the inputs."""
    some = rows(20000)
    with open(os.path.join(folder, "big.json"), "w", encoding="utf-8") as out:
        json.dump(some, out, indent=1)
    with open(os.path.join(folder, "lines.json"), "w", encoding="utf-8") as out:
        for row in some * 4:
            out.write(json.dumps(row, separators=(",", ":")) + "\n")
    with open(os.path.join(folder, "huge.json"), "w", encoding="utf-8") as out:
        for _ in range(20):
            json.dump(some, out, separators=(",", ":"))
            out.write("\n")


def once(argv, folder):
    """@param argv: the command. @param folder: where to run it."""
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        start = time.perf_counter()
        status = subprocess.call(argv, cwd=folder, stdin=subprocess.DEVNULL, stdout=out, stderr=err)
        took = (time.perf_counter() - start) * 1000
        out.seek(0)
        err.seek(0)
        return took, (status, out.read(), err.read())


def main():
    """Runs each command in turn on every program and stops if one fails or their answers differ."""
    parser = argparse.ArgumentParser()
    parser.add_argument("lajush")
    parser.add_argument("native", nargs="*", default=["jq=jq"], help="NAME=PROGRAM")
    parser.add_argument("--rounds", type=int, default=9)
    given = parser.parse_args()
    programs = [("lajush", None)] + [tuple(one.split("=", 1)) for one in given.native]
    lines = ["| `jq` … | " + " | ".join(f"{name}, ms" for name, _ in programs) + " |", "|---|" + "---:|" * len(programs)]
    with tempfile.TemporaryDirectory() as folder:
        fixtures(folder)
        for command in COMMANDS:
            took = {name: [] for name, _ in programs}
            answers = {}
            for turn in range(given.rounds):
                order = programs[turn % len(programs):] + programs[:turn % len(programs)]
                for name, program in order:
                    lajush = [os.path.abspath(given.lajush), "run", "--cap", "0", "jq " + command]
                    ms, answers[name] = once(lajush if program is None else [program, *shlex.split(command)], folder)
                    took[name].append(ms)
            if any(answer != answers["lajush"] or answer[0] != 0 for answer in answers.values()):
                sys.exit(f"answers differ or fail: jq {command}")
            cells = [f"{statistics.median(took[name]):.1f}" for name, _ in programs]
            shown = command.replace("|", "\\|")
            lines.append(f"| `{shown}` | " + " | ".join(cells) + " |")
            print(lines[-1], file=sys.stderr, flush=True)
    print("\n".join(lines))


if __name__ == "__main__":
    main()
