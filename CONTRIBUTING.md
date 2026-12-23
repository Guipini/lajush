# Contributing

Status: current
Owner role: Documentation
Review date: 23 December 2026

## Contribution process

1. Open or reference an issue describing the problem, expected behaviour, platform and evidence.
2. Keep each pull request focused on one change.
3. Add or update tests for behaviour changes and regression tests for defects.
4. Update user documentation, changelog and release notes in the same pull request when behaviour, configuration, limitations or installation changes.
5. Ensure continuous integration passes on the exact pull-request head, including sibling jobs and supported operating systems.
6. Address review findings and record unresolved limitations honestly.
7. Answer the issue: say what was found, and which pull request fixes it. Whoever reported an issue that proved right, or had a pull request merged, is added to [CONTRIBUTORS.md](CONTRIBUTORS.md) in that pull request, with the picture of the account (`https://avatars.githubusercontent.com/u/<number>`, the number is the `id` at `https://api.github.com/users/<account>`) and the new count in the badge of the README.

## Documentation standard

Documentation must be professional, factual and free of personal names and casual pronouns; [CONTRIBUTORS.md](CONTRIBUTORS.md) names GitHub accounts. Benchmark claims require method, versions, sample count, lane definitions, raw-result location and limitations. A limitation must not be removed until a merged fix and verification evidence exist.

## Code comments, `@param` and documentation

New or changed comment blocks are at most two physical lines. Summary or
explanatory logic comments using `//` are prohibited; summaries belong in
the documentation. Every named parameter must have an exact `@param` in a
doc comment of at most two lines. An independent reviewer checks compliance
and the single operations coordinator is the final gate. Documentation and,
where applicable, the changelog are updated in the same pull request, or a
no-documentation-impact justification is recorded as a
`Doc-Impact-Approved: <reason>` line in the pull-request body and approved
by an independent reviewer; the workflow honours it only with that approved
review. The full standard is
[docs/code-comment-standard.md](docs/code-comment-standard.md), checked on
the pull-request diff by the `Code comment gate` workflow, which is
advisory at server level until a repository ruleset requires it
(`scripts/check_code_comments.py`).

## Security reports

Do not publish vulnerability details in a public issue before coordinated disclosure. Follow `SECURITY.md`.

## Build and test

The supported toolchain is Rust 1.99.0. Build with `cargo build --release`. A C compiler is needed too, for PCRE2 (`rg -P` and `grep -P`): on Windows the one in the Visual Studio Build Tools, which Rust's linker comes from. `.cargo/config.toml` has PCRE2 built from the source its crate carries, for a system's `libpcre2` may be older and would have to be there to run lajush; the `oracle` workflow builds ripgrep and GNU grep with the same.
Run the test suite with `cargo test --workspace --locked` and formatting checks
with `cargo fmt --check` before opening a pull request. Platform-specific
behaviour must be verified in continuous integration on the supported
operating systems; a local pass on one platform does not prove the other.

What the GNU tools, jq, ripgrep and fd answer is recorded in `tests/oracle/`: a
question per line in `TOOL.probes`, the answers in `TOOL.json`. The `oracle`
workflow, started by hand on the branch, builds the tools and records; copy only
the files whose answers changed, and never edit one. A question that starts
programs at the same time must make them wait for each other, by a file as the
ones about `xargs -P` do, never for a time: on a slow machine the order changes.
