# Troubleshooting

Status: current for v0.0.10, except the unreleased installer and download behaviour noted below
Owner role: Documentation
Review date: 18 December 2026

| Symptom | Check | Action |
|---|---|---|
| Installer refuses on macOS | Operating system | Use Windows x64/arm64 or Linux x86_64/aarch64; macOS is unsupported and outside the product scope. |
| Installer refuses the architecture | Native architecture (`uname -m`, `PROCESSOR_ARCHITECTURE`) | Only Windows x64/arm64 and Linux x86_64/aarch64 have release assets; the installer never substitutes another architecture's program. The pinned v0.0.10 one-liners are x64/x86_64 only, so arm64/aarch64 waits for the pin to move to a release with those assets. |
| Linux program will not start, `GLIBC_2.35` not found | `ldd --version` | The Linux programs need glibc 2.35 or newer on both x86_64 and aarch64; use a newer distribution or build from source. |
| `LAJUSH_VERSION` is refused | Value is not a full release tag (`vX.Y.Z`, `vX.Y.Z-alpha.N` or `vX.Y.Z-beta.N`); unreleased refusal, absent from the published v0.0.10 installer assets | Set `LAJUSH_VERSION` to a published release tag, or unset it to use the pinned release. |
| Download stalls or restarts | Connection and stall bounds: 30 seconds to connect, a 102400 byte-per-second floor over 10 seconds, resume while progress continues, six stagnant attempts, 100 attempts and 30 minutes overall (unreleased; published v0.0.10 assets predate the bound) | Check the connection and retry; a resumed download continues from the bytes already received, and the completed file is still checksum-verified before use. |
| Checksum mismatch | Release tag, asset name and `SHA256SUMS` | Stop installation, download from the official release again and verify before retrying. |
| Client does not see lajush | Client restart state and dry-run output | Run client installation dry run, review changes, apply configuration and restart the client. |
| MCP session ends during a command | Hard crash or abort of the in-core shell, or a program that sent a signal to `$$` or `$PPID`; in v0.0.10 also a script's `kill 0` | Restart the session; use worker execution for `lajush run` where isolation is required. |
| CPU remains busy after timeout | The version: in v0.0.10 any busy command that runs inside lajush goes on; a later one stops | End the core process if necessary; report the command if the version is later. |
| Background process remains | Whether it detached itself (`setsid`, a daemon) and the server still runs; whether the server was killed with `KILL`; in v0.0.10 also any program whose parent had ended | End the server, which ends what its commands started, or the program itself; report the process ancestry and platform if it outlives a server that ended. |
| Output appears incomplete | Output cap and named complete-output file | Read the named file or increase the cap for the call. |
| Update does not apply | Release lane, update setting and version probe | Check `lajush --version`, update configuration and rollback state. |
| HTTP MCP request is refused | Loopback address, origin, bearer token and session header | Correct the client configuration without exposing the token in logs. |
