# watchman-rs

[![License](https://img.shields.io/github/license/auron-labs/watchman-rs?style=flat-square)](LICENSE)
[![CI](https://img.shields.io/github/actions/workflow/status/auron-labs/watchman-rs/rust.yml?branch=main&style=flat-square&label=ci)](https://github.com/auron-labs/watchman-rs/actions/workflows/rust.yml)
[![Release](https://img.shields.io/github/v/release/auron-labs/watchman-rs?sort=semver&style=flat-square)](https://github.com/auron-labs/watchman-rs/releases)

`watchman-rs` is a Rust workspace for running a Watchman-compatible daemon, using a Rust client API, and working with BSER payloads.

If you are here to try the daemon locally, start with the quick start below. If you want crate-level details or deeper behavior, the `docs/` folder has the full reference set.

## What this repository is for

This repo is useful if you want to:

- run a Rust-native Watchman-compatible daemon,
- inspect a Watchman instance with `watchman audit` and `watchman rage`,
- embed Watchman client support in a Rust application, or
- read and write BSER data in Rust.

The workspace has two crates:

- `crates/watchman`: the `watchman` daemon binary and Rust client API
- `crates/serde_bser`: serde support for Watchman's BSER encoding

## Rust client API highlights

- `watchman::prelude::*` re-exports the query-expression builders and typed query-result fields.
- Query expressions include both the existing case-sensitive terms and the case-insensitive wrappers: `Expr::DirName`/`Expr::IDirName`, `Expr::Match`/`Expr::IMatch`, `Expr::Name`/`Expr::IName`, and `Expr::Pcre`/`Expr::IPcre`.
- Query result fields are exposed as typed wrappers for `query_result_type!`, including integer timestamp fields such as `ATimeField`, `ATimeInMillisecondsField`, `ATimeInMicrosecondsField`, `ATimeInNanosecondsField`, `MTimeInMillisecondsField`, `MTimeInMicrosecondsField`, `MTimeInNanosecondsField`, `CTimeInMillisecondsField`, `CTimeInMicrosecondsField`, and `CTimeInNanosecondsField`.
- You do not need to manually deserialize raw Watchman field names like `atime_ms` or `mtime_ns`; the provided field wrappers handle the serde mapping.

## Quick start

### 1. Build or install `watchman`

If you want a released binary, the release workflow publishes archives and a Homebrew formula through `aaronflorey/homebrew-tap`.

If you want to build from this checkout, the repo is pinned to stable Rust with `mise.toml`:

```sh
mise exec -- cargo build --workspace
```

Without `mise`:

```sh
cargo build --workspace
```

If you want the binary on your `PATH` from this checkout:

```sh
cargo install --path crates/watchman
```

### 2. Start the daemon

`watchman` daemonizes by default on Unix. Without `--unix-listener-path`, it binds the default per-user runtime socket (`$XDG_RUNTIME_DIR/watchman-<euid>.sock`):

```sh
watchman --foreground
```

To use an explicit socket path with a pidfile and logfile:

```sh
watchman \
  --unix-listener-path=/tmp/watchman-rs.sock \
  --pidfile=/tmp/watchman-rs.pid \
  --logfile=/tmp/watchman-rs.log
```

Useful optional paths:

- `--logfile=/path/to/watchman.log`
- `--statefile=/path/to/state.json`
- `--pidfile=/path/to/watchman.pid`

### 3. Talk to that daemon

If you started the daemon with the default socket, client commands discover it automatically:

```sh
watchman audit /path/to/repo
```

If you used an explicit `--unix-listener-path`, point client commands at that socket:

```sh
WATCHMAN_SOCK=/tmp/watchman-rs.sock watchman audit /path/to/repo
```

`watchman audit` compares the filesystem against Watchman's view of a repository root.

To collect diagnostics instead:

```sh
watchman rage
```

## A few things worth knowing up front

- On Unix, omitting `--foreground` causes a double-fork daemon launch. Use `--foreground` when you want logs and startup errors in the current terminal.
- Daemon mode and subcommand mode are separate. Do not combine daemon flags such as `--foreground` or `--unix-listener-path` with `audit` or `rage`.
- The currently supported daemon and client transport is Unix domain sockets. `--named-pipe-path` is accepted on Unix for CLI compatibility and ignored; Windows named-pipe transport is not yet implemented.
- `watchman::Connector` checks an explicit `--socket` override first, then `WATCHMAN_SOCK`. If neither is set, it falls back to `watchman --output-encoding bser-v2 get-sockname`. `audit` and `rage` also accept `--watchman-cli-path` to override that fallback binary.
- Root detection defaults to `.watchmanconfig`, `.hg`, `.git`, and `.svn`.

## Troubleshooting

- If the daemon appears to start and then disappear, pass `--foreground` once to surface startup errors in the current terminal.
- If binding the socket fails, make sure the parent directory already exists and is writable. When omitting `--unix-listener-path`, ensure `XDG_RUNTIME_DIR` points to a writable directory.
- If `audit` or `rage` talks to the wrong server, pass `--socket=/path/to/socket` or set `WATCHMAN_SOCK` explicitly. Use `--watchman-cli-path=/path/to/watchman` if fallback discovery should use a non-default CLI.
- If root resolution fails in tests or local experiments, create a `.watchmanconfig` file in the repository root you want to watch, or run `watch-project` from a directory containing one of the configured root markers.

More detailed failure modes live in [`docs/troubleshooting.md`](docs/troubleshooting.md).

## Development

Local setup and release notes live in [`docs/development.md`](docs/development.md).

The CI-backed workspace commands are:

```sh
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --workspace --all-targets -- -D warnings
```

Without `mise`, run the same `cargo` commands directly.

For upstream Watchman parity, there is also a dedicated smoke test:

```sh
WATCHMAN_CPP_BIN="$(command -v watchman)" \
  mise exec -- cargo test -p watchman --test cpp_smoketest -- --ignored
```

## Documentation

Start here if you want more detail:

- [`docs/getting-started.md`](docs/getting-started.md)
- [`docs/configuration.md`](docs/configuration.md)
- [`docs/cli.md`](docs/cli.md)
- [`docs/api.md`](docs/api.md)
- [`docs/troubleshooting.md`](docs/troubleshooting.md)
