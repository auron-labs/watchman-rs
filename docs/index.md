# watchman-rs docs

`watchman-rs` is a Rust workspace for a Watchman-compatible daemon, Rust
client API, Unison filesystem-monitor helper, diagnostic subcommands, and a
BSER codec crate.

## What these docs cover

- How to build and run the workspace locally.
- How daemon startup, discovery, and configuration work.
- How the `watchman` CLI behaves.
- The main public APIs exposed by `watchman` and `serde_bser`.
- Common failure modes and how to diagnose them.

## Recommended reading order

1. [Getting started](getting-started.md)
2. [Configuration](configuration.md)
3. [Architecture](architecture.md)
4. [CLI reference](cli.md)
5. [API reference](api.md)
6. [Development](development.md)
7. [Testing](testing.md)
8. [Compatibility profile](compatibility.md)
9. [Troubleshooting](troubleshooting.md)

## Project overview

The workspace contains four crates:

- `crates/watchman` → `watchman`, the daemon and diagnostics CLI.
- `crates/watchman-client` → `watchman_client`, the standalone Rust client API.
- `crates/unison-fsmonitor` → `unison-fsmonitor`, the Unison V1 helper.
- `crates/serde_bser` → BSER serialization/deserialization support.

The source of truth for behavior lives in the crate sources and workspace files, especially:

- `crates/watchman/src/*`
- `crates/watchman-client/src/*`
- `crates/serde_bser/src/*`
- `Cargo.toml`
- `mise.toml`

## Known limitations

- The repository documents `cargo build --workspace`, `cargo test --workspace`, `cargo fmt --check`, and `cargo clippy --workspace --all-targets -- -D warnings` as the primary verification commands.
- Upstream parity uses a separate ignored gate with a pinned C++ Watchman
  executable; an absent or mismatched oracle is a failure, not a successful
  skip.
- The daemon/client transport uses Unix domain sockets on Unix and named pipes on Windows; `--named-pipe-path` is accepted on Unix for CLI compatibility and ignored there.
