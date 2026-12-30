# Getting started

## Supported platforms and prerequisites

- The latest release only is supported. Release archives are published for
  Linux x86_64, macOS x86_64, and macOS arm64; Windows has no release archive.
- To build from source: `cargo` and Rust 1.100 or newer (the crates'
  `rust-version`).
- Optional: `mise`, which pins this repo to Rust 1.100.0 via `mise.toml`.

The daemon and client use Unix domain sockets on Unix and named pipes on Windows. `watchman_client::Connector` falls back to `watchman --output-encoding bser-v2 get-sockname`, and the same Rust `watchman` binary now serves that discovery flow once a daemon has published its endpoint.

## Install with Homebrew

```sh
brew install aaronflorey/tap/watchman
```

The formula installs both `watchman` and `unison-fsmonitor`.

## Install and build from a checkout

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

## Launch from a verified release archive

Download the matching `tar.gz` asset and `checksums.txt` from the [latest
GitHub release](https://github.com/aaronflorey/watchman-rs/releases/latest).
Archives are named `watchman_<version>_linux_x86_64.tar.gz`,
`watchman_<version>_macos_x86_64.tar.gz`, or
`watchman_<version>_macos_arm64.tar.gz`. They unpack to a directory of the
same name containing `watchman`, `unison-fsmonitor`, and `LICENSE`.

Verify the selected archive before unpacking it (replace the example version
and platform):

```sh
archive=watchman_1.2.3_linux_x86_64.tar.gz
grep "  $archive$" checksums.txt | shasum -a 256 -c -
tar -xzf "$archive"
cd "${archive%.tar.gz}"
```

Run `./watchman` and `./unison-fsmonitor` from that directory; substitute
`./watchman` for `watchman` in the commands below. Do not mix binaries from
different releases; only the latest release receives support.

## First successful run

Start the daemon in the foreground. Without `--unix-listener-path`, it binds
the default per-user runtime socket
(`$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock`, or
`${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.sock` when
`XDG_RUNTIME_DIR` is unset):

```sh
watchman --foreground
```

For an archive, run `./watchman --foreground`. This is a foreground command:
use Ctrl-C to stop it. `watchman` without `--foreground` uses compatibility
request mode and starts a background daemon when none is discoverable.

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

For an archive, keep both packaged binaries together and expose the helper to
Unison while forcing the exercised Watchman backend:

```sh
UNISON_FSMONITOR_BACKEND=watchman PATH="$PWD:$PATH" \
  unison /path/to/a /path/to/b -batch -repeat watch
```

For a bounded verification, run
`unison /path/to/a /path/to/b -batch -repeat watch`, modify a file, and
confirm it synchronizes without restarting Unison.

## Verify the setup

For a source checkout, run the
[clean-checkout gate](testing.md#clean-checkout-gate). It includes the build,
formatting, lint, doctests, and serialized workspace tests used by CI.

## Common next steps

- Read [Configuration](configuration.md) before changing startup or root-admission behavior.
- Read [CLI reference](cli.md) if you want to use `watchman audit` or `watchman diag` directly.
- Read [API reference](api.md) if you want to embed the client or BSER crate in another Rust project.
- Read [Troubleshooting](troubleshooting.md) to stop a daemon, remove optional
  state, or uninstall or replace a release.
