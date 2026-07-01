## Workspace

- Rust workspace with 2 default members: `crates/watchman` (`watchman` daemon plus Rust client API and diagnostic subcommands) and `crates/serde_bser`.
- `mise.toml` pins the repo to Rust `stable`; prefer `mise exec -- cargo ...` if you need the repo toolchain explicitly.
- Preserve the ambient Rust compiler cache configuration when running Rust commands. If `RUSTC_WRAPPER` is set, keep it; do not clear it with `env RUSTC_WRAPPER=`. In this workspace, prefer using `sccache` when available.

## Verified Commands

- CI only verifies two workspace commands on both Linux and macOS: `cargo build --workspace` then `cargo test --workspace`.
- Focused package checks use normal Cargo scoping, for example: `cargo test -p watchman --test linux_watcher` or `cargo test -p watchman --test rust_daemon_phase1`.

## Planning Files

- When present, treat `.planning/PRD.md` as the planning requirements source and `TODO.md` as the lightweight queue/status tracker.
- Use `.planning/TODO-TRACE.md` to map requirements to task IDs and unresolved decisions.
- Detailed task briefs live in `.planning/todos/`; read the active brief before implementation work.
- Keep planning updates scoped to the active parity or feature effort. Do not rewrite planning artifacts unrelated to the current task.

## Entry Points

- `watchman` starts in `crates/watchman/src/main.rs`; it runs in-process with `--foreground` and otherwise double-forks into the background.
- The daemon argument parser is custom in `crates/watchman/src/args.rs`, not Clap: `--unix-listener-path=...` is optional and defaults to the per-user runtime socket (`$XDG_RUNTIME_DIR/watchman-<euid>.sock`); `--logfile=...`, `--statefile=...`, and `--pidfile=...` are also optional.
- `watchman` also exposes `audit` and `rage` subcommands from `crates/watchman/src/main.rs`.

## Watchman-Specific Behavior

- `watchman::Connector` uses `WATCHMAN_SOCK` first; if unset, it shells out to `watchman --output-encoding bser-v2 get-sockname` to discover the socket.
- Server root detection defaults to `['.watchmanconfig', '.hg', '.git', '.svn']` in `crates/watchman/src/config.rs`; integration-style tests usually create `.watchmanconfig` before watching a temp root.
- Platform watcher expectations are explicit in tests: Linux paths should report `inotify`, macOS paths should report `fsevents`.

## Test Gotchas

- Many server and client tests mutate process environment (`WATCHMAN_SOCK`, `WATCHMAN_RUST_EXIT_AFTER_BIND`); follow the existing locking pattern (`crates/watchman/tests/common.rs` or local `env_lock()` helpers) when adding env-sensitive tests.
- `WATCHMAN_RUST_EXIT_AFTER_BIND=1` is a test-only hook in `crates/watchman/src/daemon.rs` that exits immediately after binding the socket.

## Release Boundary

- `release-please` tracks the two workspace crates through `release-please-config.json` and `.release-please-manifest.json`, using the `cargo-workspace` plugin for local dependency version updates.
- Binary packaging is still anchored to `crates/watchman`: the daemon keeps the existing unprefixed `v...` tag series, `.github/workflows/release.yaml` only runs `goreleaser` when the daemon crate releases, and `.goreleaser.yaml` publishes the `watchman` binary via `cargo zigbuild` for Linux and macOS targets.
