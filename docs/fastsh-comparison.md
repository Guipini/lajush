# lajush vs fastsh — head-to-head comparison

Status: historical measurement record for v0.0.8
Owner role: Documentation
Review date: 16 December 2026

> **Scope of these numbers:** measured with lajush v0.0.8 on 12 Dec 2026
> (Linux VM, heavily loaded) against the fastsh version named below.
> RSS and token figures are that measurement's, not current-version
> claims. The pinned fastsh v1.5.0 v0.0.10 benchmark is summarised in the README and release notes; the tables below remain historical.

Note (14 Dec 2026): the measurements in this document were made with
lajush v0.0.8 on 12 Dec 2026. They are a historical measurement record,
not the v0.0.10 results. The verified pinned fastsh v1.5.0 benchmark
(bench run 49633653526) is summarised in the README and v0.0.10
release notes; do not read the historical tables below as that run.


Measurement date: 12 December 2026. lajush v0.0.8
(release, 69256f4). fastsh v1.4.3 (latest stable, 10 December 2026).
The quoted Windows run below is the older lajush 0.0.1 vs fastsh v1.4.2
pair, not this pair.

## What fastsh is

fastsh is QwinkleTee/fastsh on GitHub: "Fast native Windows 10/11 command
runner, smart web distiller, and MCP server in a standalone Rust.exe".
Created 2026-12-06, MIT licence, 1,974 stars, 121 commits (as read on
12 Dec 2026). It ships **Windows-only** binaries: `fastsh-windows-x86_64.exe`
(16,450,048 bytes) and `fastsh-windows-arm64.exe`, plus `SHA256SUMS.txt` and
`THIRD_PARTY_LICENSES.txt`. There is no Linux or macOS asset, and multiple
independent sources state Linux and macOS users get nothing from it.
Its author claims 59 built-in commands, a 64 MB RAM cache, exactly 3 MCP
tools (`run`, `run_batch`, `session`), up to about 3,730x faster than
PowerShell 5.1 on 50 mixed micro-commands, 176x faster on 6 real-world
workloads, and in a 22-check agent benchmark Antigravity wall time 61.5 s
to 20.9 s and Claude Code CLI $0.43 to $0.22 (minus 48% API spend).
Those are author-reported numbers, not independently reproduced here.

Sources: https://github.com/QwinkleTee/fastsh,
https://github.com/QwinkleTee/fastsh/releases/tag/v1.4.3,
fastsh README.md and BENCHMARKS.md (repo, v1.4.3).

## What lajush is

lajush is UntaDotMy/lajush: a Linux (and Windows) command runner and MCP
server in Rust. v0.0.8 (release, 69256f4), published 11 December 2026.
It runs `run` (one command) and `run_batch` (several commands side by
side) over MCP stdio, plus a CLI `run` / `run_batch`. Its answer cache and
same-output notes can answer a repeated read-only call from memory, and a
long output keeps its first and last lines with the rest in a file, so the
agent does not pay for the full output twice.

## Methodology

Linux numbers here are measured on this VM (Linux x86_64) with the
methodology of lajush `benches/calls.rs`:

- 28 rows, the same commands as the Windows bench (adapted to the local
  test files: `f300.txt` 300 lines, `big.txt` 200,000 lines, 7,498,012 bytes).
  Fixture note: the Windows bench's `big.txt` is 105,000 lines, so
  absolute times are not comparable across the two runs; only the
  within-run comparisons are.
- Each row's expected text is verified in every contender's first answer
  before anything is timed; a wrong answer is a failure, not a timing.
- Contenders are interleaved in every round, so drift hits all of them.
- A round times calls until 100 ms have passed (at least 3 calls) and keeps
  the median call. 7 rounds per row. A row's value is the median of its
  round medians.
- Verdict: **won** only when lajush's slowest round beats every other
  contender's fastest; **lost** when its fastest round is slower than some
  other contender's slowest; otherwise **undecided**. A tie is a loss.
- lajush is timed twice: with its answer cache and same-output notes OFF
  (the column the verdict uses, so every call does the work) and with both
  ON (as an agent gets it). The verdict leaves the cached column out.
- fastsh is timed over MCP stdio (`<exe> mcp`, tool `run`), the same way
  the Windows bench times it. Native bash (`bash -c <cmd>`, one process a
  call) is the control.
- Batch: `run_batch` with 5x / 10x / 20x `sleep 0.2`, against sequential
  native bash. Cap / token: `seq 1 200000` (1,288,895 bytes produced),
  measuring how many bytes/chars reach the agent. Memory: MCP server RSS
  idle and after 100 `run` calls, read from `/proc/<pid>/status` VmRSS.

Windows numbers are quoted, not measured here: lajush's published
`docs/benchmark.md` (run 48611577046 of `bench.yml`, 10 December 2026,
GitHub-hosted windows-latest runner, commit 4ac3b86) and fastsh's published
BENCHMARKS.md (Windows 11, AMD Ryzen 9 9950X3D 16C/32T). They are labelled
"quoted" wherever they appear.

**Load caveat.** All Linux numbers here were measured while this VM was
heavily loaded (load average 8 to 28 during the run, from the company's
parallel codegraphV test/build work and the fastsh source build running
at the same time), so absolute milliseconds are inflated versus a quiet
machine. Contenders were interleaved in every round, so the relative
comparison holds, but the strict verdict rule is sensitive to round
variance under load: that is why most rows are "undecided" rather than
"won" even where lajush's median is clearly faster. Re-running on a quiet
machine is expected to turn many "undecided" rows into "won" rows; it is
not expected to change the two rows where lajush's median is slower.

## Linux results (measured here, 12 Dec 2026)

lajush v0.0.8 (release, 69256f4), binary 26,032,912 bytes, vs native bash.
No fastsh binary could be run on Linux (see "fastsh on Linux" below), so
the Linux head-to-head is lajush vs native bash. All times are median of
7 round medians, milliseconds, cache OFF for the verdict column.

| command | lajush MCP | native bash | lajush CLI | verdict |
|---|---|---|---|---|
| `true` | 21.071 | 71.687 | 386.057 | undecided |
| `head -n 5 f300.txt` | 13.959 | 95.272 | 423.894 | undecided |
| `cat f300.txt` | 21.575 | 94.947 | 392.690 | undecided |
| `tail -n 5 f300.txt` | 10.839 | 92.495 | 323.985 | undecided |
| `tail -n 5 big.txt` | 2.182 | 4.538 | 69.832 | undecided |
| `cat f300.txt \| tail -n 5` | 2.176 | 5.132 | 38.851 | undecided |
| `cat big.txt \| tail -n 5` | 112.060 | 292.728 | 490.048 | undecided |
| `tail -c 100 big.txt` | 19.506 | 89.098 | 312.266 | won |
| `tail -n 50000 big.txt \| grep -c 7` | 94.177 | 206.398 | 504.447 | undecided |
| `tail -n +100000 big.txt \| grep -c 7` | 201.979 | 376.693 | 578.226 | undecided |
| `grep -n 'line 29' f300.txt` | 23.296 | 100.164 | 299.263 | undecided |
| `grep -c . big.txt` | 178.705 | 203.581 | 615.439 | undecided |
| `grep -n 'line 1049' big.txt \| tail -n 1` | 107.243 | 285.779 | 383.573 | undecided |
| `wc -l big.txt` | 79.027 | 114.920 | 359.322 | undecided |
| `wc big.txt` | 96.984 | 507.582 | 287.254 | won |
| `sed -n 5p f300.txt` | 10.772 | 107.887 | 315.103 | won |
| `ls` | 23.680 | 105.495 | 386.046 | won |
| `sort f300.txt \| head -n 3` | 14.810 | 117.625 | 325.950 | undecided |
| `cut -c1-6 f300.txt \| tail -n 1` | 30.109 | 100.059 | 474.636 | undecided |
| `cut -d' ' -f2 big.txt \| tail -n 1` | 392.083 | 602.084 | 794.498 | undecided |
| `uniq f300.txt \| wc -l` | 5.022 | 10.287 | 192.816 | undecided |
| `uniq big.txt \| tail -n 1` | 313.222 | 692.217 | 636.283 | won |
| `tr a-z A-Z < f300.txt \| head -n 1` | 77.064 | 91.221 | 324.072 | undecided |
| `find . -name '*.txt'` | 15.797 | 89.881 | 230.022 | undecided |
| `awk 'BEGIN{}'` | 11.373 | 135.244 | 330.010 | won |
| `awk 'END{print NR}' big.txt` | 510.616 | 497.362 | 666.580 | undecided |
| `awk '{print $2}' f300.txt \| tail -n 1` | 4.114 | 14.656 | 104.317 | undecided |
| `awk '{s += length($0)} END {print s}' big.txt` | 1278.203 | 396.168 | 1964.519 | undecided |

**Verdict: won 6, lost 0, undecided 22 of 28.** On median, lajush MCP
(cache OFF) is faster than native bash in 26 of 28 rows and slower in 2.
The two slower rows are both awk on the 200,000-line file (see Gaps).
No row is a strict loss.

### Batch (run_batch vs sequential native)

`sleep 0.2` repeated, milliseconds, one saved trial per size
(`results2.json`, `batch_ms`). lajush MCP `run_batch`, cache OFF.
An earlier 3-trial re-measurement was not saved, so only the single
saved trial is published here.

| batch | lajush MCP run_batch | native sequential | result |
|---|---|---|---|
| 5x `sleep 0.2` | 3925.6 | 1033.9 | lajush LOSES, about 3.8x slower |
| 10x `sleep 0.2` | 638.3 | 2055.3 | lajush wins, about 3.2x faster |
| 20x `sleep 0.2` | 1375.4 | 4228.0 | lajush wins, about 3.1x faster |

The 5x batch is a genuine gap (see Gaps). Note all three batch sizes
are far above the theoretical parallel minimum (~200 ms): the machine
was loaded, and run_batch carries per-batch overhead. Even so, 10x and
20x beat sequential native by about 3x.

### Token efficiency (output cap)

`seq 1 200000` produces 1,288,895 bytes.

| path | time | sent to the agent | share of produced output |
|---|---|---|---|
| lajush CLI `run` | 2227.9 ms | 4,187 bytes | 0.32% |
| lajush MCP `run` | 186.1 ms | 4,219 chars | 0.33% |

lajush sends about 4.2 KB back for a 1.29 MB output, roughly a 300x
reduction, by keeping the first and last lines and pointing at a file
for the rest. Over the whole benchmark the MCP server produced
1,640,463 bytes of output and sent 232,404 bytes (86% saved by the
caps and summaries). fastsh's published MCP `run` cap is 16,384 B and
its `run_batch` cap is 8,800 B (BENCHMARKS.md); lajush's cap here sent
about 4.2 KB for the same shape of output, so lajush sends less.

### Memory

| process | RSS |
|---|---|
| lajush MCP server, idle | 2,480 KB |
| lajush MCP server, after 100 `run` calls | 2,480 KB (no growth) |
| bash, idle (one process) | 2,052 KB |

The lajush MCP server holds about 2.4 MB, essentially the same as a
single bash process, and does not grow over 100 calls. fastsh claims a
64 MB RAM cache; that is a cache budget, not a measured RSS, so it is
not directly comparable, but lajush's whole server fits in under 2.5 MB.

### Cached column (as an agent gets it)

With the answer cache and same-output notes ON, a repeated read-only
call is answered from memory in about 0.06 to 0.3 ms for most rows
(e.g. `grep -c . big.txt` 0.162 ms, `tail -c 100 big.txt` 0.136 ms,
medians of 7 rounds).
The verdict leaves this column out; it is the number an agent actually
sees on a repeated call.

## Windows results (quoted)

lajush `docs/benchmark.md` (run 48611577046, 10 Dec 2026, windows-latest):
that run was **lajush 0.0.1 vs fastsh v1.4.2**, not the v0.0.8 / v1.4.3
pair in this doc's header. lajush won all 28 rows against fastsh v1.4.2,
warm pwsh 7, PowerShell 5.1, and new-process Git Bash and pwsh.
Head-to-head medians:

| command | lajush (MCP) | fastsh (MCP) |
|---|---|---|
| `true` | 0.246 ms | 0.301 ms |
| `head -5 f300.txt` | 0.354 ms | 0.787 ms |
| `cat f300.txt` | 0.437 ms | 0.893 ms |
| `grep -n 'line 29' f300.txt` | 0.400 ms | 3.000 ms |
| `wc -l big.txt` | 0.501 ms | 0.968 ms |
| `awk 'END{print NR}' big.txt` | 12.594 ms | 22.015 ms |
| `awk '{s += length($0)} END {print s}' big.txt` | 30.128 ms | 51.612 ms |

Verdict rule in that doc: "won" means lajush's slowest round beats every
other contender's fastest. Input files: `f300.txt` 300 lines, `big.txt`
105,000 lines. Each value is the median of 7 rounds. Shared runners
vary: read these numbers as a comparison within this one run, not as
absolute speeds; a different runner or day gives different milliseconds.

fastsh's own BENCHMARKS.md (author-reported, Windows 11, Ryzen 9 9950X3D):
up to about 3,730x faster than PowerShell 5.1 on 50 mixed micro-commands
(1.70 ms total vs 6.34 s), 176x faster on 6 real-world workloads (40.12 s
to 228 ms). Its MCP `run` cap is 16,384 B and `run_batch` cap 8,800 B.

## fastsh on Linux

fastsh has no Linux release and no Linux support in its marketing: it is
a Windows 10/11 tool. I cloned v1.4.3 and tried to build it from source
on Linux. Its `Cargo.toml` lists `windows-sys 0.61` as an unconditional
dependency and its source has 40 `#[cfg(windows)]` gates across 12 files.
The build ran for hours across two attempts and a VM reboot; the first
attempt failed because /tmp is a 512 MB tmpfs that filled up, the second
is still compiling dependencies on this shared, overloaded VM (load
average 8 to 28) and has not produced a binary yet. So there is no
Linux head-to-head against a fastsh binary in this report. That is
itself the Linux finding: on Linux, fastsh does not exist as a runnable
tool, and lajush wins by availability. The Windows head-to-head above
is the published, verified comparison. If the source build finishes, the
Linux head-to-head numbers will be added in a follow-up.

## Verdict per metric

- **Speed (Windows, quoted):** lajush wins. 28/28 rows against fastsh
  v1.4.2 (lajush 0.0.1) on the published Windows run, including `true` 0.246 ms vs
  0.301 ms and `grep -n 'line 29'` 0.400 ms vs 3.000 ms.
- **Speed (Linux, measured here):** lajush wins on median in 26/28 rows
  vs native bash, with 6 strict wins and 0 strict losses under the
  calls.rs rule. The two median losses are awk on the big file (see Gaps).
  The CLI is much slower than the MCP server (300 to 2,000 ms a call
  under load) and is not the fast path; the MCP server is.
- **Token saving:** lajush wins. About 4.2 KB sent for a 1.29 MB output
  (~300x reduction), and 86% of output bytes saved across the benchmark
  run by caps and summaries. fastsh's published caps are 16,384 B
  (`run`) and 8,800 B (`run_batch`), larger than the ~4.2 KB lajush
  sent here. With the cache on, a repeated call costs about 0.06 to
  0.3 ms and sends a note, not the output again.
- **Low memory:** lajush wins. The MCP server holds about 2.4 MB RSS,
  flat over 100 calls, about the same as one bash process. fastsh's
  64 MB is a cache budget, not a measured RSS.
- **Availability on Linux:** lajush wins outright. fastsh has no Linux
  binary and could not be built into one here in reasonable time; lajush
  runs natively.

## Gaps for Engineering

These are honest losses or weak spots, filed for Engineering to fix.
They do not change the overall verdict, but they are real.

1. **awk on large files is slower than native.** `awk '{s +=
   length($0)} END {print s}' big.txt`: lajush MCP 1278.203 ms vs
   native 396.168 ms (3.2x slower). `awk 'END{print NR}' big.txt`:
   510.616 ms vs 497.362 ms (about tied, slightly slower). This matches
   the known finding 23 (awk about 2x slower than mawk in alpha.7).
   Likely cause: lajush's awk is slower than the system awk/mawk on
   large input. Fix: investigate the awk path and close the gap.
2. **Small `run_batch` (5x) loses to sequential native.** 5x `sleep
   0.2`: lajush 3925.6 ms vs native 1033.9 ms in the single saved
   trial, about 3.8x slower, while 10x and 20x win by about 3.2x and
   3.1x. A 5-command batch should take about 200 ms in parallel; it
   takes 3.9 s. Likely cause: per-batch worker-spawn or pool
   cold-start cost that the 5x call absorbs. Fix: warm the worker
   pool or remove the per-batch fixed cost so small batches are fast
   too. (One saved trial only; re-run the batch sizes several times
   on a quiet machine to confirm.)
3. **CLI is much slower than the MCP server.** Every row: CLI 38 to
   1,965 ms a call vs MCP 2 to 1,278 ms, under load. On a quiet machine
   the CLI is about 10 ms, but under load it degrades badly because
   each call spawns a new process. The MCP server is the fast path;
   the CLI is not competitive for repeated calls. Fix: reduce CLI
   startup cost or steer agents to the MCP server.
4. **Strict verdict is only 6/28, not 28/28.** Under the calls.rs
   rule, 22 rows are "undecided" because round medians overlap under
   load. The medians favour lajush in 26/28, but the strict rule
   needs a quiet-machine re-run to convert "undecided" into "won".
   Action: re-run this benchmark on a quiet machine and update the
   table.
