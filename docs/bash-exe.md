# As `bash.exe`

Status: current for v0.0.10
Owner role: Documentation
Review date: 16 December 2026

Copied (or linked) as `bash.exe` or `sh.exe`, lajush takes bash's command line, so a tool that runs Git Bash runs lajush with no change on its side: `bash -c '<command>' [name [args]]`, `bash -lc ...`, `bash script.sh args`, or a script on standard input, with option clusters, `-e`, `-u`, `-x`, `-o`, `-O`, `-s` and `+x` forms. MSYS-style paths name drives as in Git Bash: `/c/dir` is `C:\dir`, in `cd`, redirections, globs, program names and the operands of the built-in file commands (`ls`, `cat`, `cp`, `mv`, `rm`, `mkdir`, …), and `pwd -W` prints `C:/dir`. Differences from bash: `-l` reads no profile (no run reads `~/.bashrc`); interactive (`-i`) and restricted (`-r`) shells are refused; a script on standard input is read whole before it runs; other programs get their arguments as written, with no MSYS path conversion, except that an argument `/dev/null` reaches a program as `NUL` (as Git Bash passes it) and the `/dev/fd/N` that `<(…)` passes becomes the path of a temporary file holding the command's whole output, removed once the program ends; such a program starts only once that command has finished. `>(…)`, `--opt=/dev/fd/N` and `/dev/stdin` reach a program as written.
