# Development

## Local workflow

The workspace is pinned to stable Rust in `mise.toml`:

```toml
[tools]
rust = "stable"
```

Recommended build loop:

```sh
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --workspace --all-targets -- -D warnings
```

Without `mise`, run the same `cargo` commands directly.

## Repository layout

- `crates/watchman/` — daemon implementation and diagnostics CLI
- `crates/watchman-client/` — standalone Rust client API
- `crates/unison-fsmonitor/` — Unison V1 helper with Watchman and native backends
- `crates/serde_bser/` — BSER codec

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

## What is and is not documented

- The repository documents build, test, formatting, lint, and parity-check commands.
- The Rust-vs-upstream parity suite is intentionally isolated behind
  `--ignored`; use `scripts/run-compatibility-parity.sh` so the pinned oracle,
  one-attempt semantic policy, and required-scenario gate are applied. See
  [`compatibility.md`](compatibility.md) for the bounded claim.
- If you add a new developer workflow, update this folder and the relevant crate source so the docs stay grounded.
