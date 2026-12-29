# Development

## Local workflow

Use Rust 1.100 or newer (the crates' `rust-version`); [`mise.toml`](../mise.toml)
pins Rust 1.100.0.
Build from the repository root:

```sh
mise exec -- cargo build --locked --workspace
```

Without `mise`, run the same `cargo` command directly.

`mise run setup` fetches the locked dependencies and installs the Git hooks.
The other tasks are:

| Task | Purpose |
| --- | --- |
| `mise run build` | Build the workspace |
| `mise run run -- <args>` | Run `watchman` from source |
| `mise run test` | Build the workspace and run its tests serially |
| `mise run check` | Run every lint and format check |
| `mise run fix` | Apply automatic lint and format fixes |
| `mise run build-local` | Install release builds of both binaries into `~/.local/bin` |

`check` and `fix` look up action releases on GitHub; set `GITHUB_TOKEN` if they
hit its rate limit.

Use the [testing guide](testing.md#clean-checkout-gate) for formatting, lint,
tests, and acceptance gates. See [Architecture](architecture.md) for crate
boundaries.

## Release workflow

The [release workflow](../.github/workflows/release.yaml) calls
[`auron-labs/release-actions`](https://github.com/auron-labs/release-actions).
`release-please` keeps one release pull request for the whole workspace: every
crate shares one version and each release has one `v<version>` tag. Merging that
pull request creates a draft release, which GoReleaser fills. The workflow then
verifies the draft's archives, publishes it, and updates the Homebrew formula.

It uses two repository secrets:

- `SENTRY_DSN` is compiled into the release binaries for error reporting.
  Builds without it, including every build from source, send nothing.
- `HOMEBREW_TAP_GITHUB_TOKEN` can write the contents of
  `aaronflorey/homebrew-tap`.

Binary packaging builds both `watchman` and `unison-fsmonitor` for Linux
x86_64, macOS x86_64, and macOS arm64. Archives include both executables and
the license under one `watchman_<version>_<platform>_<arch>` directory, and
the Homebrew formula installs both. They are `tar.gz` assets accompanied by
`checksums.txt`; the release workflow verifies the exact archives before
publishing them or updating the formula. Windows is built and tested in the
workspace but has no release artifact yet. Only the latest release is
supported.

No crate is published to crates.io by automation.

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
