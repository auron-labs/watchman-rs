# Architecture

## Workspace layout

The workspace in `Cargo.toml` contains six members:

- `crates/watchman` → `watchman`
- `crates/watchman-client` → `watchman_client`
- `crates/unison-fsmonitor` → `unison-fsmonitor`
- `crates/serde_bser` → `serde_bser`
- `crates/error-reporting` → `error-reporting` (unpublished Sentry setup for the two binaries, and local path redaction)
- `crates/test-support` → `test-support` (unpublished test fixtures, dev-dependency only)

## Runtime flow

### Daemon

`crates/watchman/src/main.rs` parses the command line with the one clap `Cli`
in `crates/watchman/src/cli/args.rs` (daemon flags, client request flags, and
the `audit`, `diag`, and `rage` subcommands) and dispatches. A request
(`watchman [OPTIONS] COMMAND [ARGS...]`) runs in `cli/request.rs`; `--foreground`
or `--inetd` runs the daemon with `run_foreground(...)`. A request that finds no
daemon starts one with `spawn_background(...)`, which re-executes this binary
with `--foreground` instead of forking; the launcher waits for the daemon to
report that it is serving.

The daemon:

- binds the resolved Unix socket path on Unix, defaulting to the runtime socket path when `--unix-listener-path` is omitted, or a named pipe on Windows;
- writes to a configured logfile, with Unix background mode deriving a default
  from the selected statefile (or listener when state saving is disabled), and
  optionally writes a PID file;
- restores watched roots and trigger registrations from the selected statefile,
  unless `--no-save-state` is used;
- serves client requests over the socket.

The `crates/watchman/src/daemon/` module owns the process lifecycle and
transport: `options.rs` (`DaemonOptions`, what a daemon is started with, and the
`--foreground` command line that re-executes it; the CLI grammar converts into
it), `launch.rs` (foreground entry, background re-exec, pidfile lock),
`paths.rs` (runtime directory, socket, discovery file, state and log defaults),
`listener.rs` (Unix socket binding and ownership checks), `named_pipe.rs`
(Windows, on tokio named pipes), and `connection.rs` (one client connection).
Unix and Windows share one serve loop; a transport only supplies an accept source and a stream
whose reads time out so the connection can flush subscription output.

The `crates/watchman/src/protocol/` module owns command handling. `mod.rs`
holds `ProtocolState` and the one command table that drives dispatch, the
poisoned-daemon allowlist, daemonless (client-mode) support, the cookie
pre-synchronization plan and the advertised `cmd-*` capabilities; the handlers
sit beside it by family (`watch.rs`, `query.rs`, `subscriptions.rs`,
`state.rs`, `triggers.rs`, `debug.rs`, `log.rs`, `capabilities.rs`), with
`errors.rs` mapping each failure class to its wire wording once, `runtime.rs`
for polling and persistence. `crates/watchman/src/wire_value.rs` is a leaf
module under the whole crate: the byte-string carriage of JSON-shaped protocol
values and the conversion of paths to and from wire bytes. `crates/watchman/src/subscription/` owns each session's subscriptions,
asserted states and pending unilateral output; the daemon connection opens a
session by its handle and calls `ProtocolState::handle` for every request.

### Request mode

`cli/request.rs` is the one request client for Unix sockets and Windows named
pipes. It reads the request (argv, or stdin for `-j`), checks the commands that
name a root, resolves the endpoint (`--sockname` or `--named-pipe-path`, then
`WATCHMAN_SOCK`, then on Unix the discovery file and default socket, on Windows
the default pipe), spawns a daemon when nobody answers, and answers locally
when `--no-spawn` is set and the command supports it. Framing, request decoding
and envelope encoding come from `wire_codec`, the same code the daemon
serves with.

### Client

The `watchman-client` crate wraps the Watchman protocol in an async API:

- `Connector` handles discovery.
- `Client` sends requests and receives responses.
- `query_result_type!` and `fields::*` give typed query results.

### Unison helper

`unison-fsmonitor` remains a separate process because Unison discovers it by
executable name. It owns the V1 protocol state and stdout in one task, sharing
physical watches through logical-owner reference counts. It uses Watchman
subscriptions when selected, otherwise recursive native notifications.

Watch activation completes before an `OK` response. Pending changes are drained
atomically, and overflow or uncertain recovery requests a whole-replica rescan.
The selected backend stays fixed for the process lifetime; fallback happens
only during startup. See [helper configuration](configuration.md#unison-fsmonitor)
for discovery, limits, and recovery behavior.

### Diagnostics

`watchman` includes diagnostic subcommands over the shared client and filesystem flows:

- `audit` compares Watchman output with the filesystem.
- `diag` collects shareable health and failure summaries from a running Watchman
  installation without emitting raw local state.
- `rage` is a legacy entry point that redirects users to `diag`.

### BSER

`serde_bser` provides serialization and deserialization helpers used by both the daemon and client.

## Boundary notes

- The daemon protocol and configuration live primarily under `crates/watchman/src/`.
- The `watchman-client` crate can be embedded into other Rust applications; `watchman` temporarily re-exports it for compatibility.
- Release automation is separate from runtime behavior and is driven by `.github/workflows/release.yaml`, `release-please-config.json`, and `.goreleaser.yaml`.
