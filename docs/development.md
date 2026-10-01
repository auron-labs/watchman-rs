# Development

## Local workflow

Use stable Rust, as selected by [`mise.toml`](../mise.toml).
Build from the repository root:

```sh
mise exec -- cargo build --locked --workspace
```

Without `mise`, run the same `cargo` command directly.
Use the [testing guide](testing.md#clean-checkout-gate) for formatting, lint,
tests, and acceptance gates. See [Architecture](architecture.md) for crate
boundaries and [Contributing](../CONTRIBUTING.md) for pull-request expectations.

## Release workflow

`release-please` tracks the workspace crates through the manifest config and uses the `cargo-workspace` plugin to keep local crate versions in sync when a dependency bump requires it.

Binary packaging builds both `watchman` and `unison-fsmonitor` for Linux
x86_64, macOS x86_64, and macOS arm64. Archives include both executables and
the license under one `watchman_<version>_<platform>_<arch>` directory, and
the Homebrew formula installs both. They are `tar.gz` assets accompanied by
`checksums.txt`; the release workflow verifies the exact archives before
uploading them or updating the formula. Windows is built and tested in the
workspace but has no release artifact yet. Only the latest release is
supported.

`crates/serde_bser` gets its own `release-please` tag and GitHub release but is not published to crates.io by automation.

## Platform support

The transport, helper backend, CI, and artifact claims are intentionally
separate:

| Surface | Linux x86_64 | macOS x86_64/arm64 | Windows x86_64 |
| --- | --- | --- | --- |
| Daemon/client transport | Unix socket, CI tested | Unix socket, CI tested | Named pipe, CI tested |
| Native helper | CI tested | CI tested | Workspace tested |
| Watchman helper | CI + real-Unison tested | CI + real-Unison tested | Not acceptance-tested yet |
| Published archive | Yes | Yes | No |

Windows remains an explicitly non-release platform until helper Watchman and
real-Unison acceptance run there. No Windows archive is published in the
meantime.
