# Binary size and memory budget

Status: approved. The budget tiers below were approved by the owner
on 20 December 2026 at the values proposed from the measured
baseline; the CI ceilings are regression ceilings derived from that
measurement.
Owner role: Engineering with Testing
Review date: 20 December 2026

## Measured baseline (18 December 2026)

Method: CI artifact from the exact `dev` head
`c157e47aa9746f34a10e41f6d5e1be811cb20b72` (workflow `ci`, run
50308232952), measured once for size (deterministic) and with
Python `gzip` level 9 for compressed size.

| Item | Bytes | MiB |
| --- | ---: | ---: |
| Linux binary (`lajush-linux` artifact) | 26,405,376 | 25.18 |
| Linux artifact zip | 11,540,104 | 11.01 |
| Linux binary, gzip level 9 | 11,263,876 | 10.74 |
| Windows binary (`lajush-windows` artifact) | 25,532,928 | 24.35 |
| Windows artifact zip | 10,394,554 | 9.91 |

ELF section breakdown of the Linux binary: `.text` 18,237,232 bytes
(69.0%), `.rodata` 4,223,592 (16.0%), `.eh_frame` 1,203,644 (4.6%),
`.rela.dyn` 978,768 (3.7%), `.data.rel.ro` 944,872 (3.6%) and
`.gcc_except_table` 636,596 (2.4%). The binary is stripped, built
with `opt-level = 3`, fat LTO and one codegen unit, and links only
`libgcc_s`, `libm` and `libc` dynamically. Size is therefore code,
not symbols: the bundled shell, coreutils set, `jq` implementation
and the HTTPS client are compiled in.

Peer context, for scale only: a single-purpose Rust search tool
(ripgrep 16.0.0) installs at about 4.2 MB, while a full Rust shell
(nushell) installs between about 17 MB and 36 MB depending on
build features. A shell with bundled coreutils at 25.18 MiB is
inside the shell peer range and far above single-purpose tools;
that gap is the cost of the bundled command set, not overhead
that trimming alone removes.

Known limitation found while measuring: the Linux CI artifact
requires `GLIBC_2.43` (built on `ubuntu-latest`) and does not run
on glibc 2.39 systems. Peak-RSS measurement of the smoke command
therefore happens in CI, not on older developer machines.

## Approved budget (owner decision, 20 December 2026)

| Tier | Linux binary | Meaning |
| --- | ---: | --- |
| CI ceiling, Linux binary | 28 MiB (29,360,128 bytes) | Measured size plus about 11% headroom; growth past this fails CI until the owner accepts it. |
| Target, Linux binary | 24 MiB | Below today's size; needs a deliberate reduction slice, for example revisiting `opt-level = "s"` (previously measured at 18,962,432 bytes, with no reproducible startup win) or pruning bundled commands. |
| Gzip ceiling | 12 MiB (12,582,912 bytes) | Download-size guard, about 12% above the measured gzip size. |
| Smoke peak RSS ceiling | 64 MiB (65,536 KiB) | Wide regression ceiling for `lajush run true`: first CI measurement median 17,448 KiB (runs 17,352 / 17,508 / 17,448 KiB, Linux `ru_maxrss`), so the ceiling is about 3.7x the median. |

All tiers above are approved as of 20 December 2026. The target is
a reduction goal, not a CI gate; the three ceilings are enforced in
CI. Raising a ceiling in the same change that breaches it requires
a new owner decision stated in the pull request.

## CI gate

The Linux job in `.github/workflows/ci.yml` runs, after the release
build and before the artifact upload:

```sh
python3 tools/test_check_binary_budget.py
python3 tools/check_binary_budget.py target/release/lajush \
  --max-bytes 29360128 --max-gzip-bytes 12582912 \
  --max-rss-kib 65536 -- {bin} run true
```

Size and gzip checks are deterministic. The RSS check uses the
median of three runs against a wide ceiling, so runner noise does
not flake the gate; it catches order-of-magnitude regressions,
not small drift. The script prints a JSON report with every
measured value, so each run also records the current numbers.
