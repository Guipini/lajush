# Code comment, `@param` and documentation standard

Status: current
Owner role: Engineering with Review
Review date: 16 December 2026

This standard applies to all new and changed code, including production
code, tests, scripts and executable examples. A violation is a blocking
review finding and the gate stays HOLD or NO-GO until it is fixed.

## Rules

1. Every comment block is at most **two physical lines**. A block is a run
   of line comments, a block comment, a doc comment or a docstring forming
   one documentation unit.
2. **Summary comments with `//` are prohibited.** Function, module,
   algorithm and logic summaries belong in project documentation, an issue,
   an ADR or the changelog, not in a `//` comment. Explanatory logic
   comments are likewise prohibited; code must be clear through names,
   structure, types and tests.
3. Every callable with named parameters must carry `@param` for **every
   parameter**, in the same doc comment, and the whole doc comment is at
   most two lines. Implicit receivers (`self`, `&self`, `&mut self`, `cls`,
   `this`) need no `@param`; variadic parameters need one `@param` for the
   whole variadic; destructured parameters need `@param` for the root name
   when present and for each binding that forms the callable contract;
   unused parameters still need `@param`. An `@param` naming a parameter
   that does not exist is blocking.
4. An independent reviewer checks this standard on every pull request, and
   the single operations coordinator is the final gate. Green CI without
   this review is not gate approval.
5. Documentation is mandatory in the same change: README, reference,
   how-to, explanation, runbook, ADR, API/CLI/MCP/configuration docs,
   changelog or release notes, as applicable. A written no-documentation-
   impact justification approved by the independent reviewer is the only
   alternative, and it is never accepted for observable behaviour, API,
   CLI, MCP, configuration, security, performance, limitation, installer,
   update or uninstall changes. Doc comments and `@param` do not replace
   project documentation.

Example (Rust):

```rust
/// @param input — source text; @param limit — maximum results.
/// @returns the input limited to `limit` results.
```

Go and shell use their own comment markers:

```go
// @param input - source text. @param limit - maximum results.
```

```sh
# @param $1 - source text. @param $@ - all values.
```

Python module, class and callable docstrings have the same two-line limit.
Non-docstring string literals, shell heredoc content and raw-string content
are not comments and are not assessed as comments or callables. Unnamed Go
parameters need no `@param`; grouped parameters such as `a, b int` need
`@param` for both `a` and `b`. Interface methods, function types and stored
function literals are callables under this standard.

## Directives that are not summaries

Narrow exceptions, still at most two lines, reviewed individually: SPDX and
required licence notices; `SAFETY:` invariants at `unsafe` sites; compiler
or linter directives such as `//go:`, `//nolint`,
`// eslint-disable-next-line`, `// @ts-expect-error`, `# noqa` and
`# shellcheck`; generated-file markers. Directives must not hide a summary. Every licence
line is assessed on its own: a valid SPDX or copyright line does not excuse
a following summary line in the same line-comment or block-comment unit.
A shebang is not a comment block. TODO or FIXME comments need an issue
reference.

## Enforcement

The `Code comment gate` workflow runs
[`scripts/check_code_comments.py`](../scripts/check_code_comments.py) on the
pull-request diff against the base branch, plus its unit tests in
[`tests/test_check_code_comments.py`](../tests/test_check_code_comments.py).
Diff mode blocks new or touched violations without making untouched legacy
comments fail unrelated changes; full-audit mode
(`python3 scripts/check_code_comments.py <paths>`) measures legacy debt,
which must be reported honestly and fixed through small separate changes.
Generated, vendored and external-fixture files may be excluded only through
an explicit scope list; company-written production code is never excluded.

Exceptions require a recorded technical reason, risk, file or symbol scope,
expiry date, compensating control, independent reviewer and final-gate
approval. An exception expires on its stated date.

## Reviewer checklist

- No new or changed comment block exceeds two lines.
- No summary or explanatory logic comment uses `//`.
- Every parameter has an exact `@param`.
- Every directive exception is genuinely required.
- Documentation and changelog are updated, or the pull-request body carries
  a `Doc-Impact-Approved: <reason>` line and an independent reviewer has
  recorded an approved review; the workflow passes that justification to the
  checker only when both are present.
- The automated checker passes on the exact pull-request head diff.
- Sibling code, tests and related documentation were checked.

Enforcement covers Go receivers, function types and literals, shell subshell and nested functions, Python lambdas and split documentation, strict licence/directive forms, and `.bash`, `.zsh`, `.pyi`, `.mjs`, `.cjs`, `.mts` and `.cts` sources. Parameter documentation must carry a description and live in one documentation unit of at most two lines.

A doc comment belongs to the declaration directly below it. Attributes may stand between the two; an attribute on an earlier item has no effect.

In Rust, an inline iterator or argument closure, including one formatted
across lines, a turbofish argument, an `if`/`if let`/`match`/`unsafe`
argument expression or an immediately invoked closure, is not a stored
callable and does not require `@param`. A closure in a binding, assignment,
field, tuple, array, `vec!`,
`Some`/`Ok`/`Err`, `Box`/`Rc`/`Arc`/`Cell`/`RefCell`/`Mutex`/`RwLock`/`Pin`
construction, collection or channel
insert/push/or-insert/set/send/try-send/store/swap/replace,
`once`/`repeat`, `then_some`/`unwrap_or`, match arm, `break`, return,
tail/block or factory-return position is stored and does, including when
its parameters carry array, lifetime, trait-object, function-pointer,
never or binding-pattern types. Place its
`@param` doc comment above the enclosing statement or container, or as a
same-line block comment immediately before the closure; the checker
recognises both placements, including one doc comment covering sibling
closures or function-pointer fields in the same field container. A doc
comment above a `mod`, `impl`, `trait`, `extern` or macro item does not
cover a callable inside that item; the inner callable carries its own. An unnamed
function-pointer parameter such as `type F = fn(u8) -> u8;` has no
parameter name to document, while a named parameter such as
`fn(value: u8)` does. When a changed Rust file declares included modules,
the target subtree whose own or ancestor `mod`, `include!`, `#[path]` or
controlling attribute declaration changed is rescanned, including
declarations split across lines and every `cfg_attr` path; sibling targets
do not fail an unrelated change, while `cfg_attr` alternatives of one
declaration rescan together. Declaration detection is line-granular,
so two declarations on one changed line both rescan.

rustc warns about a doc comment above a statement and asks for a plain one,
so directly above `let name = |…|` (also with `move`, a type, or inside
`Box::new`, `Rc::new` or `Arc::new`) the `@param` line is written with `//`.
A plain comment anywhere else, or one that says anything else, is a finding.

## Repository enforcement settings

The workflow alone is advisory until a repository ruleset protects `dev`.
Required settings: active ruleset for exactly `refs/heads/dev`, empty
bypass list, block deletions and force pushes, require a pull request, and
require the `code-comments` status check from GitHub Actions with branches
up to date before merging. Gate-policy paths are listed in
`.github/CODEOWNERS`; requiring code-owner approval also requires a second
reviewer identity, because a pull-request author cannot approve the same pull
request. Until the ruleset readback proves those settings, the gate must not
be described as server-side enforced.

Unknown text suffixes fail closed as source, and the trailing suffix decides
the language, so a stem such as `go.rs` or `rs.go` cannot spoof another
language; an earlier source component still fails closed for double suffixes
such as `x.rs.md`. Certificates (`.crt`, `.cer`, `.der`, `.pem`) hold no code,
and an SQL table is no function. Renaming or copying a source file from a non-excluded path
into an excluded root is full-scanned, so an excluded destination cannot hide
company-written code. Only explicit fixture,
generated, vendored and build-output roots in the workflow are excluded;
nested directories named `vendor`, `build`, `dist` or `target` are scanned.
Documentation credit requires an added line in a qualified README, changelog,
contributing, security, support or `docs/` document; fixture, vendor,
generated and source-like double-suffix files do not qualify.
