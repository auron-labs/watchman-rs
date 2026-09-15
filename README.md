# watchman-rs

[![License](https://img.shields.io/github/license/auron-labs/watchman-rs?style=flat-square)](LICENSE)
[![CI](https://img.shields.io/github/actions/workflow/status/auron-labs/watchman-rs/rust.yml?branch=main&style=flat-square&label=ci)](https://github.com/auron-labs/watchman-rs/actions/workflows/rust.yml)
[![Release](https://img.shields.io/github/v/release/auron-labs/watchman-rs?sort=semver&style=flat-square)](https://github.com/auron-labs/watchman-rs/releases)

`watchman-rs` is a Rust workspace for running a Watchman-compatible daemon, using a Rust client API, and working with BSER payloads.

If you are here to try the daemon locally, start with the quick start below. If you want crate-level details or deeper behavior, the `docs/` folder has the full reference set.

## What this repository is for

This repo is useful if you want to:

- run a Rust-native Watchman-compatible daemon,
- inspect a Watchman instance with `watchman audit` and `watchman diag`,
- embed Watchman client support in a Rust application, or
- read and write BSER data in Rust.

The workspace has three crates:

- `crates/watchman`: the `watchman` daemon binary and diagnostics CLI
- `crates/watchman-client`: the standalone `watchman_client` Rust client API
- `crates/unison-fsmonitor`: the `unison-fsmonitor` V1 helper for Unison
- `crates/serde_bser`: serde support for Watchman's BSER encoding

## Rust client API highlights

- `watchman_client::prelude::*` exposes the query-expression builders and typed query-result fields.
- `watchman` temporarily re-exports the same client API for existing callers; new code should depend on `watchman-client`.
- Query expressions include both the existing case-sensitive terms and the case-insensitive wrappers: `Expr::DirName`/`Expr::IDirName`, `Expr::Match`/`Expr::IMatch`, `Expr::Name`/`Expr::IName`, and `Expr::Pcre`/`Expr::IPcre`.
- Query result fields are exposed as typed wrappers for `query_result_type!`, including integer timestamp fields such as `ATimeField`, `ATimeInMillisecondsField`, `ATimeInMicrosecondsField`, `ATimeInNanosecondsField`, `MTimeInMillisecondsField`, `MTimeInMicrosecondsField`, `MTimeInNanosecondsField`, `CTimeInMillisecondsField`, `CTimeInMicrosecondsField`, and `CTimeInNanosecondsField`.
- You do not need to manually deserialize raw Watchman field names like `atime_ms` or `mtime_ns`; the provided field wrappers handle the serde mapping.

## Quick start

### 1. Choose a launch path

Supported releases are Linux x86_64 and macOS x86_64/arm64 `tar.gz` archives,
each containing `watchman`, `unison-fsmonitor`, and `LICENSE` in one top-level
directory. Only the latest release is supported. For checksum verification and
the exact archive launch steps, see [Getting started](docs/getting-started.md).

To build from a clean checkout, the repo is pinned to stable Rust with
`mise.toml`:

```sh
mise exec -- cargo build --workspace
```

Without `mise`:

```sh
cargo build --workspace
```

To install both binaries from this checkout on your `PATH`:

```sh
cargo install --path crates/watchman
cargo install --path crates/unison-fsmonitor
```

### 2. Start the daemon

`watchman` daemonizes by default on Unix. Without `--unix-listener-path`, it binds the default per-user runtime socket (`$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock`):

Use `--foreground` while first launching or troubleshooting so startup errors
and logs stay in the terminal:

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

On Unix, runtime directories and sockets are owner-only for the supported
single-user daemon mode. Group-sharing settings (`sock_access.group`,
`sock_access.others`, `sock_group`, and `secondary_sock_group`) are unsupported
and cause startup to fail.

Useful optional path overrides:

- `--logfile=/path/to/watchman.log`
- `--statefile=/path/to/state.json`
- `--pidfile=/path/to/watchman.pid`

Unless `--no-save-state` is used, the daemon saves best-effort state beside its
selected Unix listener. The default `.sock` listener uses
`$XDG_RUNTIME_DIR/watchman/watchman-<euid>.state` (or
`${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.state` when the runtime
directory is unset); a custom `/path/name.sock` listener uses
`/path/name.sock.state`.
Clean same-version restarts restore watched roots and trigger registrations.
Unusable, corrupt, unreadable, unsupported, or partial state starts
conservatively and is not overwritten for that daemon run. State is not
crash-durable, and upstream state import or byte-identical state compatibility
is not supported.

### Use with Unison

Install `unison-fsmonitor` on every machine hosting a local Unison replica,
then place it beside `unison` or on `PATH`. It speaks only the V1 helper
protocol on stdout; diagnostics are sent to stderr.

By default the helper tries Watchman when its first watch is requested, then
uses native recursive notifications if Watchman is unavailable. Set
`UNISON_FSMONITOR_BACKEND=watchman` or `notify` to require one backend, and
set `UNISON_FSMONITOR_WATCHMAN=/path/to/watchman` to select a daemon CLI. The
Watchman discovery order is `WATCHMAN_SOCK`, this explicit executable, a
sibling `watchman` binary, then `PATH`.

For a bounded local smoke check, run Unison with `-repeat watch`, edit a file,
and confirm one synchronization occurs without restarting Unison. Linux and
macOS archives include both binaries. Windows is built and tested as a
workspace platform, but no Windows release artifact is published yet.

See [Getting started](docs/getting-started.md#use-with-unison) for an archive
or checkout command that exposes the helper to Unison.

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

To collect shareable diagnostics instead:

```sh
watchman diag
```

`watchman diag` reports daemon and client health and failure summaries without
printing raw configuration, environment values, command output, state or log
contents, or full local paths.

### 4. Stop or remove it

Press Ctrl-C to stop a foreground daemon. To stop a daemonized default daemon
without starting a new one, run `watchman --no-spawn shutdown-server`. For an
explicit socket, use `WATCHMAN_SOCK=/path/to/socket watchman --no-spawn
shutdown-server`. See [Troubleshooting](docs/troubleshooting.md#stop-remove-or-downgrade)
for optional-state removal and uninstall or downgrade steps.

## A few things worth knowing up front

- On Unix, omitting `--foreground` causes a double-fork daemon launch. Use `--foreground` when you want logs and startup errors in the current terminal.
- Daemon mode and subcommand mode are separate. Do not combine daemon flags such as `--foreground` or `--unix-listener-path` with `audit` or `diag`.
- The daemon and client use Unix domain sockets on Unix and named pipes on Windows. `--named-pipe-path` is accepted on Unix for CLI compatibility and ignored there.
- `watchman_client::Connector::new()` initializes its endpoint from `WATCHMAN_SOCK` when set, and otherwise falls back to `watchman --output-encoding bser-v2 get-sockname`. Calling `unix_domain_socket` or `watchman_cli_path` on the builder overrides the corresponding default. The daemon's `audit` and `diag` subcommands expose these as `--socket` and `--watchman-cli-path`.
- Root detection defaults to `.watchmanconfig`, `.hg`, `.git`, and `.svn`.
- Configuration uses `WATCHMAN_CONFIG_FILE` (or `/etc/watchman.json`) plus root-local `.watchmanconfig`: malformed selected-global config is logged and starts empty, malformed global reloads retain the prior value, and malformed root-local JSON is ignored for that root. See [Configuration](docs/configuration.md#global-and-local-watchman-config) for source, scope, and reload details.

## Troubleshooting

- If the daemon appears to start and then disappear, pass `--foreground` once to surface startup errors in the current terminal.
- If binding the socket fails, make sure the parent directory already exists and is writable. When omitting `--unix-listener-path`, ensure `XDG_RUNTIME_DIR` points to a writable directory.
- If `audit` or `diag` talks to the wrong server, pass `--socket=/path/to/socket` or set `WATCHMAN_SOCK` explicitly. Use `--watchman-cli-path=/path/to/watchman` if fallback discovery should use a non-default CLI.
- If root resolution fails in tests or local experiments, create a `.watchmanconfig` file in the repository root you want to watch, or run `watch-project` from a directory containing one of the configured root markers.

More detailed failure modes live in [`docs/troubleshooting.md`](docs/troubleshooting.md).

## Development

Local setup and release notes live in [`docs/development.md`](docs/development.md).

The CI-backed workspace commands are:

```sh
mise exec -- cargo build --locked --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --locked --workspace --all-targets -- -D warnings
mise exec -- cargo test --locked --workspace --doc
mise exec -- cargo test --locked --workspace --tests -- --test-threads=1
```

Without `mise`, run the same `cargo` commands directly.

For upstream Watchman parity, there is also a dedicated smoke test:

```sh
WATCHMAN_CPP_BIN=/absolute/path/to/pinned/watchman \
  mise exec -- bash scripts/run-compatibility-parity.sh
```

The pinned oracle, supported boundary, and evidence rules are documented in
[`docs/compatibility.md`](docs/compatibility.md). Capability negotiation is
limited to executable paths in that profile; unsupported optional capabilities
are documented there.

The required parity job also installs the pinned Python, Node, and Rust
Watchman client fixtures under `tests/compatibility-consumers/`; they are
process-level evidence against both isolated daemons, not runtime dependencies.

## Documentation

Start here if you want more detail:

- [`docs/getting-started.md`](docs/getting-started.md)
- [`docs/configuration.md`](docs/configuration.md)
- [`docs/cli.md`](docs/cli.md)
- [`docs/api.md`](docs/api.md)
- [`docs/troubleshooting.md`](docs/troubleshooting.md)
