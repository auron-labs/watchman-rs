# Architecture

## Workspace layout

The workspace in `Cargo.toml` contains three members:

- `crates/watchman` → `watchman`
- `crates/watchman-client` → `watchman_client`
- `crates/serde_bser` → `serde_bser`

## Runtime flow

### Daemon

`crates/watchman/src/main.rs` parses `Args`, then either:

- runs in the foreground with `run_foreground(...)`, or
- double-forks with `spawn_background(...)`.

The daemon:

- binds the resolved Unix socket path on Unix, defaulting to the runtime socket path when `--unix-listener-path` is omitted, or a named pipe on Windows;
- optionally writes logs, state, and PID files;
- restores persisted protocol state if a state file was supplied;
- serves client requests over the socket.

### Client

The `watchman-client` crate wraps the Watchman protocol in an async API:

- `Connector` handles discovery.
- `Client` sends requests and receives responses.
- `query_result_type!` and `fields::*` give typed query results.

### Diagnostics

`watchman` also includes diagnostic subcommands over the shared client and filesystem flows:

- `audit` compares Watchman output with the filesystem.
- `rage` collects diagnostic information from a running Watchman installation.

### BSER

`serde_bser` provides serialization and deserialization helpers used by both the daemon and client.

## Boundary notes

- The daemon protocol and configuration live primarily under `crates/watchman/src/`.
- The `watchman-client` crate can be embedded into other Rust applications; `watchman` temporarily re-exports it for compatibility.
- Release automation is separate from runtime behavior and is driven by `.github/workflows/release.yaml`, `release-please-config.json`, and `.goreleaser.yaml`.
