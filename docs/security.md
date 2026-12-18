# Security model

Status: current for v0.0.10, except the unreleased installer, updater and oracle workflow redirect pins, the unreleased attestation enforcement, and the published-asset limits noted under Controls
Owner role: Documentation
Review date: 17 December 2026

## Trust boundary

lajush executes shell commands requested by a local user or agent client. It is not a sandbox and does not make an untrusted command safe. Commands inherit the authority of the process and user account that start lajush.

## Controls

- Release downloads are verified against `SHA256SUMS` and their GitHub build-provenance attestation before installation or update activation. The bootstrap one-liners verify the installer script's attestation before running it, the installer scripts verify the program's attestation before running it even for `--version`, and the built-in updater verifies a downloaded update's attestation before staging it and verifies an already-staged update again before applying it (an already-staged copy is never trusted on its checksum alone), each check with `gh attestation verify` pinned to this repository, its release workflow and the SLSA provenance predicate type, bounded at 120 seconds, and each failing closed: without the GitHub CLI (`gh`), on any verification failure, or on timeout, nothing is run, installed, staged or applied and an existing install is untouched. Limit: this enforcement is unreleased, the published v0.0.10 assets predate attestation and have none, and the documented one-liners fail closed against the pinned v0.0.10 until the pin is bumped to the first attested release after it is published. The built-in updater fetches the release list, `SHA256SUMS` and program over HTTPS only: curl is pinned with `--proto "=https" --proto-redir "=https"`, so neither the initial request nor a redirect can fall back to `file://` or another weaker protocol. Limit: this pin is unreleased and absent from the published v0.0.10 program until a later release.
- The documented installer one-liners are pinned to a published release and verify the installer script against that release's `SHA256SUMS` before execution, failing closed on a missing, duplicated or mismatching entry. In this repository, Linux bootstrap downloads allow HTTPS or `file://` initially but pin curl redirects to HTTPS only (`--proto-redir "=https"`), so an HTTPS bootstrap cannot redirect to `file://` or another weaker protocol, and `install.sh` pins each download and its redirects to its initial scheme. Linux and Windows HTTPS installer and bootstrap downloads bound connection and stall time and resume while progress continues (`--continue-at -`, six stagnant attempts, 100 attempts and 30 minutes at most, each attempt capped at the time left), matching the built-in updater bound; the completed file is still checksum- and attestation-verified before use. Limit: the published v0.0.10 `install.sh` asset predates this pin and lacks it until a later release, so downloads made by that published script remain unpinned. `SHA256SUMS` is unsigned and same-origin and alone does not prove the release itself; the attestation is the origin proof; see `docs/releases.md`.
- The manually dispatched oracle workflow downloads pinned GNU tarballs over HTTPS only: curl is pinned with `--proto "=https" --proto-redir "=https"`, so neither the initial request nor a redirect can fall back to `file://` or another weaker protocol, and each tarball is still verified against its pinned SHA256 before extraction.
- MCP HTTP binds only to loopback, refuses non-loopback origins and requires a bearer token.
- Shared-core pipes are restricted to the local user context.
- Output limits reduce context exposure but do not redact secrets printed by commands.
- Client hooks can direct shell work through lajush; hook configuration must be reviewed before trust is granted.

## Operational guidance

- Review installer scripts before execution when provenance matters.
- Pin a release and verify checksums and build-provenance attestations for controlled environments; keep the GitHub CLI installed, signed in and current, since installation and updates fail closed without it.
- Keep bearer tokens out of repositories, command lines and logs.
- Treat retained complete-output files as potentially sensitive.
- For Windows `lajush run`, use `LAJUSH_FORCE_WORKER=1` where crash isolation is more important than cold latency. MCP execution has no worker option.
- Report vulnerabilities through the process in `SECURITY.md`.
