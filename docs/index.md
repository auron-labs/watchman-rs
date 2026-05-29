# watchman-rs docs

`watchman-rs` is a Rust workspace for a Watchman-compatible daemon, diagnostic subcommands, and a BSER codec crate.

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
8. [Troubleshooting](troubleshooting.md)

## Project overview

The workspace contains two crates:

- `crates/watchman` → `watchman`, the daemon and Rust client API.
- `crates/serde_bser` → BSER serialization/deserialization support.

The source of truth for behavior lives in the crate sources and workspace files, especially:

- `crates/watchman/src/*`
- `crates/serde_bser/src/*`
- `Cargo.toml`
- `mise.toml`

## Known limitations

- The repository documents `cargo build --workspace` and `cargo test --workspace` as the primary verification commands.
- No dedicated lint or typecheck command is documented in source.
- `crates/watchman/src/args.rs` parses `--named-pipe-path`, but no consumer was found in `src/`; do not rely on it as documented runtime behavior.
