# File tools, archives and small commands

Status: unreleased, on `dev` after v0.0.10
Owner role: Documentation
Review date: 22 December 2026

What lajush's own `tar`, `zip`, `unzip`, `gzip`, `xz`, `bzip2`, `patch`, `chmod`, `chown` and small text tools take, and when they leave a command line to the system's program. The larger commands (`grep`, `sed`, `find`, `ls`, `awk`, `jq`, …) are in [Commands](commands.md).

## Who answers

On **Windows** lajush always answers itself: other programs stand under these names there (`tar`, `sort`, `find`).

On **Linux** a built-in takes nothing away from the system:

| Commands | Who answers on Linux |
|---|---|
| `chmod`, `chown`, `ps`, `pgrep`, `pkill`, `killall` | The system's program. lajush has these on Windows only. |
| `kill` | The shell's own, as in bash. |
| `tar`, `zip`, `unzip`, `patch`, `xz`, `unxz`, `xzcat`, `bzip2`, `bunzip2`, `bzcat`, `gzip`, `gunzip` | The program `PATH` names, when there is one: archives and patches depend on all it can do. Where there is none, as in a small container, lajush's own. |
| `zcat`, `gzip -dc`, `gunzip -c`, `gzip -d` in a pipe | lajush, in-process. |
| `cmp`, `column`, `diff`, `dos2unix`, `unix2dos`, `fd`, `file`, `grep`, `iconv`, `rg`, `stat`, `strings`, `tree`, `which`, `xargs`, `xxd` | lajush, in-process. A command line with an option it does not know goes to the system's program as it stands (`grep --color=always`, `diff -l`), before anything is read. Where there is none, it is refused with the command's own message and status. |

The program gets the same arguments, streams, folder and environment. To hide the system's programs from one command, give it another `PATH`: `(PATH=/nowhere; tar -tf a.tar)`.

`TZ` as the shell has it decides the times these commands read and show.

## Modes, owners, links and times

- On Linux what lajush writes keeps its mode: a file that `sed -i`, `patch`, `dos2unix`, `gzip`, `xz` or `bzip2` puts in the place of another has the mode of that one, and its owner when the administrator runs it. `gzip`, `xz` and `bzip2` keep the time too.
- `tar`, `zip` and `unzip` keep modes, times and symbolic links; `tar` also hard links, and owners for the administrator. New files lose the bits of the `umask`, as with the programs they stand in for (`tar -p` keeps them all).
- Windows files have no modes or owners. There `chmod` makes a file read-only when the mode leaves its owner no write permission (`444`, `a-w`) and writable when it gives it (`644`, `u+w`); other changes (`+x`) are accepted with nothing to do, as Git Bash accepts them. `chown` checks its files and changes nothing. `tar` stores folders as 0755 and files as 0644 (0444 when read-only), owned by 0. A symbolic link that Windows does not let the account make becomes a copy of what it names.

A file is written beside its place and then takes it whole, so a stopped command leaves the old one. The mode is set before the content can be read by others.

## Nothing is written outside the folder

- `tar` and `unzip` take a leading `/` and everything up to the last `..` off member names, and say so. They make links last or refuse to write through one that the same archive made.
- `patch` refuses names that are absolute, hold `..` or lead out of the folder through a symbolic link, turned around with `-R` or not. It answers as GNU patch 2.8.1, which mended [CVE-2026-115207](https://www.openwall.com/lists/oss-security/2026/10/26/14).

## `tar`

| | |
|---|---|
| Modes | `-c`, `-x`, `-t`; the first word may be letters without `-` (`tar czf a.tgz d`) |
| Archive | `-f FILE` (`-` or none: standard input or output), `-z`, `-J`, `-j` (gzip, xz, bzip2), `-a` (by the name's ending); a packed archive is known by its first bytes when read |
| Which members | names, `-C DIR`, `-T FILE`, `-X FILE`, `--exclude=GLOB`, `--exclude-vcs`, `--wildcards`, `--strip-components=N`, `-h` (what links name) |
| Extracting | `-O` (to standard output), `-k`, `--skip-old-files`, `-m` (no times), `-p`, `--no-same-permissions`, `--same-owner`, `-o`, `-P` (names as they are) |
| Written headers | `--mode=OCTAL`, `--owner=N`, `--group=N`, `--mtime=@SECONDS`, `--numeric-owner` |
| Status | 0, or 2 after an error |

Headers are GNU's, with `L` and `K` records for long names; pax records are read. Members are copied as they are read, never held whole. Not there: `-r`, `-u`, `-d`, `--delete`, multi-volume, sparse and incremental archives, zstd and other compressors.

## `zip` and `unzip`

`zip`: `-r`, `-q`, `-j` (names without folders), `-0` to `-9`, `-y` (links as links), `-D` (no entries for folders), `-X` (no exact times and owners), `-x` and `-i` with wildcards, `-u` and `-f` (only newer files), `-d` (take out), `-@` (names from standard input), `-` as the archive or as a file. A member is deflated when that makes it smaller, else stored. An archive already there keeps its other members as they are. Status: 0; 3 (not a zip archive), 6 (too big without zip64), 12 (nothing to do), 15 (the archive could not be written), 16 (bad arguments), 18 (a file could not be read).

`unzip`: `-l` and `-v` (list), `-Z1` (names only), `-t` (test), `-p` and `-c` (to standard output), `-d DIR`, `-o` (overwrite), `-n` (never), `-u` and `-f` (only newer ones), `-j` (no folders), `-C` (names in any case), `-D` (folders keep their time), `-q`, `-x MEMBER…`; members may be named with wildcards. With no one to ask, a file that is there already is kept, and the rest of them too, as Info-ZIP does when its question reads the end of input. Status: 0; 1 (a file not replaced, or a name made safe), 2 or 3 (a damaged archive), 9 (no archive), 11 (a member not found), 81 (a method or an encryption it cannot read).

Not there: zip64, encryption, archive comments, and methods other than stored and deflated.

## `gzip`, `xz` and `bzip2`

With `gunzip`, `zcat`, `unxz`, `xzcat`, `bunzip2` and `bzcat`. All three follow GNU gzip in how they treat files: `FILE` becomes `FILE.gz` (`.xz`, `.bz2`) and back, the original goes unless `-k`, no file or `-` filters standard input. Options: `-c`, `-d`, `-k`, `-f`, `-q`, `-v`, `-t`, `-l`, `-r`, `-n`, `-N`, `-S SUF`, `-1` to `-9` and their long names. Data is read and written as it goes, never held whole. A link, or a file with other links, is left alone unless `-f`. Status: 0; 1 for an error, 2 for a warning only.

## `patch`

Unified diffs (`diff -u`, `git diff` with its renames, copies, modes and links), context diffs and normal ones. Every CI run replays 232 answers recorded from GNU patch 2.8.1: what it says, its status, and every file it leaves behind.

A hunk is looked for near its line and, with less and less of its context (`-F N`), taken where it fits. One that fits nowhere goes to `FILE.rej`; a file changed at another place than the patch says is kept as `FILE.orig`. When a patch changes a file more than once, `FILE.rej` collects what failed each time and `FILE.orig` stays the version from before the first change. What GNU patch would ask at a terminal is answered as it is without one: with no.

Options: `-p N`, `-F N`, `-R`, `-N`, `-f`, `-t`, `-s`, `-E`, `-b`, `-z SUF`, `-l`, `-i FILE`, `-o FILE`, `-r FILE`, `-d DIR`, `--dry-run`, `--binary`, `--read-only=ignore|warn|fail`, `--no-backup-if-mismatch`, `--follow-symlinks`, `--verbose`, `-u`, `-c`, `-n` and their long names. Status: 0 when all applied, 1 when some hunk did not, 2 for trouble.

Differences from GNU: a patch with CR LF lines applies to a file whose own lines end in CR LF, where GNU reports the hunks as failed; a series may go on with a file it renamed before, or make a file again that it removed, where GNU loses that file; a `.rej` file says where a last line has no newline.

Nothing is written outside the folder, whatever names the patch holds and whatever links it makes first: a name with `..`, an absolute one and one that leads out through a link are refused, and rejects and old versions never go through a link. A file named on the command line may be anywhere.

Not there: ed scripts, binary patches, `--merge`, `--posix`, `-D`, `-Y`, `-B`, `-V`, `-g`, `-T`, `-Z`.

## `diff` and `cmp`

As GNU diffutils 3.12, to the byte: every CI run replays the answers recorded from it, which are the hunks it chooses, its messages and its statuses (0 same, 1 different, 2 trouble).

`diff` takes every output form (normal, `-u`, `-c`, `-y`, `-e`, `-f`, `-n`, `-D NAME`, `--line-format` and the rest), what to leave out (`-i`, `-E`, `-Z`, `-b`, `-w`, `-B`, `-I RE`, `--strip-trailing-cr`), folders (`-r`, `-N`, `-x`, `-X`, `-S`, `--no-dereference`, `--from-file`, `--to-file`), `-p`, `-F RE`, `--label`, `--color`, `--palette`, `-d`, `-H` and their long names. The search is Myers' with GNU's limits, so that where several sets of changes are equally short it chooses the one GNU does; its memory grows with the number of lines, not with the number of changes. A file with a NUL byte near its start is binary: two such files are read only up to the first difference.

`cmp` takes `-b`, `-i SKIP[:SKIP]`, `-l`, `-n LIMIT`, `-s`, the `SKIP` operands and sizes such as `10K` or `2MB`. It reads both files a block at a time, whatever their size.

Differences from GNU 3.12: names and values in messages stand between `'`, not curly quotes. `diff -Z` takes lines that end in several white-space characters for alike, as its manual says and GNU 3.10 does, where 3.12 reports some of them as changed even when they are the same; and `-E` still counts beside `-Z`. A control character before a tab takes up no column for `-E`, as for `-t`; 3.12 takes one off for it. `-l`, which pages with `pr`, and `--sdiff-merge-assist` go to the system's `diff`. `--help` is worded otherwise.

## Small commands

| Command | What it takes |
|---|---|
| `cmp` | Every option of GNU diffutils 3.12: see [`diff` and `cmp`](#diff-and-cmp). |
| `column` | `-t` with `-s` and `-o`, `-c N`, `-x`, as util-linux. |
| `cygpath` | Between `/c/dir/f`, `C:\dir\f` (`-w`) and `C:/dir/f` (`-m`), `-a`, `-p`, as MSYS2 for drive paths. |
| `diff` | Every option of GNU diffutils 3.12 but `-l`: see [`diff` and `cmp`](#diff-and-cmp). |
| `dos2unix`, `unix2dos` | Files in place, or a filter without files; `-q`. A file with a NUL byte is skipped. |
| `fd` | Every option of fd 10.5.2, with its statuses and messages (not the usage line below them); CI replays its recorded answers. Results come in path order, and `-x` runs commands at the same time but writes what they say in that order. `--color=always` writes no colors, and `--hyperlink` goes to the system's `fd`. |
| `file` | The kinds agents meet: text and its line ends, scripts, common images, archives and programs, devices, pipes and sockets; anything else is `data`. `-b`, `-i`, `-L`, `-h`. |
| `iconv` | `-f`, `-t`, `-c`, `-l`, `//IGNORE`, `//TRANSLIT`, the WHATWG encodings and UTF-16/32. `latin1` reads as windows-1252. |
| `rev`, `strings` | As util-linux and GNU binutils (`-n`, `-t`, `-f`). |
| `rg` | ripgrep's search on ripgrep 16's own libraries, with its options, `RIPGREP_CONFIG_PATH`, messages and statuses; CI replays its recorded answers. Results come in path order, however many threads search. Without a path it reads standard input where that is a file or a pipe, as ripgrep does, and the folder otherwise; a socket, which some programs leave open when they start lajush, counts only if there is something in it. `-P` is PCRE2 10.46 itself, as in ripgrep's releases. `--pre` goes to the system's `rg`. `-z` reads gzip, bzip2 and xz. |
| `stat` | The report, `-t`, `-L`, `-c`, `--printf` and the `%` directives of GNU coreutils; not `-f` (the file system); `%C` prints `?`. |
| `tree` | `-a`, `-d`, `-L N`, `-I`, `-P`, `-f`, `-F`, `-i`, `--dirsfirst`, `--noreport`, as tree 2. |
| `which` | `-a`; a command lajush runs itself, with no program on `PATH`, prints `NAME: shell built-in command`. |
| `xargs` | Every option of GNU findutils 4.11.0, with its messages, statuses and size limits; CI replays its recorded answers. `-P N` runs N commands at a time, and input is read as commands need it. As with GNU's, a shell function is not found: `export -f f`, then `xargs bash -c 'f "$@"' _`. `-p` and `-o` need a terminal, which lajush never takes from its caller: they fail as GNU's do without one, and run nothing. On Windows a command line stops at 32,000 characters, as the system's limit is 32,767. |
| `xxd` | `-p`, `-i`, `-u`, `-c N`, `-g N`, `-l N`, `-s N`, `-r`, as vim's. |
| `kill` | As bash's: `TERM` unless another signal is named, several processes, groups (`-- -ID`), `-l` and its messages. A signal the shell sends itself (`kill $$`) runs the shell's `trap`; one from another program does not yet, and has its default effect. On Windows any signal but 0 ends the process, with status 128 plus its number. |
| `jobs`, `wait`, `disown` | As bash's: every option, job specs (`%1`, `%+`, `%name`, `%?part`), `wait -n` for the next job to end and `wait -p VAR` for its ID, and `kill %1` ends a job whatever it is made of. A job that is over is listed until the shell has waited for another process, and always with job control (`set -m`); its status stays for `wait`. Known gaps below. |
| `logout`, `suspend` | As bash's in a shell that is not a login shell or has no job control: they say so, status 1. `suspend -f` too, for it would stop lajush, and with it every other command of an MCP session. |
| `ps`, `pgrep`, `pkill`, `killall` | Windows only: processes by id or name. Signals as for `kill` there. |

## Known gaps

- `$!` is empty after `cmd &`. `jobs -p` prints the ID of each job: `server & jobs -p %+ > pid`, then `kill $(cat pid)`, also from a later command of the same MCP session. The ID is the program's where a job is one program or a pipeline of them; anything else has a number of its own, above every process ID, that only lajush's `kill` and `wait` know.
- `jobs` prints nothing in `$(…)`, `<(…)` or a pipe, for the shell that runs there does not see the jobs of the one that started it: write to a file, as above. A loop that counts `$(jobs -r | wc -l)` to keep N running never waits; use `wait -n`, or `xargs -P N`.
- `kill %1` ends a job without running a `trap` set in it.
- A command that runs inside lajush (`awk`, `jq`, `grep`; a loop of built-ins) has no process to end. It looks for itself whether `kill %1`, a time limit or a cancelled call has ended it, each time it reads or writes and every so often in between, and stops there; a file it had not finished (`sed -i`, `gzip`, `zip`) goes with it. Four things never look, and use a processor until they are done or lajush ends: a loop of nothing but arithmetic or assignments (`while ((1)); do x=1; done`), one very large brace expansion (`{1..100000000}`), and `read` and `mapfile` on input that has no line end and no end.
- On Windows `/dev/zero`, `/dev/random` and `/dev/urandom` are known as operands of the commands that run inside lajush, but not after `<`: write `cat /dev/zero | …`.
- After `exec 3> >(command)`, `exec 3>&-` does not end that command's input: it ends with the shell. `{ …; } > >(command)` does not have this gap.
- `cp -f` onto a file its owner may not write, run by the administrator, gives the copy the mode a new file gets: uutils 0.12.0, the coreutils copy lajush carries, does so.
- `grep` prints a line that is not UTF-8 as it is, as GNU does in the C locale; in a UTF-8 locale GNU says `binary file matches` for it. A NUL byte makes a file binary in both.
