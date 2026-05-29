# watchman-rs

Standalone Rust workspace for a Watchman-compatible daemon, client API, diagnostic subcommands, and a BSER codec crate.

## What This Repo Includes

- `crates/watchman`: `watchman`, a standalone daemon implementation that also exposes the Rust client API.
- `crates/serde_bser`: `serde_bser`, a serde implementation of the Watchman BSER encoding.

## Why You Might Use It

- Run a Rust-native Watchman-compatible daemon locally.
- Inspect or troubleshoot a Watchman installation with `watchman audit` and `watchman rage`.
- Embed Watchman client support in a Rust application through the `watchman` crate.
- Read and write BSER payloads in Rust.

## Install

### Download a Release Archive

GitHub Releases publish prebuilt archives for supported platforms when a daemon release is cut.

### Build From Source

The workspace is pinned to stable Rust with `mise.toml`.

```sh
mise exec -- cargo build --workspace
```

If you do not use `mise`, install stable Rust and run:

```sh
cargo build --workspace
```

### Install `watchman`

```sh
cargo install --path crates/watchman
```

## Quick Start

### Start the Daemon

`watchman` currently requires an explicit Unix socket path.

```sh
watchman --foreground --unix-listener-path=/tmp/watchman-rs.sock
```

Optional paths:

- `--logfile=/path/to/watchman.log`
- `--statefile=/path/to/state.json`
- `--pidfile=/path/to/watchman.pid`

### Run an Audit

`watchman audit` compares the filesystem against Watchman's view of a repository root.

```sh
watchman audit /path/to/repo
```

### Collect Diagnostics

```sh
watchman rage
```

## Configuration

- `watchman` currently requires `--unix-listener-path=...` on startup.
- `watchman` includes `audit` and `rage` subcommands in the same crate as the daemon and client API.
- `watchman::Connector` uses `WATCHMAN_SOCK` first. If it is unset, it falls back to `watchman --output-encoding bser-v2 get-sockname`.
- Server root detection defaults to `.watchmanconfig`, `.hg`, `.git`, and `.svn`.

## Troubleshooting

- If the daemon fails to start, confirm that the parent directory for `--unix-listener-path` already exists and is writable.
- If `watchman` subcommands connect to the wrong instance, set `WATCHMAN_SOCK` explicitly before running commands.
- If root resolution fails in tests or local experiments, create a `.watchmanconfig` file in the repository root you want to watch.

## Development

Build and test the workspace with the same commands used by CI:

```sh
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
```
