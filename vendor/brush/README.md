# The shell engine of lajush

These crates are [brush](https://github.com/reubeno/brush), a bash-compatible shell written in Rust by Reuben Olinsky and its contributors (MIT, see `LICENSE`), changed for lajush: they are not the published crates of the same names. Left out are brush's own program and its interactive parts.

`docs/engine.md` at the root of this repository says what differs from bash, and how the engine is checked. To check it alone:

```sh
cargo clippy --locked --manifest-path vendor/brush/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path vendor/brush/Cargo.toml
```
