# Security model

Status: current for v0.0.10
Owner role: Documentation
Review date: 16 December 2026

## Trust boundary

lajush executes shell commands requested by a local user or agent client. It is not a sandbox and does not make an untrusted command safe. Commands inherit the authority of the process and user account that start lajush.

## Controls

- Release downloads are verified against `SHA256SUMS` before installation or update activation.
- MCP HTTP binds only to loopback, refuses non-loopback origins and requires a bearer token.
- Shared-core pipes are restricted to the local user context.
- Output limits reduce context exposure but do not redact secrets printed by commands.
- Client hooks can direct shell work through lajush; hook configuration must be reviewed before trust is granted.

## Operational guidance

- Review installer scripts before execution when provenance matters.
- Pin a release and verify checksums for controlled environments.
- Keep bearer tokens out of repositories, command lines and logs.
- Treat retained complete-output files as potentially sensitive.
- For Windows `lajush run`, use `LAJUSH_FORCE_WORKER=1` where crash isolation is more important than cold latency. MCP execution has no worker option.
- Report vulnerabilities through the process in `SECURITY.md`.
