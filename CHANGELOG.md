# Changelog

All notable changes to lajush are recorded here. Release notes in
`release-notes/` carry the full evidence and limitations for each
published version.

## Unreleased

### Added

- `CONTRIBUTORS.md`, linked from the README, lists everyone whose pull
  request was merged or whose issue proved right. The README shows their
  pictures and their number in a badge.
- `lajush install` sets up eleven more clients, 22 in all: Gemini CLI
  (`gemini`), Qwen Code (`qwen`), GitHub Copilot CLI (`copilot-cli`),
  Droid (`droid`), Kiro (`kiro`), Qoder (`qoder`), Kilo Code (`kilo`),
  Kimi Code (`kimi`), Cline CLI (`cline`), Amp (`amp`) and Zed (`zed`).
  Each gets the server and the rule in the files its own documentation
  names, and the first six a hook that denies their own shell tool.
  Gemini CLI, Qwen Code and Copilot CLI were run from the files install
  wrote: none ran its own shell, and each ran `run`.
  `docs/clients.md` lists every file.
- The shell tool of `gemini` and `qwen` is also taken out of the tool
  list, as it already was for claude-code: by a rule in
  `~/.gemini/policies/lajush.toml`, and by `tools.disabled`. In Qwen Code each model
  request is 5 KB smaller for it (40,663 to 35,521 bytes).
- `/dev/zero`, `/dev/random` and `/dev/urandom` work on Windows for the
  commands that run inside lajush, such as `head -c 32 /dev/urandom | xxd -p`.
- The built-in `jq` and `yq` run on lajush's own jq, written for it, in
  place of the jaq crates. It answers as jq 1.7.1 does, to the byte, with
  the same messages and exit statuses: every CI run replays 557 answers
  recorded from the official build of 1.7.1, and where jq 1.8 mended
  1.7.1, lajush follows 1.8.1. `docs/commands.md` names those places and
  the known gaps. New with it:
  - all functions of both versions;
  - modules: `import`, `include`, `-L`, `~/.jq` and `modulemeta`;
  - `--stream`, and `--stream-errors` with and without `--seq`;
  - input is read as the filter asks for it and output leaves as it is
    made, so `yes 1 | jq . | head -n 2` ends, and a large file is not held
    in memory (142 MB of JSON lines: 12 MiB, it was 3.1 GiB);
  - about twice as fast as native jq 1.8.1 on files of a few megabytes, and
    0.3 ms for a small call through the MCP server, where it took 1.4 ms;
    `docs/benchmark.md` has the method, and `tools/bench_jq.py` repeats it;
  - `-e`, `halt` and `halt_error` give jq's exit statuses, an output that
    cannot be written is an error with status 2, and a reader that leaves
    ends jq quietly;
  - JSON or a filter that nests very deep is jq's error, or works; it
    ended the whole shell process before;
  - `yq` reads merge keys (`<<`), tags and YAML 1.2 numbers, gives the
    documents before a broken one, and refuses aliases that blow up.
- The built-in `jq --seq --stream-errors` reads its input as stream values
  (`[path, leaf]`, `[path]` and `[error, path]`), with a parse error as an
  input of the filter instead of an `ignoring parse error` warning, and
  jq's texts, places and paths for damaged input.
- The built-in `rg --colors` names what is wrong with a spec (output
  type, spec type, style, colour name, ansi256 number or RGB triple)
  as ripgrep does, instead of one format message for all of them. The
  GNU differential test in CI now uses ripgrep 14.1.0, so its `rg` cases
  are compared there and no longer skipped. Unreleased and absent from
  v0.0.10.

- The built-in `jq --seq` now follows jq inside strings: a lone low
  surrogate escape and a byte sequence that is not UTF-8 are read as
  U+FFFD, with jq's replacement boundaries (one replacement for a
  complete but invalid sequence, and a sequence cut short by the end
  of the string replaced whole). Previously both were kept as read.
  The GNU differential test compares these cases against native
  `jq`. Unreleased and absent from v0.0.10.

- The built-in `jq` (and `yq`) now follows jq for
  `-C`/`--color-output` and `-M`/`--monochrome-output`: JSON output
  is coloured byte for byte as current native jq colours it
  (the placement jq 1.7 used differs), including
  compact, pretty, tab and indent layouts, sorted keys, ASCII
  output, raw and join output (a raw string is not coloured),
  `--seq` prefixes, slurp and raw input, and NaN printed as a
  doubly wrapped `null`. `-M` wins over `-C` in either order.
  Without either option, output is coloured only when standard
  output is a terminal and `NO_COLOR` is unset or empty, as in jq;
  `TERM` does not change this. `JQ_COLORS` sets the eight styles
  (null, false, true, number, string, array, object, key) with
  jq's parsing: fields past the eighth are ignored, a field is digits
  and semicolons, with no field length limit as in current jq,
  and an invalid value
  prints `Failed to set $JQ_COLORS` and the default styles are
  used. `debug` now prints its compact `["DEBUG:", value]` line to
  standard error, coloured when colour is on and following `-S`
  and `-a`, and the `stderr` filter prints its input uncoloured,
  as in jq; `halt_error` and runtime errors stay uncoloured.
  `yq` colours its JSON output the same way and leaves YAML output
  uncoloured. `debug` and `stderr` write to standard error as the
  filter evaluates them, as in jq, so a generator that yields no
  output streams its side effects instead of holding them in memory
  until the next output, error or end of input. Secret redaction
  now reads through colour sequences
  in command output, so a coloured secret-named value is redacted
  in the reply, the summary and the kept file, with the colour
  sequences around it kept and the output cap counting the bytes
  actually returned; one colour sequence is kept only while its
  `JQ_COLORS` field is at most 131,070 digits and semicolons, so a
  longer field loses its colour sequence in redacted output, and
  other escape sequences are left out of
  redacted output, as the cleaned output path already left them
  out, and `lajush run --cap 0` remains an explicit uncut,
  unredacted stream. Previously `-C` and `-M` were accepted and
  changed nothing, and `debug` and `stderr` printed nothing. The GNU
  differential test compares these cases, including `JQ_COLORS` and `NO_COLOR` environments,
  against native `jq` and checks `yq` colour output exactly.

- The built-in `jq` (and `yq`) now follows jq for `--seq`
  (application/json-seq): each JSON output is preceded by a record
  separator, except a raw string output, input before the first
  record separator is abandoned, and a parse error in the input is
  reported as `ignoring parse error: ...` and parsing recovers from
  it, with status 0 unless `-e` or a file error says otherwise.
  With `-R` the input lines are read as before and only the output
  is prefixed; `yq` reads YAML as before and prefixes its JSON
  output (YAML output and a raw string are not prefixed). A filter
  runtime error is reported and the remaining inputs still run, as
  in jq, `halt` stops at once, `halt_error` prints its input to
  standard error as jq does (a string as it is, null not at all,
  any other value as compact JSON, so NaN prints as `null` and
  Infinity clamped) and stops with the given
  status, and a `--seq` parse error is printed in input order
  around them. Previously `--seq` was accepted and
  changed nothing, and `halt_error` printed nothing. The GNU differential test compares
  these cases against native `jq`, checks `yq --seq` output exactly,
  and compares 250,000 `--seq` parse errors and 1,000,000 `--seq`
  values across 1,000 files by checksum.

- The built-in `jq` (and `yq`) now follows jq for `--rawfile` and
  `--slurpfile`: `$NAME` is the file's string contents, or an array
  of the JSON values in the file, and both appear in `$ARGS.named`
  alongside `--arg`/`--argjson`. Files are read in argument order,
  a repeated name keeps its first value and its later file is not
  read, `-` is a literal file name rather than standard input, and
  an unreadable file or invalid JSON in a `--slurpfile` is jq's
  `Bad JSON in ...` error with status 2. Previously both options
  were unknown. The GNU differential test compares these cases
  against native `jq`.

- Secret-shaped command output is redacted by default before it is
  returned, summarised, kept in a complete-output file or echoed in a
  `run_batch` command header, including a secret split across output
  chunks. Covered shapes are the provider token prefixes listed in
  `docs/security.md` (including generic `sk-`, `hf_`, `npm_` and
  `ya29.`), private-key blocks including lower-case markers,
  `Authorization` bearer, basic, token and `ApiKey` values, a Digest
  `response` parameter and bare bearer/basic credential shapes,
  passwords in URL userinfo including protocol-relative URLs, and
  secret-named assignments (including backslash-escaped quoted
  keys and values), XML element text and `--flag` values
  including camelCase keys such as `accessToken`, `clientSecret` and
  `passwordValue`, explicit password values including crypt-style
  hashes, and `=>` and `:=` separators; the replacement is the fixed
  marker `[redacted]`. Value scanning is bounded to a short prefix, a
  decided long value is swallowed whole and URL authority scanning is
  amortized across repeated triggers, so repeated assignment and URL
  patterns stay linear. Ordinary output such as counters, hashes,
  short values, type annotations, prose and spaced-separator code
  references is unchanged; a trailing key-like word of at most 128
  bytes, with a single backslash after it, may be held until the
  next chunk or the end of the stream, because a later chunk could
  complete it into a prefixed or
  namespaced secret-named key, and is then released unchanged if it
  does not.
  `LAJUSH_REDACT_SECRETS=off` restores exact output, and
  `lajush run --cap 0` remains an explicit uncut, unredacted stream.
  This is a safety net against accidental exposure into an agent
  context, not a guarantee: generic, encoded or otherwise uncovered
  secret shapes can still pass, as `docs/security.md` states exactly.

- A worker started for one call (`lajush run`) now spends its template
  shell on that call instead of cloning it first, and makes no copy
  for a next call that never comes. The session states the
  expectation explicitly either way, so an inherited value cannot
  decide it, and the worker removes the variable before any command
  can see it. The expectation is a hint only: a further request
  rebuilds the template and is served in a fresh shell as usual, so
  containment, isolation between requests and the warm worker paths
  are unchanged. Cold-path change only; no parity claim beyond the
  measured CI lanes.

- The built-in `jq` (and `yq`) now follows jq for `--args` and
  `--jsonargs`: the remaining non-option arguments are positional
  string or JSON values instead of files (options after them are
  still options, and `--` still ends option parsing), invalid JSON
  for `--jsonargs` is the same usage error jq gives, and `$ARGS` is
  always defined as `{positional, named}`, with `named` holding the
  `--arg`/`--argjson` values (first value wins for a repeated name,
  for `$name` and `named` alike). Only `-` followed by a letter or
  `-` starts an option, as in jq, so `-1` is a filter, file or
  positional value instead of an unknown option. Previously both
  options were unknown and `$ARGS` was not defined. The GNU differential test compares
  these cases against native `jq`.

- The built-in `jq` now reads JSON numbers as jq 1.7 reads them, in
  the input, `--argjson` and `--jsonargs` alike: `-.5`, `.5`, `01`,
  `+1`, `1.`, `NaN` and `Infinity` are numbers (nested too), a number
  keeps jq's written form (`-1e3` reads back `-1E+3`, where it was
  written back as read before), and hex or a bare `1e` is still an
  error. Previously the strict JSON reader rejected every loose form
  with a usage or parse error. Filter literals follow jq too (`.5`
  and `1.` are numbers, `+1` and `NaN` are still errors). Numbers or literals
  written together with no separator (`[1+.5]`, `1NaN`) are errors,
  as in jq. The GNU differential
  test compares these cases against native `jq`.

- On Linux, a clean `lajush run` now proves its worker alone from the
  bounded children tree instead of scanning every process in `/proc`:
  the one-shot CLI marks itself a child subreaper before the worker
  starts, so orphaned and daemonized leftovers reparent to it and are
  named, ended and confirmed gone by the release proof, with a
  further sweep for children reparented by those deaths. Doubt after
  the guard is armed — the pass cap reached under fork/exit churn, an
  unreadable stat or task list, or a leftover not confirmed gone —
  fails closed as not-alone instead of falling back to a session scan
  orphaned leftovers have left; the scan is used only when the guard
  could not be armed, and a failed arm removes the subreaper mark.
  Cold-path containment change only; no parity or
  speed claim beyond the measured CI lanes.

- The Linux benchmark gate now also measures a cold `awk` sum against
  native `awk`, runs fault-injection checks in CI (timeout and
  background containment, bad configuration, broken pipe, mixed
  `run_batch` statuses and a `--after` dependency), and reports
  median startup-trace stage offsets for cold `true`. The GNU
  differential test now compares the built-in `awk` against native
  `awk` as well as `grep`, `jq` and `rg`. Harness and documentation
  change only; no program behaviour change, and no parity or speed
  claim beyond the measured lanes.

- Binary size and memory budget gate in the Linux CI job
  (`tools/check_binary_budget.py` with tests): deterministic size
  and gzip ceilings plus a median-of-3 peak-RSS ceiling for
  `lajush run true`. The budget tiers in `docs/binary-budget.md`
  (Linux binary CI ceiling 28 MiB, target 24 MiB, gzip ceiling
  12 MiB, smoke peak RSS ceiling 64 MiB) were approved by the owner
  on 20 December 2026, from the 18 December 2026 measured baseline
  (Linux binary 26,405,376 bytes).

- `jq` output modes now follow jq for `--raw-output0` (implies `-r`,
  a NUL byte after each output, `-j` or not), `-a`/`--ascii-output`
  (non-ASCII output escaped as `\uXXXX` with surrogate pairs, strings
  quoted again even with `-r`; previously accepted and ignored, so
  the output differed from jq) and `--unbuffered` (flush after each
  output; previously an unknown option). The differential test
  against native `grep`/`jq`/`rg` covers the new modes on a
  non-ASCII fixture.

- Silent 18-second product video (no audio, English text) under
  `site/assets/video/` with a poster frame, embedded in the landing
  page hero and linked from the README poster. The Pages workflow now
  also deploys on pushes to `dev` that touch `site/**` or the workflow
  itself, alongside manual dispatch, so a merged site change deploys
  once GitHub Pages is enabled. The code-comment checker now treats
  binary media suffixes (`.mp4`, `.mov`, `.webm`, `.mp3`, `.wav`,
  `.ogg` and similar) as non-source instead of scanning them as text.
  Documentation, site, workflow and checker change only; no program
  behaviour change.

- GNU-style flags agents commonly write are now accepted by the
  built-ins instead of failing with a usage error: `grep -I`, `-a`,
  `--binary-files=binary|text|without-match`, `-b`/`--byte-offset`,
  `-U`/`--binary`, `-d`/`--directories=read|recurse|skip`, `-V`,
  `--line-buffered` and `--label`; `jq`/`yq --version`/`-V`,
  `--help`/`-h` and `-f`/`--from-file`; `rg --version`/`-V`,
  `--help`/`-h`, `-a`/`--text`, `--no-text` and
  `-d`/`--max-depth`. Binary handling
  in `grep` follows GNU: a matching binary input reports `binary
  file matches` on standard error instead of printing lines, `-I`
  treats it as no match, and `-a` searches it as text. A
  differential test (`tools/differential_gnu.py`) compares status,
  stdout and stderr against the native tools in CI.
- A Linux benchmark gate (`bench-linux` workflow,
  `tools/bench_linux.py`) runs on pushes and pull requests to `dev`:
  cold CLI, MCP warm, `run_batch`, resident memory and reply bytes
  against native bash, as medians of per-round medians with
  interleaved native samples and thresholds set for
  order-of-magnitude regressions rather than runner noise. The table
  and JSON summary are uploaded as an artifact. Documentation now
  states that the warm MCP path is the default fast path for agents
  on Linux and that the cold CLI costs roughly 3 ms more per small
  command than a new native bash, with the measurement limits.

- Brand logo assets under `site/assets/logo/` (mark, lockup, favicon
  and app icon in light, dark and mono variants), wired into the
  landing page header and favicon links and shown at the top of the
  README with a light/dark variant; the dark lockup used there and in
  the page header is transparent, so it sits on the reader's own
  background instead of a plate, and a 180x180 PNG apple-touch icon
  is linked from the landing page. Asset and documentation change
  only; no program behaviour change.

- Static landing page under `site/` (plain HTML and CSS, no build step
  and no JavaScript) presenting the current version, supported
  platforms, the two MCP tools and measured comparisons, with a
  `Deploy site to GitHub Pages` workflow that runs on manual dispatch
  only, never on push or merge; the page is not deployed by this
  change. The installer end-to-end test asserts the workflow's exact
  permissions, job bounds and pinned action commits. Documentation
  and workflow change only; no program behaviour change.

- Linux aarch64 and Windows arm64 release assets
  (`lajush-linux-aarch64`, `lajush-windows-arm64.exe`) alongside the
  existing x86_64/x64 programs, built and tested on native arm64
  runners in CI (test, shim and installer legs) and in the release
  workflow, which asserts the runner architecture matches each asset.
  `SHA256SUMS` and the SLSA build-provenance attestation now cover all
  six files. Both Linux programs keep a glibc 2.35 floor (oldest
  supported Ubuntu runners, asserted in the release workflow). The
  installers select the native architecture's asset, verify the
  downloaded program really is that architecture, and refuse any other
  architecture; the built-in updater's asset is chosen by the build's
  own architecture, so no update ever crosses architectures. The
  pinned v0.0.10 one-liners remain x64/x86_64 only until the pin moves
  after the first release carrying the arm64 assets. The oracle golden
  replay now pins `TZ=UTC`, the zone the goldens were recorded in, so it
  no longer depends on the runner's local time zone (the Windows arm64
  runner is not on UTC); on aarch64, where no earlier release binary
  exists, the shared-core end-to-end test uses the binary under test as
  the old install and the relay-swap test is ignored until the first
  aarch64 release (the shim end-to-end leg covers relay pickup with
  stamped old and new builds on arm64 meanwhile).

- CI now reports the required `test` status check through an
  aggregator job that needs every native `test-matrix` leg and
  fails unless all of them succeed, so branch
  protection sees the exact `test` name again. Workflow and
  installer-fixture change only; no program behaviour change.

### Security

- The built-in `patch` writes nothing outside its folder. A patch whose
  names held `..` or were absolute, or that went through a symbolic link,
  could create, change or remove files elsewhere. Such names are refused as
  GNU patch 2.8.1 refuses them, also with `-R` (CVE-2026-115207 in GNU
  patch), and rejects and old versions never go through a link.
- The built-in `tar` and `unzip` write nothing through a symbolic link that
  the same archive made. On Linux `sed -i`, `gzip` and the like set a
  file's mode before anyone else can read its new content.
- The release workflow now attests SLSA build provenance for every
  release asset (both programs, both installer scripts and
  `SHA256SUMS`) before publishing, using the SHA-pinned
  `actions/attest-build-provenance` with three tries; a release
  whose attestation still fails is not published. Only the publish
  job holds `contents: write`, `id-token: write` and
  `attestations: write`; the workflow's other jobs are read-only
  (previously the whole workflow held `contents: write`). Verify a
  download manually with `gh attestation verify <file> -R
  UntaDotMy/lajush --signer-workflow
  UntaDotMy/lajush/.github/workflows/release.yml`. The published
  v0.0.10 release predates attestation and has none, and the
  installer and updater do not yet verify attestations themselves;
  they still check `SHA256SUMS` only. The installer end-to-end test
  now asserts the exact per-job permissions, the pinned attestation
  action, its retry shape and asset coverage, and the documented
  verification command. Workflow, test and documentation change
  only; no program behaviour change.

- Dependabot now proposes weekly updates, capped at three open pull
  requests per ecosystem, for the SHA-pinned GitHub Actions and the
  Cargo dependencies, targeting the `dev` branch. Pinned actions and
  locked dependencies otherwise age silently until a manual sweep.
  Each proposal still passes the normal review and CI gate; nothing
  is merged automatically. The installer end-to-end test asserts the
  exact ecosystems, directory, target branch, schedule and limit,
  with fixtures proving schedule or branch drift, a duplicate
  ecosystem and an unreviewed extra key are caught. Configuration
  and test change only; no program behaviour change.

- Every GitHub Actions step now pins its action to a full commit
  SHA instead of a mutable major-version tag (`actions/checkout`,
  `actions/cache`, `actions/upload-artifact` and
  `actions/download-artifact`; the code-comment gate checkout was
  already pinned). The installer end-to-end test asserts that every
  workflow action reference is one of the exact pinned commits, with
  fixtures proving a mutable tag, an unknown commit, an alias, a
  duplicate flow-mapping key, and explicit, tagged or escaped
  `uses` keys are rejected. Workflow and test change only; no
  program behaviour change.

- Every workflow checkout now sets `persist-credentials: false`, so
  the workflow token is not left in the local git configuration for
  later steps. Previously only the code-comment gate disabled it;
  the other sixteen checkout steps persisted the token, including
  in the release workflow, whose token can write repository
  contents. No workflow pushes with git, and the `gh` calls already
  receive their token explicitly. The installer end-to-end test now
  asserts the exact top-level token permissions of every workflow
  (read-only, except the code-comment gate's pull-request read and
  the release workflow's contents write and actions read), rejects
  job-level permission overrides, and asserts that each checkout step
  disables credential persistence, with fixtures proving a missing
  permissions block, a `write-all` block and an unguarded second
  checkout are caught. Workflow and test change only; no program
  behaviour change.

- Both installers now anchor `LAJUSH_VERSION` to the full release-tag
  grammar (`vX.Y.Z`, `vX.Y.Z-alpha.N` or `vX.Y.Z-beta.N`) and refuse
  any other value before downloading. Previously a value such as
  `v0.0.10/../../v0.0.9` passed the prefix check and was interpolated
  into the release download URL, so the requested tag was not the
  tag actually fetched.

- The built-in updater now pins curl redirect protocols to HTTPS
  (`--proto-redir "=https"`) alongside the existing initial-request
  pin, so a release, checksum or release-list download cannot be
  redirected from HTTPS to `file://` or another weaker protocol.
  This closes the remaining download route after the installer and
  oracle workflow pins. `SHA256SUMS` remains unsigned and
  same-origin, so verification still proves consistency with the
  sums, not the release itself.

- The manually dispatched oracle workflow now pins its GNU tarball
  downloads to HTTPS for both the initial request and redirects
  (`--proto "=https" --proto-redir "=https"`), matching the installer
  redirect pin; each tarball remains verified against its pinned
  SHA256 before extraction. The installer end-to-end test now asserts
  that every curl download line in the `.yml` and `.yaml` workflow
  files, including backslash-continued lines, carries both pins, with
  regression fixtures proving an unpinned `.yaml` download is caught.
  Workflow and test change only; no program behaviour change.

- The Linux installer bootstrap now pins curl redirect protocols
  (`--proto-redir "=https"`) to HTTPS only, so an HTTPS bootstrap
  download cannot be redirected to `file://` or another weaker
  protocol; a `file://` bootstrap download does not redirect.
  `install.sh` pins each download and its redirects to its initial
  scheme (HTTPS or `file://`). The installer end-to-end test asserts
  both pins and rejects the weaker union redirect pin. Limit: the
  published v0.0.10 `install.sh` asset predates this pin and lacks
  it until a later release, so downloads made by that published
  script remain unpinned; only the bootstrap one-liner in this
  repository and `install.sh` from this change onward carry the pin.

- The documented one-line installers are pinned to the published
  v0.0.10 release assets instead of the mutable `dev` branch. The
  bootstrap downloads the installer script and `SHA256SUMS`, verifies
  the script checksum before execution, and fails closed on a missing,
  duplicated or mismatching entry. Install mode pins the program to
  v0.0.10 unless `LAJUSH_VERSION` is set; update, rollback and
  uninstall behaviour is preserved, and macOS refusal is unchanged.
  `SHA256SUMS` remains unsigned and same-origin, so verification proves
  script-to-sums consistency, not the release itself; the residual
  trust model and pin-bump release procedure are recorded in
  `docs/releases.md`.

### Documentation

- README benchmark labels corrected: the "With and without lajush"
  table is now labelled before the table as lajush v0.0.1 measured
  on 10 Dec 2026 (median of 7 rounds), the pinned v0.0.10 fastsh
  comparison carries its 15 Dec 2026 UTC run date, the Linux
  paragraph and its gaps paragraph are labelled as the v0.0.8
  measurement of 12 Dec 2026 without the stale replacement
  wording, an unlabelled bundled-process timing figure is replaced
  by a sentence without a number, and the known-limitations opener
  now states that it describes v0.0.10 rather than the status of
  unreleased `dev` changes. Historical figures are stated not to
  describe unreleased changes. No existing benchmark number was
  changed and no new performance claim was added. Documentation
  only; no behaviour change.

- Documentation completeness audit corrections: `docs/releases.md`
  now states the current download bound (100 attempts with resume
  while progress continues, replacing the stale 20-attempt figure)
  and its unreleased status against the published v0.0.10 assets;
  `docs/configuration.md` now lists `LAJUSH_BOOTSTRAP_BASE_URL` and
  marks the `LAJUSH_VERSION` grammar refusal as unreleased;
  `docs/commands.md` carries its correct title; `SECURITY.md` names
  the supported release; troubleshooting covers a refused
  `LAJUSH_VERSION` value and bounded, resuming downloads; the README
  no longer calls the current release an alpha and its duplicated
  MCP containment limitation is merged into one entry; and the
  package description and metadata in `Cargo.toml` name both
  supported platforms and the repository, documentation and README.
  Documentation and metadata only; no behaviour change.

- The README and `docs/releases.md` now document the installer
  variables `LAJUSH_PREFIX` (install prefix; default `~/.local`
  on Linux, `%LOCALAPPDATA%\lajush` on Windows) and
  `LAJUSH_FORCE_DOWNLOAD=1` (installer update downloads the
  release directly instead of delegating to `lajush update`).
  `docs/configuration.md` already listed both. Documentation
  only; no behaviour change.

### Changed

- On Linux the MCP server gives memory back once a command has freed it. After
  a few heavy commands (`sort` or `jq` over some megabytes) it held 90 to
  240 MB that it did not use; it holds under 10 now. Starting a program takes
  longer the more the server holds, so `seq 100 | xargs -n1 /bin/echo` after
  such commands takes 216 ms, not 443 (v0.0.10: 394).
- The server no longer loads its whole program file (28 MB) into memory soon
  after it starts, nor once a minute in an installed layout, only to tell
  whether an update has replaced it: it hashes the file in pieces.
- A reply is meant to be enough, so that an agent need not ask again for what
  was cut (`docs/mcp.md`, "What a reply shows"):
  - An output stream of up to 30,000 bytes comes back whole; it was cut past
    4096. Of a longer one 8000 bytes come, with the command that prints the
    next part, and that part is no longer cut again. Of the 2,930 command
    outputs of one long session, 1 is cut now, where 1,183 were.
  - In a stream past 4096 bytes, runs of lines that only say that a step went
    well (`test … ok`, `Compiling …`), and one line that repeats, are counted:
    the output of this project's own tests is 7 KB, not 190.
    `LAJUSH_FOLD=off` shows them all.
  - One reply holds at most 48,000 bytes of output. The commands of a batch
    that fit stay whole, and only the longest are cut; each had an equal small
    share before. A batch names each command by its first line.
  - The tools tell Claude Code to take their answers as they are
    (`anthropic/maxResultSizeChars`).
  - The note that an output is the same as last time starts at 4096 bytes, not
    1024, and a command asked for once more after it gives its output.
  - `LAJUSH_OUTPUT_CAP` and `--cap` say how much of a stream is shown whole,
    and default to 30,000.
  - Past 4096 bytes, three or more search hits in one file, and four or more
    paths in one folder, stand under that name once instead of repeating it
    on every line, and a line says so; nothing is left out. Over real
    outputs `grep -rn` and `rg -n` got 11 to 19 % smaller, `find` 40 to 45 %.
    `LAJUSH_FOLD=off` turns it off.
- `sort` reads the key of each line once, not at each comparison, and sorts on
  up to eight processors, as GNU's does; `--parallel` says how many. For
  400,000 lines on four processors `sort -n` takes 93 ms, not 547 (GNU's: 155),
  `sort -k2,2 -u` 85, not 592 (199), and `sort -f` 80, not 1969 (282).
  Lines that come in order, or in the opposite order, are not sorted again:
  1,000,000 numbers from `seq` go through `sort -rn` in 80 ms (GNU's: 180).
- The check of all output for secrets, control codes and error lines is several
  times as fast, with the same result: source text goes through the search for
  secrets at 300 to 550 MB a second, where it was 60 to 75. It was most of the
  time of a command that prints many megabytes.
- `xargs` no longer finds a shell function, as GNU's does not:
  `export -f f`, then `xargs bash -c 'f "$@"' _`.
- `lajush install` and `lajush uninstall` name the clients that are not
  installed here on one line, not one line each. A client you name that
  is not here is still an error with the folder looked for.
- The native macOS installer-refusal check runs on manual dispatch while
  hosted runner capacity is limited. The Linux PR job still checks refusal
  by stubbing `uname` to report Darwin; macOS remains unsupported.

- On Linux, a clean `lajush run` release proof settles in one bounded
  pass when that pass names no leftover and no death, followed by a
  clean recheck of the CLI's own children: the worker is stopped
  during the proof, so the only leftover a clean pass can have missed
  is an orphan reparented to the CLI subreaper while the worker's
  children were read, and the recheck names exactly that. Any
  leftover, death, unreadable list or unclean recheck keeps the
  previous bounded passes, the same pass cap and the same fail-closed
  doubt. The children walk also reuses one path and read buffer
  across a process's threads instead of allocating both per thread.
  Containment semantics are unchanged; cold-path change only,
  unreleased and absent from v0.0.10.

- A worker now reads only the settings it uses
  (`LAJUSH_FRAME_LIMIT`, `LAJUSH_DRAIN_MS` and
  `LAJUSH_MAX_SHELL_TASKS`, with the same validation and defaults)
  instead of the whole configuration, so worker start no longer pays
  for settings only the caller uses, such as the output folder and
  the processor count behind `LAJUSH_MAX_CALLS`. The CLI and server
  still validate the whole configuration before a request runs, so a
  bad value elsewhere is still the same error; containment, request
  isolation and the warm worker paths are unchanged. Cold-path
  change only, unreleased and absent from v0.0.10.

- The binary no longer carries two datetime stacks: the direct `jiff`
  and `parse_datetime` dependencies now match the versions already in
  the tree through brush-core, jaq-std and uucore (`jiff` 0.2.46,
  `parse_datetime` 0.16.0), instead of shipping a second jiff major
  with its own time-zone database copy beside them. The bundled
  `hostname`, `whoami` and `more` coreutils copies are also dropped:
  those names already stayed with the native program of the same
  name, so the bundled copies were unreachable from the shell. Date
  and time formatting call sites use the jiff 0.2 names for the same
  types; no program behaviour change is intended. On Windows the
  dropped `more` copy also removes the binary's only `user32.dll`
  import (through crossterm), so `user32` leaves the delay-load list
  and the PE delay-import gate expectations with it.

- Startup work no longer carries a fixed 5 ms target: cold worker,
  cold single-process and warm MCP timing is measured in CI and the
  Unix process scans on those paths are cheaper (the single-process
  descendant baseline walks children files instead of scanning all of
  `/proc`, and the session scan drops the all-pids list and the
  per-process session field, hashing only tree ids). macOS remains unsupported and a 24-hour
  soak remains not run; both are stated plainly in the README and
  release documentation, outside the known limitations and the
  release gate.

- `lajush run_batch` on the command line now runs its commands in a
  pool of warm workers, one per concurrent place, reused for every
  command that place runs, instead of starting a fresh worker
  process for every command. Each command still gets a fresh shell
  copy in its worker, so `cd`, variables and functions do not carry
  over, and a command that ends its shell, times out or leaves work
  behind ends or retires only its worker, which the place replaces
  for the next command. Work left in the background now runs on
  while the batch continues instead of ending with its command
  (past sixteen retired workers in one place, the oldest background
  work ends first); its later
  output is still dropped, and it is stopped and waited for before
  the batch returns. Order, per-command exit status, the output cap
  share, `--after`, `--fail-fast` and the batch exit status are
  unchanged. A batch part's exit status no longer carries that
  command's own elapsed time (`[exit 0]`, not `[exit 0 · 7 ms]`),
  and parts are separated by one newline instead of a blank line;
  the `[batch: ...]` summary still carries the batch elapsed time,
  and timeout, cancellation and shell-death statuses keep theirs.
  This applies to the MCP `run_batch` reply as well, which already
  pooled its shell engines. An ignored timing test in
  `tests/soak.rs` prints p50, p95 and output bytes for twenty small
  commands, so the CI soak step measures both sides of the change.

### Fixed

- Commands that write now do on Windows what they do in Git Bash (#166):
  - `pwd`, `$PWD`, `$OLDPWD`, `$HOME`, `$TMPDIR`, `~`, `command -v`, `type`
    and `hash` give paths with `/`. With `\`, `x=$(pwd); echo ${x##*/}`
    printed the whole path;
  - `sed -i` edits a read-only file, which stays read-only. It gave status 4
    and left a `sedXXXXXX` file behind. `gzip -f`, `gunzip -f`, `gzip` and
    `tar -x` had the same trouble;
  - `x/..` names nothing where there is no folder `x`: `rm -rf x/../dir`
    removed `dir`. `link/..` is the folder of what the link leads to;
  - `tar` reads member names such as `/c/dir/f` as the file they name.
- `touch` is lajush's own, compared with GNU's: every CI run replays 88
  answers recorded from coreutils 9.12. The bundled copy read `-d 'DATE TIME'`
  as UTC, on Linux too, and left out the files after one that failed (#166).
- A command whose standard output is closed (`cmd >&-`) or cannot take what
  is written says why and gives GNU's status; one that has nothing to write
  no longer fails.
- A redirection that fails names the file as it was written, as bash does,
  and not its whole path.
- The built-in `find` reads `/c/dir` as `C:/dir` on Windows, as `ls`, `cat` and
  the shell do, for its starting folders and for the files its tests name
  (`-newer`, `-samefile`). It answered "No such file or directory", which
  `find /c/dir … 2>/dev/null | head` hid behind an empty answer (#163).
- `lajush mcp` no longer refuses a call with "too many calls waiting for a
  place" when a client sends as many as it takes right after a reply: the
  call that had just ended still held its place for a moment.
- **The shell engine stands in this repository** (`vendor/brush`), and 4,825
  scripts with bash 5.2.21's own answers are replayed through it in CI; 4,529
  are answered as by bash, the other 296 are listed. `docs/engine.md` says
  how, and what differs. What was wrong before:
  - **The server.** `umask` and `ulimit`, in a subshell or in one call,
    changed the whole server and every later call of every session.
    `kill $$` and `kill -9 $$` ended the MCP server, a trap for the signal or
    not; the trap runs now, and without one only the command's shell ends, with
    143 and 137. A script's `kill 0`, as in `trap 'kill 0' EXIT`, ended the
    server and the agent's client with it; it reaches the programs of its own
    command. More than 48 background jobs were refused;
    the limit is 1,024. With `BASH_ENV` set, as some CI services do, lajush
    could not run anything.
  - **Programs that stay behind.** On Linux a program went on for good when its
    parent had ended, when it had detached itself (`setsid`, a daemon), or when
    the server got TERM or HUP. All of them end with the server now, and one
    whose parent is gone leaves no zombie. A program that detached itself but
    kept the output open (`setsid -f PROGRAM`) held the reply back until the
    time limit; the reply comes at once and says that it is still running.
  - **Jobs.** `kill %1` did not reach a job written as `( … )` or `{ …; }`, nor
    run its trap. A program that stopped (`kill -STOP`) counted as ended, also
    without job control; with it, `jobs` lists it as stopped, and `fg` and `bg`
    let it go on. `jobs` in a subshell lists the subshell's own.
    `exec 3>&-` ends the input of an earlier `exec 3> >(command)`.
  - **Programs.** `(exec PROGRAM; echo no)` went on after the program. A script
    without `#!` could not be run, and on Windows no `./script.sh` could. `bash FILE` and `. FILE` did not look in `PATH`, and a missing file
    gave 2 instead of 127. A `bash` that lajush started did not get the
    descriptors above 2 and the ignored signals it was given. Closed standard
    streams were `/dev/null` to programs. The commands of `awk`'s `system()` and
    pipes and of `sed`'s `e` ran without the `umask`, limits, ignored signals
    and descriptors of the shell. Entries of `PATH` that are empty or
    relative were looked up in the wrong folder.
  - **Reading a program.** One syntax error, or binary data behind `exit`, kept
    a script from running at all; what stands before it runs now. A syntax
    error in `eval` or `.` ended the shell. A program on standard input was
    read whole before it ran, so its own `read` got nothing. NUL bytes and
    bytes that are not UTF-8 stopped a script. A here-document cut short by the
    end of input was refused. `shopt -s extglob` and aliases had no effect on
    the lines after them.
  - **Signals and traps.** DEBUG traps never ran, EXIT traps did not in
    subshells and when set in a function, and no trap did during `wait` and
    `read`. On Windows `trap` refused the names of signals. Background jobs did
    not ignore INT. A program that a signal ended was not reported.
    Once `lajush run` or `bash` had waited for a program, Ctrl-C no longer
    ended it in a loop or in `read`. As in bash, the shell now leaves Ctrl-C to
    a program in the foreground, and ends if that ended the program.
    `$BASH_COMMAND` was empty, and `wait -n` failed with 99.
  - **Loops.** `while :; do echo y; done | head -1` never ended. `for x in; do`
    went over the positional parameters. `select` was missing. A read-only loop variable
    ended the shell.
  - **Variables.** Name references (`local -n`) gave wrong values without a
    word. `((count[$word]++))` on an associative array counted everything under
    one key. `declare -i` with an expression gave 0. `${#x}` and `${x:1:2}`
    counted bytes. `a[i++]++` counted twice. `[[ -v a[i] ]]`, `local -`,
    `${x~}`, `${a[@]@K}`, `a=([1+1]=v)` and `m+=([k]+=v)` were unknown or wrong.
    `declare -g` changed the local variable and `local -g` made one. Setting
    `SECONDS`, `RANDOM`, `BASH_ALIASES`, `BASH_CMDS` or `DIRSTACK` had no effect
    or failed with 99. `${x y}` and other expansions that are none were printed
    as text, with status 0. `set -u` and `${x:?}` had the wrong status.
  - **Patterns.** `[$x]`, `@($x)` and `@(a|"b")` as file patterns were printed
    as text. A quoted `-` or `!` in brackets kept its meaning. `[\d]` matched
    digits, not `d`. An invalid regular expression gave 1 without a message.
  - **Redirections.** `2>/dev/null echo $(…)` hid the errors of the
    substitution; `> f echo $(cat f)` emptied `f` first; `N>&M-` closed the
    wrong descriptor; `exec {fd}>file` was unknown; errors of a redirected
    `{ …; }` were still shown.
  - **`read` and `mapfile`.** `read` took up to 8 KiB from an inherited
    standard input, which the next program then missed; ended at the bytes
    `\x03` and `\x04`; split at escaped blanks; had no `-t` on
    Windows; ignored `TMOUT`; could not be interrupted, nor could a very large
    brace expansion. `mapfile -C` and `-c` did nothing.
  - **`printf`.** An invalid number gave status 0. `%b` with a width, `%n` and
    `%(…)T` were errors, and `%q` ignored its width.
  - **`cd`, `pushd`, `hash`, `ulimit`, `coproc`.** `CDPATH`, `cdable_vars`,
    `cd -e` and `pushd +N` were missing, and errors did not name the folder.
    A `coproc` did not end when its input was closed.
  - **Options.** `bash -v`, `-l` and unknown `-o` names did nothing.
    `sh` runs in POSIX mode, as bash does under that name. In POSIX mode an
    error of a special built-in did not end the shell.
    `shift` and `set --` in a sourced file brought the caller's parameters
    back wrong.
- On Windows 11 24H2 and later, programs start as fast when lajush has no
  console as when it has one: it asks for one hidden console, once, that they
  share. Windows made a new console for each, and `git rev-parse HEAD` took
  730 ms where it takes 84 (#165).
- The built-in `diff` and `cmp` answer as GNU diffutils 3.12 does; every CI run
  replays its recorded answers. Two files of 20,000 different lines took
  `diff` 5.7 GB of memory, which could end the shell: it is 9 MB now, for its
  memory no longer grows with the square of the changes. It chooses the hunks
  GNU chooses, and knows every option but `-l`: `-y`, `-e`, `-n`, `-D`, `-B`,
  `-I`, `-E`, `-Z`, `-p`, `-F`, `-x`, `--color`, `--label`, line and group
  formats, `--from-file` and the rest. `cmp` reads its files a block at a time,
  takes sizes such as `-n 10K`, `-i 1:2` and `SKIP` operands, and compares two
  files of 30 MB in 20 ms, where it took 149 and GNU's takes 40.
- The built-in `rg` is built on ripgrep's own libraries now, and answers as
  ripgrep 16 does; every CI run replays its recorded answers. On a repository of
  2,800 files `rg PATTERN` takes 38 ms, where it took 555 ms and ripgrep itself
  takes 33 ms. The rules of `.gitignore`, `.ignore` and `.rgignore` hold at every
  depth and from the folders above, globs know `{a,b}`, links are not followed
  unless `-L` says so, UTF-16 files are read, and `--json`, `--stats`,
  `--heading`, `--sort`, `--replace`, `-P` (PCRE2 itself), `-U`, `-z`, `-f`,
  `RIPGREP_CONFIG_PATH` and the other options do what they do there, where many were refused or
  ignored. `command | rg PATTERN` searched the folder in place of the pipe when
  the pipe was lajush's own standard input.
- The built-in `grep` has `-P`, on PCRE2 itself with GNU grep 3.12's settings, so
  look-around, `\K`, `\d` and the rest work on Windows too, where `-P` was
  refused; on Linux it no longer starts the system's `grep`. A NUL byte ends a
  line in a binary file, as in GNU's, so `-c`, `-v`, `-x`, `^` and `$` count the
  same lines, and one in an unfinished last line makes the file binary too.
  `-E`, `-F`, `-G` and `-P` together are refused, and `-m 0`, `-v ''` and
  `-f /dev/null` end before anything is read.
- The built-in `fd` has every option of fd 10.5.2 (`-S`, `--changed-within`, `-o`,
  `--and`, `--format`, `-l`, `--prune`, `-C` and more), its messages and its
  rules; every CI run replays its recorded answers. `-t x` on Linux asks the
  system who may run a file, where it went by the name; `-e` finds folders too;
  `fd -0` and `fd -x` keep the `./` before a name; and `-x` runs commands at the
  same time, where it ran one after another.
- The built-in `xargs` answers as GNU findutils 4.11.0's does; every CI run
  replays 238 answers recorded from it. `-P` runs commands at the same time,
  where it was taken and ignored: eight times `sleep 0.2` with `-P8` takes
  0.25 s, not 1.7 s. Input is read as commands need it, so
  `yes | xargs -n1 echo | head -n 2` ends. `-s` and `-x` count as GNU's do,
  a command that a signal ended stops `xargs` with status 125, and a long
  list on Windows is split where the system needs it. New are `-o`,
  `--process-slot-var`, `--show-limits` and `--exit`.
- `xargs -p` ran every command without asking. There is no terminal to ask
  at, so it fails now, as GNU's does without one, and runs nothing.
- `kill` on Linux sent `KILL` where no signal was named, so a program had no
  chance to clean up; it sends `TERM` now, as bash does. It takes several
  processes, `--` and process groups, uses bash's messages, and `kill $$` runs
  the shell's own `trap`, where it ended the shell. `pkill -0` on Windows
  ended the processes it was asked about.
- Work in the background answers to the shell as in bash. `kill %1` ends a job,
  whatever it is made of, where it said that it could not. `jobs` no longer
  shows a job that is over as `Running` for good: it says how the job went, if the
  shell has waited for no other process since. It knows `-l`, `-n`, `-x` and job
  specs. `jobs -p` prints an ID for each job, where it printed nothing, and
  `kill` and `wait` take that ID, `kill` also in a later command of the same MCP
  session. `wait` knows `-n`, `-f`, `-p` and several jobs, where it said "not
  yet implemented", and forgets the statuses of earlier jobs once it has waited
  for all.
- A busy command that runs inside lajush stops when its time is up, its call
  is cancelled or its job is killed: `while :; do :; done`,
  `awk 'BEGIN { while (1); }'`, `jq -n '[range(1e12)]'`, `cat /dev/zero`,
  `grep`, `sort`, `find`, `gzip` and the like. Each such time-out left a thread
  that used a whole processor until the server ended. The reply comes at the
  time limit too, where it came half a second later, and a file that `sed -i`,
  `gzip` or `zip` had not finished goes with it. `docs/file-tools.md` names the
  few things that still cannot be stopped.
- What awk's `system()` and pipes and sed's `e` run belongs to the job that awk
  or sed is part of, so `kill %1` ends it.
- `$!` is the ID of the last job started with `&`; it was empty. `$(jobs -p)`
  and `jobs | wc -l` see the jobs of the shell they are part of, so
  `kill $(jobs -p)` works, and a loop that keeps `N` jobs running waits.
- A job past the limit of concurrent shell tasks is told as such by `wait`,
  where it said `task error`.
- `disown` and `logout` failed with status 99 and no message; `disown` works
  now, and `logout` says that this is no login shell. `suspend` stopped lajush
  itself, which left an MCP session without an answer; it now says, as bash
  does without job control, that it cannot.
- `find -ok` and `-okdir` on Linux gave `find`'s own input to the command,
  which could read the answers to the next questions.
- File modes, owners, links and times on Linux. `chmod` and `chown` answered
  0 there and changed nothing, so `chmod +x f && ./f` failed: they are the
  system's now. `tar`, `zip`, `unzip`, `patch`, `xz`, `bzip2` and most of
  `gzip` are left to the system's programs where there are any. Lajush's
  own, for machines without them, keep modes, links and times: links from a
  `tar` came out as empty files, and programs lost their `x`.
- On Linux a built-in no longer refuses what the system can do: a command
  line with an option it does not know (`diff -l`, `stat -f`) goes to the
  system's program as it stands.
  `docs/file-tools.md` is new and lists who answers, every option and the
  gaps.
- The built-in `patch` answers as GNU patch 2.8.1 does; every CI run replays
  232 answers recorded from it. New are fuzz, git's renames, copies, modes
  and links, context diffs, `-F`, `-o`, `-r`, `-z`, `--read-only` and
  `--follow-symlinks`; `-f`, `-t`, `-l`, `-b` and `--verbose` do what they
  say, where they were taken and ignored. `--posix` and `-Z`, ignored before, are refused.
- The built-in `zip` takes `-x`, `-i`, `-y`, `-D`, `-X`, `-u`, `-f`, `-d`
  and `-@`, and `unzip` takes `-v`, `-Z1`, `-c`, `-C`, `-u`, `-f` and `-D`.
  `tar` takes `-a`, `-h`, `-m`, `-p`, `-P`, `-T`, `-X`, `--mode`, `--owner`,
  `--group` and `--mtime`. `gzip`, `xz` and `bzip2` take `-l`, `-r`, `-n`,
  `-N` and `-S`, keep a file's time, leave links alone as GNU gzip does, and
  read and write as they go.
- `file` names a pipe, device or socket on Linux instead of reading it: on
  a pipe it waited for ever. `stat`, `ls -l` and `find` there show device
  numbers and set-ID bits, and `find -readable`, `-writable` and
  `-executable` ask the system. `touch -h` gives a link the present time;
  it was 1970.
- `tar`, `zip`, `unzip` and `gzip -l` show and read times in the zone the
  shell's `TZ` names; an empty or unknown `TZ` is UTC, as in glibc.
- `cmp -s` says nothing of a missing file, and `cmp`, `file`, `iconv`,
  `stat`, `strings` and `column` name an unknown long option whole
  (`unrecognized option '--frob'`), as GNU's do.
- A job left in the background no longer runs its next command early when
  its shell ends. Lajush's own `sh` and `bash` stopped their engine on
  the way out, which made the job's `sleep` fail at once, so
  `sh -c '(sleep 60; rm -r build) &'` could remove `build` straight away
  (19 of 96 such jobs on a busy machine; none now). Such a job now ends
  with its shell instead; `docs/bash-exe.md` names the difference from
  bash. What awk's `system()` and pipes and sed's `e` leave in the
  background runs to its end while the command does.
- What a command wrote before it ended is always in its reply. When other
  work still held its output pipe, and the thread reading that pipe was
  not scheduled in time, the last of it was dropped as late output.
- The comment checker (`scripts/check_code_comments.py`) no longer reads
  whole unchanged modules because a line of the file that declares them
  changed: removing one `mod` line from `src/lib.rs` reported 7,800
  findings in untouched code. It is now the one codegraphV uses, which also
  leaves inline iterator closures alone and tells a `match` pattern
  `A | B | C` from a closure. A `// @param` line above `let name = |…|`
  still counts, as rustc warns about a doc comment there.
- Pi shows the model lajush's tools from the start (`"exposure":
  "direct"`). By default Pi lists an MCP server's tools only to scripts
  the model writes, so `run` was out of sight. Run `lajush install pi`
  again to update the entry.
- `lajush uninstall` deletes a folder inside a client's own folder that
  it leaves empty, such as `~/.claude/rules` or `~/.grok/hooks`.
- The one-line uninstall on Linux ends with its last message and status 0
  when `sh` or `bash` is lajush's own copy, as it is with `~/.local/bin`
  first in `PATH`. It removed everything, but then ended with status 1 and
  said nothing. An update there stopped with "downloaded program does not
  run", as the `chmod` of lajush's own `sh` does nothing on Linux;
  `install.sh` now runs the system's. The installer test in CI runs an
  update and an uninstall with lajush's own `sh`.
- A forced single-process `lajush run` on Linux
  (`LAJUSH_FORCE_SINGLE_PROCESS=1`, a test path) could hang at its
  very end: it parks its other threads before it exits, and one
  parked inside the allocator left the exiting thread waiting for the
  allocator's lock for ever. Everything after the parking now needs no
  lock and no memory. The programs a command left running are found
  below the process itself, detached ones too, and stopped parent
  first. It no longer leaves an empty `lajush-c2-*` cgroup behind for
  every run, and a short command ends sooner.

- A `trap ... EXIT` handler now runs when the command ends, in
  `lajush run`, the MCP `run` and `run_batch` tools, a script given to
  the bash mode on standard input, and a command started by awk or sed.
  Before, only `bash -c` and a script file ran it, so
  `d=$(mktemp -d); trap 'rm -rf "$d"' EXIT` left its directory behind.
  An `exit` inside the handler sets the status, as in bash. A command
  that is timed out or cancelled is killed and runs no handler. `$0` is
  `bash` in these commands; it was empty.
- A command that timed out or was cancelled under `lajush mcp` could
  still run its next step: ending the program it was waiting for woke
  its shell before the shell looked at the stop. `sleep 5; rm -r out`
  could run the `rm` after the reply said "timed out". Measured on
  Linux with a 150 ms timeout: 79 of 100 calls before, none of 200
  now. `lajush run` was not affected; the single-process runner that
  tests force off Windows had the same fault and is fixed too.

- Continuous integration no longer runs the same commit twice for a
  pull-request branch push: `ci` and `seamless-repeat` push triggers
  are scoped to `dev`, pull-request triggers are scoped to the `dev`
  base, and superseded pull-request runs are cancelled while `dev`
  push runs are never cancelled, so exact-head evidence for the
  latest head is kept. The `bench-linux` workflow follows the same
  cancellation rule. The installer end-to-end test asserts the
  trigger of every workflow, `bench-linux` included, with a fixture
  proving an unscoped push trigger is caught. Workflow and test
  change only; no program behaviour change.

- The worker heartbeat test no longer reports a slow runner as a
  dead worker. Its five-second total budget expired under load
  beside the busy-loop jobs and the timeout was reported as
  "worker ended"; the budget is now fifteen seconds, a timeout and
  a disconnect are reported distinctly with the tick count, and
  the one-second worst-gap assertion between ticks is unchanged
  (admission latency beside busy jobs stays covered by the
  candidate case). Test change only; no program behaviour change.

- The soak test's warm-up plateau is now the thread-count maximum
  stopping rising for ten samples, with that maximum as the baseline.
  A stable low count could still be under-saturated (25 threads in
  warm-up, then a bounded 33 for the whole measured run), and a
  bounded pool oscillating between two levels never satisfied the
  previous stability window. The end-of-run allowance, RSS slope and
  zombie assertions are unchanged. Test change only; no program
  behaviour change.

- A panic inside an MCP call, request, message classification or one
  batch slot no longer kills the serving thread or leaks call places:
  the call is answered with an internal error, batch places are
  returned on every path, a panicking batch slot fails as a command
  error, and a failed serving-thread spawn is logged and uncounted
  instead of panicking under the state lock. Regression tests cover a
  panicking call, panicking batch slots, a panicking request followed
  by a normal one, and a failed spawn. The soak test now saturates all
  four call places before its warm-up plateau, and the thread baseline
  is the plateau window maximum, so a one-thread dip in the last
  warm-up sample does not read as growth; its leak assertions are
  unchanged.

- The awk pipe-flush test cases no longer race the pipe command's
  exit. Both cases printed to a `cat <file>` command that never
  reads its standard input, so whether the buffered print reached
  the pipe before `cat` exited decided between success and a fatal
  broken pipe (the same head passed one CI run and failed its
  duplicate). The pipe commands now drain standard input after
  reading the file, which keeps the flush-order assertion exact
  and removes the scheduling race. Test change only; no program
  behaviour change.

- A forced single-process run on Linux no longer waits a full second
  in teardown. Teardown freezes the process's other threads twice —
  once when the outcome is reported and once at the end of the tree —
  and the parking signal handler blocked its own signal while it ran,
  so already-parked threads could never acknowledge the second
  freeze, which then waited out its one-second bound on every run
  (`true` measured at about 1,016 ms). The handler is now installed
  with `SA_NODEFER`, so a parked thread re-enters it, acknowledges
  again and parks again; containment, statuses and output are
  unchanged, and single-process remains opt-in on Linux
  (`LAJUSH_FORCE_SINGLE_PROCESS=1`), with the worker still the
  default there.

- The `tokio` dependency is updated from 1.54.1 to 1.54.2.
  Dependency update only; no program behaviour change is intended.

- The Linux benchmark gate thresholds are now set from measured
  runner figures: cold CLI is gated on absolute overhead (native
  bash plus 4 ms, capped at 10 ms) instead of a ratio that flips on
  denominator noise when native bash is about 1 ms, and the warm,
  batch and RSS bounds are tightened to measured headroom. Test and
  documentation change only; no program behaviour change.

- The `parse_datetime` dependency is updated from 0.16.0 to 0.18.0
  and the direct `jiff` dependency from 0.2.46 to 1.1.1, matching
  the `ZonedDateTime` API used by `parse_datetime` 0.18. Date and
  time formatting call sites use the renamed jiff 1.x API; no
  program behaviour change is intended.

- The Windows `windows-sys` dependency is updated from 0.61.2 to
  0.101.0 with the same feature set. Dependency update only; no
  program behaviour change is intended.

- The `f20-2` workflow now publishes its summary from a dedicated
  always-run PowerShell step when `f20-2-summary.md` exists, instead
  of appending it from the benchmark process, so the summary still
  reaches the job summary when the benchmark step exits non-zero.
  The step writes UTF-8 with an explicit 32767-character width, so
  long summary table lines are not wrapped or truncated by the
  PowerShell host width. Workflow change only; no program behaviour
  change.

- The installer end-to-end test now asserts the job-to-timeout
  mapping for every workflow file, not only `ci`, `Code comment
  gate`, `format` and `release`, and fails when a workflow file
  has no asserted bound, so removing a bound from `bench`,
  `f20-2`, `macos-refusal`, `oracle`, `profile`, `repeat` or
  `seamless-repeat`, or adding an unbounded workflow, is caught
  instead of silently restoring GitHub's six-hour default.
  Test-only change; no program behaviour change.

- The `ci`, `Code comment gate` and `format` workflow jobs now carry
  `timeout-minutes` bounds (45/30/15/30, 10 and 15 minutes) instead
  of GitHub's six-hour default, so a hung test, build or checker
  fails in bounded time instead of holding a runner and the queue.
  Each `ci` bound is at least 2.7 times that job's slowest time in
  the last 24 successful `ci` runs; the checker finishes in about
  a minute and the slowest of the last five format runs took 5.5
  minutes. The installer end-to-end
  test asserts the exact bounds. Workflow and test change only;
  no program behaviour change.

- The `release` workflow jobs now carry `timeout-minutes` bounds
  (`check` 10, `build` 30 and `publish` 15 minutes) instead of
  GitHub's six-hour default, so a hung release check, build or
  publish step fails in bounded time. Each bound is more than
  three times that job's slowest time in the last three successful
  release runs. The installer end-to-end test now asserts the
  job-to-timeout mapping for the `ci`, `Code comment gate`,
  `format` and `release` workflows, so swapping two jobs' bounds
  is caught. Workflow and test change only; no program behaviour
  change.

- Installer and updater downloads now bound connection and stall
  time instead of hanging indefinitely on a stalled connection, and
  resume a dropped slow download from the bytes already received.
  The Linux and Windows installers, both bootstrap one-liners and
  the built-in updater share one bound: curl
  (`%SystemRoot%\System32\curl.exe` on Windows) with
  `--connect-timeout 30 --speed-limit 102400 --speed-time 10`, a new
  `--continue-at -` invocation while the file keeps growing, six
  stagnant attempts (installers), 100 attempts and 30 minutes
  overall, with each attempt capped at the time left
  (`--max-time`), so a healthy link below the speed floor can still
  finish. The updater no longer passes curl `--retry` for a file
  download, which restarted it at byte 0, and its attempt bound
  rises from 20 to the installers' 100; body fetches keep
  `--retry 5` inside 60 seconds. Local `file://` downloads in
  `install.sh` and `install.ps1` are unchanged. Limit: the
  published v0.0.10 installer assets predate this bound and lack it
  until a later release.

- The soak test now warms up with the same mixed operations until
  the server thread count plateaus
  (six samples 1k operations apart spanning at most one thread,
  capped at 30k warm-up operations) instead of taking the sample at
  a fixed operation count as the baseline, and compares the median
  of three settled end samples against that plateau. The thread
  bound (+4), RSS slope and total-growth bounds are unchanged; a
  fixed-count baseline could sit below the pool plateau under load
  and fail on pool growth alone (29 to 34 threads on one CI run,
  a flat 33 on the rerun of the same head). Test-only change, no
  behaviour change.

- The awk pipe tests that open a pipe to a command which exits at
  once without reading (`exit 3`, `-`, `/dev/stdout`, `/dev/stderr`,
  `/dev/full`) now open it with an empty `printf` instead of
  printing data into it. A data print raced the command's exit:
  when the reader closed first, the write met a broken pipe and
  the print was fatal, as gawk 5.2.1's is when the same timing
  occurs, so the expected `close` status depended on scheduling.
  The empty `printf` opens the same entry and writes no bytes, so
  no broken pipe is possible; every expected status, output and
  message is unchanged. Test-only change, no behaviour change.

- The installer end-to-end test now asserts the exact published
  release tag pinned by both README one-liners and
  `docs/releases.md`, and rejects any other pinned release tag in
  the README, release documentation or installer scripts, instead
  of asserting only a download-path prefix that a stale tag would
  also satisfy. The same test file's comments and parameter
  documentation now meet the code comment gate. Test-only change,
  no behaviour change.

- The awk pipe-ordering tests no longer assert stdout order where a
  buffered line is flushed before the pipe command is waited for:
  a standard-output entry opened after the pipe, a `/dev/full`
  finalisation flush, or an explicit `close`, which synchronises
  the command's completion but not its emission. Those pipes write
  to a file read after the process exits instead; cases whose
  order finalisation guarantees are unchanged. Flush-failure
  fatality, exit codes and messages are asserted exactly as
  before. Test-only change, no behaviour change.

- The code comment checker now fails closed on unknown, double, trailing
  and Unicode suffixes, with the trailing suffix deciding the language so a
  stem cannot spoof another language. It full-scans rename, copy and mode
  changes, including a source file renamed into an excluded root, parses
  diffs statefully so embedded headers cannot spoof files or documentation
  credit, requires substantive qualified documentation, and recursively
  scans include, path, module and symlink targets.

### Changed

- MCP discovery is compact in two stages: `tools/list` carries short
  tool and argument descriptions (the full reply drops from 2,838 to
  about 2,112 bytes, roughly a quarter less context on every turn),
  and the full semantics live in `docs/mcp.md`. Tool names, schemas,
  required arguments and behaviour are unchanged; an end-to-end test
  budgets the whole discovery reply so it cannot quietly bloat again.
  The same change brings `src/mcp/http.rs` comments into code-comment
  gate compliance (two-line blocks, `@param` on named parameters) with
  behaviour-preserving rewrites of closure chains as explicit matches
  and loops, and teaches the comment checker
  (`scripts/check_code_comments.py`, with a unit test) to recognise a
  Rust `move` closure as a parameter-bearing definition. No HTTP or
  checker behaviour change is intended beyond that recognition.

### Added

- Code comment gate: new or changed comment blocks are limited to two
  lines, summary `//` comments are prohibited, every named parameter
  requires `@param`, and documentation is mandatory in the same change.
  Checked on pull-request diffs by the `Code comment gate` workflow, which
  is advisory at server level until a repository ruleset requires the
  `code-comments` check; see `docs/code-comment-standard.md` and
  `CONTRIBUTING.md`.

- Complete documentation index covering installation, CLI, MCP,
  configuration, architecture, security, benchmark method, limitations,
  troubleshooting, release history and contribution process.

## 0.0.10 — 2026-12-16

### Added

- One-line install, update and uninstall for Windows x64 and Linux
  x86_64 (#55, PR #56). macOS is not supported; the installer refuses
  there and no macOS asset is published.
- Cold MCP single-process path (PR #70): the MCP shell runs in the core
  process with no worker on the cold stdio relay/shared HTTP path. A
  worker remains for CLI `run_batch` and fallback `run`.

### Changed

- Windows `lajush run` uses the single-process core-shell path (C2,
  integrated in PR #67). A hard crash, abort or self-kill can end the
  parent/MCP session and every concurrent call; `LAJUSH_FORCE_WORKER=1`
  restores a worker for `lajush run`. This hard-crash divergence is
  documented in the v0.0.10 release notes.
- Resource caps bound long-running sessions: retired engines are capped
  at one per MCP session (#49, PR #59; tightened in PR #70), HTTP
  sessions at 64 with 30 idle minutes (#50, PR #62), queued MCP calls
  at 4x `LAJUSH_MAX_CALLS` and the idle engine pool at 4 (#51, PR #60),
  and old relay cores at two with dead cores reaped on request (#53,
  PR #61).
- Shell tasks run on a bounded blocking pool (D-2, #24, PR #34; default
  up to 48 concurrent per shell engine, `LAJUSH_MAX_SHELL_TASKS` 1-48 to
  lower). Tasks past the limit are rejected, not queued.

### Fixed

- A shell death or channel disconnect received after a call's deadline
  is now reported as the timeout it was, not as the shell dying. The
  deadline and cancel flag are checked again when the death is
  received in the core-shell, worker-session and single-process paths,
  with deterministic regression tests for death before, at and after
  the deadline (PR #71).
- Finished thread handles are pruned and free threads reused (#52,
  PR #63).
- Cut-output summaries keep middle errors, the delta notice is trimmed,
  and pointer lifetime handling is fixed (#54, PR #58). Output accuracy
  was verified at 46/46 required facts with 98.94% token saving on the
  accuracy corpus.
- Outer host `ENOSPC`/`EPIPE` output failures are reported instead of
  exiting 0 (#21, PR #27).
- awk correctness: file and pipe with the same name coexist (#17,
  PR #28); stdout/stderr on a closed descriptor fails with EBADF at
  finish (#18, PR #29); fatal cleanup ordering for pipes, pending
  stdout and file flush (#16, PR #30); paragraph-mode newline separator
  only for one-ASCII-character FS (#19, PR #31); `BEGINFILE` runs
  before a cannot-open fatal (#20, PR #32); getline on closed stdin
  reports EBADF like gawk (#36, PR #39); output pipes stream and report
  `Broken pipe` (#15, PR #40 and PR #42).
- Update/relay hardening (#25, PR #35 and PR #38): zombie swap-lock
  holders lose the lock, single version probe, stale pointer temp
  sweep, whole Windows exit status, stage lock across download,
  bounded downloads, same-tag relay pickup, pointer floor by lane, and
  the HTTP server-start update step.

### Known limitations

- The absolute <=5.0 ms fresh-process startup target was not met and is
  not claimed (NOT ACHIEVED). Issue #26 closed on the combined gate
  (median <=22.408 ms, p95 <=24.650 ms, Git Bash ratio <=1.00x, empty2
  ratio <=2.00x), passed in 3/3 valid Windows CI sessions at n=120 per
  lane.
- The sustained >=24-hour soak (#66) is WAIVED/INCOMPLETE, not PASS.
- macOS is not supported.
- The single-process hard-crash divergence described above remains.
- Full evidence, benchmark figures and limitation detail are recorded
  in `release-notes/v0.0.10.md`.

## 0.0.9 — 2026-12-14

### Fixed

- Awk flush and finalisation errors on covered redirect paths are reported
  instead of being silently discarded.

### Known limitations

- Outer-host `ENOSPC`/`EPIPE` output failures could still go unreported
  (#21), and scheduler starvation under heavy parallel load remained open
  (D-2).
- Awk pipe streaming, fatal cleanup ordering, same-name file/pipe handling,
  closed-stdout handling, multibyte paragraph-mode separators and
  `BEGINFILE` ordering still differed from gawk in recorded edge cases.
- Update/relay limitations in `docs/releases.md` still applied, including
  Windows child exit codes over 255 being reported as 1.
- Fresh-process startup was a qualified relative-gate pass; the absolute
  5.0 ms target was not achieved and was not claimed.

## 0.0.8 — 2026-12-12

### Changed

- Release-lane build published for Windows and Linux with checksum-covered
  assets. Historical benchmark records in `docs/fastsh-comparison.md` were
  measured against this version.

## 0.0.1-alpha.7 — 2026-12-11

### Added

- MCP Streamable HTTP transport on a loopback address with bearer-token
  authentication and session headers.
- Relay operation by default, with movement to an updated core without a
  client restart.
- Claude Code shell-tool denial entries during client installation.

## 0.0.1-alpha.6 — 2026-12-11

### Added

- `lajush usage` reporting for supported Claude Code transcript files.

### Fixed

- MCP tools accept and ignore `run_in_background` and `description` inputs
  sent by clients.
- Bundled commands end with status 141 when their output reader closes the
  pipe, matching the recorded platform behaviour.

## 0.0.1-alpha.5 — 2026-12-11

### Changed

- Alpha-lane build published with checksum-covered Windows and Linux assets.

## 0.0.1-alpha.4 — 2026-12-11

### Changed

- Alpha-lane build published with checksum-covered Windows and Linux assets.

## 0.0.1-alpha.3 — 2026-12-11

### Changed

- Alpha-lane build published with checksum-covered Windows assets.

## 0.0.1-alpha.2 — 2026-12-11

### Changed

- Alpha-lane build published with checksum-covered Windows assets.

## 0.0.1-alpha.1 — 2026-12-10

### Added

- First published alpha build with checksum-covered Windows assets.
