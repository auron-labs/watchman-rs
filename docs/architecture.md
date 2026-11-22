# Architecture

## Workspace layout

The workspace in `Cargo.toml` contains four members:

- `crates/watchman` → `watchman`
- `crates/watchman-client` → `watchman_client`
- `crates/unison-fsmonitor` → `unison-fsmonitor`
- `crates/serde_bser` → `serde_bser`

## Runtime flow

### Daemon

`crates/watchman/src/main.rs` parses the command line with the clap `Cli` in
`crates/watchman/src/args.rs` (daemon flags and the `audit`, `diag`, and `rage`
subcommands). When that grammar rejects the arguments, it falls back to
`parse_compat_invocation(...)` for client requests
(`watchman [OPTIONS] COMMAND [ARGS...]`). For daemon startup, it then either:

- runs in the foreground with `run_foreground(...)` (`--foreground` or
  `--inetd`), or
- double-forks with `spawn_background(...)`, which request-mode auto-spawn
  also uses when no daemon is reachable.

The daemon:

- binds the resolved Unix socket path on Unix, defaulting to the runtime socket path when `--unix-listener-path` is omitted, or a named pipe on Windows;
- writes to a configured logfile, with Unix background mode deriving a default
  from the selected statefile (or listener when state saving is disabled), and
  optionally writes a PID file;
- restores watched roots and trigger registrations from the selected statefile,
  unless `--no-save-state` is used;
- serves client requests over the socket.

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
