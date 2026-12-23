# Documentation

Status: current for v0.0.10
Owner role: Documentation
Review date: 22 December 2026

## Start here

- Installation, update and uninstall: see the project README and [Releases and updates](releases.md).
- Command-line reference: [CLI](cli.md).
- Model Context Protocol reference: [MCP](mcp.md).
- Agent client setup: [Agent clients](clients.md).
- Built-in commands and compatibility gaps: [Commands](commands.md).
- Archives, `patch`, file modes and small commands: [File tools](file-tools.md).
- The shell itself, how it is held against bash and what differs: [The shell engine](engine.md).
- Standing in for Git Bash: [As `bash.exe`](bash-exe.md).
- Configuration: [Configuration](configuration.md).
- Architecture: [Architecture](architecture.md).
- Security model: [Security](security.md).
- Binary size and memory budget: [Binary budget](binary-budget.md).
- Benchmark method and results: current v0.0.10 figures are in the project README and release notes; [Benchmark](benchmark.md) is the historical v0.0.1 record and [fastsh comparison](fastsh-comparison.md) is the historical v0.0.8 record.
- Known limitations: project README, [Releases and updates](releases.md) and release notes.
- Troubleshooting: [Troubleshooting](troubleshooting.md).
- Release history: [Changelog](../CHANGELOG.md), [v0.0.10 release notes](../release-notes/v0.0.10.md) and [v0.0.9 release notes](../release-notes/v0.0.9.md).
- Build from source: Rust 1.99.0, a C compiler and `cargo build --release`, as recorded in the project README.
- Licence: [MIT](../LICENSE). The shell engine is brush, under [its MIT licence](../vendor/brush/LICENSE). The built-in `jq` holds jq's own definitions of some functions, under [jq's licence](licenses/jq.txt); `rg` and `fd` follow ripgrep and fd, and hold their words and rules, under [ripgrep's](licenses/ripgrep.txt) and [fd's](licenses/fd.txt); [PCRE2](licenses/pcre2.txt) runs `rg -P` and `grep -P`.
- Contribution process: [Contributing](../CONTRIBUTING.md); [contributors](../CONTRIBUTORS.md).
- Code comments, `@param` and documentation: [Code comment standard](code-comment-standard.md).
- Vulnerability reporting: [Security policy](../SECURITY.md).
