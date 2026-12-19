# Security model

Status: current for v0.0.10, except the unreleased installer, updater and oracle workflow redirect pins, the published-asset limits and the unreleased secret redaction noted under Controls
Owner role: Documentation
Review date: 19 December 2026

## Trust boundary

lajush executes shell commands requested by a local user or agent client. It is not a sandbox and does not make an untrusted command safe. Commands inherit the authority of the process and user account that start lajush.

## Controls

- Release downloads are verified against `SHA256SUMS` before installation or update activation. The built-in updater fetches the release list, `SHA256SUMS` and program over HTTPS only: curl is pinned with `--proto "=https" --proto-redir "=https"`, so neither the initial request nor a redirect can fall back to `file://` or another weaker protocol. Limit: this pin is unreleased and absent from the published v0.0.10 program until a later release.
- The documented installer one-liners are pinned to a published release and verify the installer script against that release's `SHA256SUMS` before execution, failing closed on a missing, duplicated or mismatching entry. In this repository, Linux bootstrap downloads allow HTTPS or `file://` initially but pin curl redirects to HTTPS only (`--proto-redir "=https"`), so an HTTPS bootstrap cannot redirect to `file://` or another weaker protocol, and `install.sh` pins each download and its redirects to its initial scheme. Linux and Windows HTTPS installer and bootstrap downloads bound connection and stall time and resume while progress continues (`--continue-at -`, six stagnant attempts, 100 attempts and 30 minutes at most, each attempt capped at the time left), matching the built-in updater bound; the completed file is still checksum-verified before use. Limit: the published v0.0.10 `install.sh` asset predates this pin and lacks it until a later release, so downloads made by that published script remain unpinned. `SHA256SUMS` is unsigned and same-origin, so this does not prove the release itself; see `docs/releases.md`.
- The manually dispatched oracle workflow downloads pinned GNU tarballs over HTTPS only: curl is pinned with `--proto "=https" --proto-redir "=https"`, so neither the initial request nor a redirect can fall back to `file://` or another weaker protocol, and each tarball is still verified against its pinned SHA256 before extraction.
- MCP HTTP binds only to loopback, refuses non-loopback origins and requires a bearer token.
- Shared-core pipes are restricted to the local user context.
- Output limits reduce context exposure. Unreleased: secret-shaped output is also redacted by default before it is returned, summarised or kept in a complete-output file, and a secret split across output chunks is still caught. The shapes covered are provider token prefixes (for example GitHub, GitLab, AWS, Slack and Stripe), private-key blocks, `Authorization` bearer, basic and token values, passwords in URL userinfo, and secret-named assignments such as `API_KEY=` or a JSON `password` field with a credential-shaped value. The replacement is the fixed marker `[redacted]`. `LAJUSH_REDACT_SECRETS=off` restores exact output for a caller that deliberately needs the bytes, and `lajush run --cap 0` remains an explicit uncut, unredacted stream. Limit: this is a safety net for accidental exposure into an agent context, not a guarantee. Generic passwords, encoded or obfuscated secrets, secrets split by spaces or escape sequences in the raw CLI stream, and shapes outside the covered set can still pass, and a value that merely looks like a covered shape is redacted even when it is an example. Commands must still avoid printing secrets.
- Client hooks can direct shell work through lajush; hook configuration must be reviewed before trust is granted.

## Operational guidance

- Review installer scripts before execution when provenance matters.
- Pin a release and verify checksums for controlled environments.
- Keep bearer tokens out of repositories, command lines and logs.
- Treat retained complete-output files as potentially sensitive. With redaction on they hold the redacted stream; with `LAJUSH_REDACT_SECRETS=off` they hold the exact output.
- For Windows `lajush run`, use `LAJUSH_FORCE_WORKER=1` where crash isolation is more important than cold latency. MCP execution has no worker option.
- Report vulnerabilities through the process in `SECURITY.md`.
