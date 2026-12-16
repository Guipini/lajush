# Troubleshooting

Status: current for v0.0.10
Owner role: Documentation
Review date: 16 December 2026

| Symptom | Check | Action |
|---|---|---|
| Installer refuses on macOS | Operating system | Use Windows x64 or Linux x86_64; macOS is unsupported. |
| Checksum mismatch | Release tag, asset name and `SHA256SUMS` | Stop installation, download from the official release again and verify before retrying. |
| Client does not see lajush | Client restart state and dry-run output | Run client installation dry run, review changes, apply configuration and restart the client. |
| MCP session ends during a command | Hard crash, abort or self-kill in the in-core shell | Restart the session; use worker execution for `lajush run` where isolation is required. |
| CPU remains busy after timeout | Busy-loop shell task that does not yield | End the core process if necessary and record the command pattern as a defect report. |
| Background process remains | Process tree, daemonization and containment boundary | Record the process ancestry and platform; descendants that escape the parent chain are a known limitation. |
| Output appears incomplete | Output cap and named complete-output file | Read the named file or increase the cap for the call. |
| Update does not apply | Release lane, update setting and version probe | Check `lajush --version`, update configuration and rollback state. |
| HTTP MCP request is refused | Loopback address, origin, bearer token and session header | Correct the client configuration without exposing the token in logs. |
