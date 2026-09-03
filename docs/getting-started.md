# Getting started

## Prerequisites

- Stable Rust.
- `cargo`.
- Optional: `mise`, which pins this repo to Rust `stable` via `mise.toml`.

The daemon and client use Unix domain sockets on Unix and named pipes on Windows. `watchman_client::Connector` falls back to `watchman --output-encoding bser-v2 get-sockname`, and the same Rust `watchman` binary now serves that discovery flow once a daemon has published its endpoint.

## Install and build

If you want a released binary instead of building from source, the release workflow publishes `watchman` archives and a Homebrew formula from `.goreleaser.yaml` into `aaronflorey/homebrew-tap`.

If you want the binaries on your `PATH` from this checkout, install them with Cargo:

```sh
cargo install --path crates/watchman
cargo install --path crates/unison-fsmonitor
```

If you just want to build the workspace locally:

From the repository root:

```sh
mise exec -- cargo build --workspace
```

Without `mise`:

```sh
cargo build --workspace
```

## First successful run

Start the daemon in the foreground. Without `--unix-listener-path`, it binds the default per-user runtime socket (`$XDG_RUNTIME_DIR/watchman-<euid>.sock`):

```sh
watchman --foreground
```

To use an explicit socket path instead, pass `--unix-listener-path`:

```sh
watchman --foreground --unix-listener-path=/tmp/watchman-rs.sock
```

In another shell, point client commands at that socket:

```sh
watchman audit --socket=/tmp/watchman-rs.sock /path/to/repo
```

`watchman diag --socket=/tmp/watchman-rs.sock` collects shareable diagnostics
from the same binary as the daemon. For request-style compatibility commands
such as `watchman get-sockname`, the client will reuse that published socket
path and auto-spawn a background daemon if discovery is missing unless
`--no-spawn` is passed.

## Use with Unison

Install `unison-fsmonitor` on every machine where Unison hosts a local
replica. Put it beside `unison` or on `PATH`; Unison falls back from a
versioned helper name to the generic `unison-fsmonitor` binary.

The helper writes only V1 protocol messages to stdout and diagnostics to
stderr. Its first `START` prefers Watchman (`WATCHMAN_SOCK`,
`UNISON_FSMONITOR_WATCHMAN`, sibling `watchman`, then `PATH`) and falls back
to native recursive notifications only before a backend is active. Set
`UNISON_FSMONITOR_BACKEND=watchman` or `notify` to require a backend.

For a bounded verification, run
`unison /path/to/a /path/to/b -batch -repeat watch`, modify a file, and
confirm it synchronizes without restarting Unison.

## Verify the setup

Run the workspace checks used by CI:

```sh
mise exec -- cargo test --workspace
```

If you are not using `mise`:

```sh
cargo test --workspace
```

## Common next steps

- Read [Configuration](configuration.md) before changing startup or root-admission behavior.
- Read [CLI reference](cli.md) if you want to use `watchman audit` or `watchman diag` directly.
- Read [API reference](api.md) if you want to embed the client or BSER crate in another Rust project.
