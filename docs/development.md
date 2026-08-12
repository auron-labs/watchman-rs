# Development

## Local workflow

The workspace is pinned to stable Rust in `mise.toml`:

```toml
[tools]
rust = "stable"
```

Recommended build loop:

```sh
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --workspace --all-targets -- -D warnings
```

Without `mise`, run the same `cargo` commands directly.

## Repository layout

- `crates/watchman/` — daemon implementation and diagnostics CLI
- `crates/watchman-client/` — standalone Rust client API
- `crates/serde_bser/` — BSER codec

## Release workflow

`release-please` tracks the workspace crates through the manifest config and uses the `cargo-workspace` plugin to keep local crate versions in sync when a dependency bump requires it.

Binary packaging is still anchored to `crates/watchman`. The daemon keeps the existing unprefixed `v...` tag series, and when a daemon release is cut the workflow installs `cargo-zigbuild`, uses `zig`, computes `WATCHMAN_BUILDINFO` from the release tag plus the checked-out commit SHA, and runs `goreleaser` with `.goreleaser.yaml` to publish release archives and the Homebrew tap in `aaronflorey/homebrew-tap`.

`crates/serde_bser` gets its own `release-please` tag and GitHub release but is not published to crates.io by automation.

## What is and is not documented

- The repository documents build, test, formatting, lint, and parity-check commands.
- The Rust-vs-upstream parity smoke test is intentionally isolated behind `--ignored` and has its own CI job because it requires an installed C++ Watchman binary.
- If you add a new developer workflow, update this folder and the relevant crate source so the docs stay grounded.
