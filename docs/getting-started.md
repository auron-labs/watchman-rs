# Getting started

## Prerequisites

- Stable Rust.
- `cargo`.
- Optional: `mise`, which pins this repo to Rust `stable` via `mise.toml`.

The currently supported daemon/client transport is Unix domain sockets. If you want `watchman audit` or `watchman rage` to discover a server without setting `WATCHMAN_SOCK` or `--socket`, you also need a compatible `watchman` CLI on `PATH` because the client falls back to `watchman --output-encoding bser-v2 get-sockname`.

## Install and build

If you want a released binary instead of building from source, the release workflow publishes `watchman` archives and a Homebrew formula from `.goreleaser.yaml` into `aaronflorey/homebrew-tap`.

If you want the binaries on your `PATH` from this checkout, install them with Cargo:

```sh
cargo install --path crates/watchman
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

Start the daemon with an explicit Unix socket path:

```sh
watchman --foreground --unix-listener-path=/tmp/watchman-rs.sock
```

In another shell, point client commands at that socket:

```sh
watchman audit --socket=/tmp/watchman-rs.sock /path/to/repo
```

`watchman rage --socket=/tmp/watchman-rs.sock` is available for diagnostics from the same binary as the daemon.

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
- Read [CLI reference](cli.md) if you want to use `watchman audit` or `watchman rage` directly.
- Read [API reference](api.md) if you want to embed the client or BSER crate in another Rust project.
