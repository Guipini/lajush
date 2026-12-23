# The shell engine

Status: unreleased, on `dev` after v0.0.10
Owner role: Documentation
Review date: 23 December 2026

What reads and runs the command lines given to lajush, how it is held against bash, and what it still answers differently.

## Where it comes from

lajush's shell is [brush](https://github.com/reubeno/brush), a bash-compatible shell written in Rust (MIT, [its licence](../vendor/brush/LICENSE)), changed for lajush. Its source stands in this repository, under [`vendor/brush`](../vendor/brush), so a change to the shell and a change to lajush are one pull request, checked by one CI run, and a build needs no other repository.

| Crate | What it holds |
|---|---|
| `brush-parser` | Reading: words, quotes, here-documents, arithmetic, patterns, aliases. |
| `brush-core` | Running: variables, expansion, functions, pipelines, jobs, traps, redirections, limits. |
| `brush-builtins` | `cd`, `declare`, `read`, `printf`, `trap`, `wait`, `ulimit` and the other built-in commands of bash. |
| `brush-coreutils-builtins` | The uutils coreutils (`cp`, `mv`, `ls`, …) as commands inside the process. |

What agents call most (`grep`, `sed`, `awk`, `jq`, `rg`, `find`, `sort`, `tar`, `kill`, …) is lajush's own, in `src/`: see [Commands](commands.md) and [File tools](file-tools.md).

## How it is checked

- **Bash's own answers.** `tests/shell/bash.json` holds 4,825 scripts with what bash 5.2.21 answers: standard output, status, and whether it writes to standard error. CI on Linux replays them all through lajush (`tests/shell.rs`). 4,529 of them (93.9 %) are answered as by bash; the other 296 stand in a list of their own, which has to be true as well: a script that is answered right has to leave it. The scripts come from brush's compatibility cases and from lines written while each part was mended. They were chosen to find differences, so the share says nothing about everyday commands.
- **The recording is checked too.** `python3 tools/record_shell.py` asks the bash of the machine again and fails when an answer differs; `--write` records anew. Both give the scripts the same resource limits and no other descriptors than the three standard ones, whatever the machine has. A script whose answer depends on the machine (its name, its processor, its coreutils) does not belong in the file.
- The engine's own unit tests run in CI: `cargo test --manifest-path vendor/brush/Cargo.toml`.
- Clippy and the compiler refuse any warning in the engine, as in lajush.

## What a command can and cannot do to the server

One server process runs the commands of all sessions. Of what a command changes, only this command sees it, or its session:

- `umask` and `ulimit` hold for the shell that sets them and the programs it starts. The server's own mask and limits stay.
- `kill -9 $$`, `kill $$`, `exit` and `exec PROGRAM` end the command's shell with the status bash gives (137, 143, …), not the server.
- The programs of a command share a process group of their own, so a script's `kill 0` ends them, and neither the server nor the agent's client.
- `trap`, `set`, `shopt`, variables, functions and the folder belong to the session, or to the subshell they are set in.
- `$$` is the server's process ID. A program that signals it (`/bin/kill -9 $$`) does end the process: see [Architecture](architecture.md).

What a command leaves running goes on in the MCP server until its session or the server ends; `lajush run` ends it with the command. On Linux the server takes in programs that lose their parent or detach themselves, collects them when they end, and ends them with itself. At most 1,024 shell tasks run at once.

## Ctrl-C and other interrupts

While the shell waits for a program, a pipeline or a `( … )`, Ctrl-C (`SIGINT`) is for what runs there. The shell goes on if that chose to go on, and ends with it if the signal ended it; a `trap` for `INT` runs either way. When the shell itself is at work, in a loop, in `read`, in `wait`, it ends at once. Background jobs ignore `SIGINT` and `SIGQUIT`, as in bash, except a function or built-in command started on its own with `&`, which heeds `SIGINT`. The process decides in the signal's handler ([`src/os_signals.rs`](../src/os_signals.rs), on Windows the console's, [`src/os_signals_windows.rs`](../src/os_signals_windows.rs)), so the answer does not depend on which of the two, the program's end or the signal, the shell hears of first.

## What differs from bash

By choice:

- `extglob` is on from the start.
- `bash -i`, `-r`, `--debugger`, `--dump-strings`, `-D` and `--pretty-print` are refused with a message.
- Messages of the shell itself start with `error:` or the command's name, not with `bash: line 1:`.
- Associative arrays print in the order of their keys.

Known, and listed under `differing` in `tests/shell/bash.json`: completion (`compgen`, `complete`) knows fewer kinds of words; prompts (`PS1`, `${x@P}`) lack some escapes; `trap '' PIPE` does not reach built-in tools; a here-document cut short by the end of input runs without bash's warning; `$BASH_VERSINFO` and `$MACHTYPE` are lajush's own; a file name that is not UTF-8 reaches a program under another name.

## Changing it

1. Change `vendor/brush` and add the script that showed the fault to `tests/shell/bash.json` (`tools/record_shell.py --write` records bash's answer).
2. Look for the same fault elsewhere: a rule of bash is often read in more than one place, such as `declare`, `local`, `export` and `readonly`.
3. Run `cargo test --test shell`, and the engine's own tests.
