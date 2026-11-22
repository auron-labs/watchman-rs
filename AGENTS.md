# Working in watchman-rs

This workspace implements a Watchman-compatible daemon, a standalone Rust
client, a BSER codec, and the separate `unison-fsmonitor` executable.

## Read for the task

Use the relevant references below; routine changes do not require reading
every document.

| Task | Reference |
| --- | --- |
| Crate boundaries or runtime flow | [Architecture](docs/architecture.md) |
| Protocol, capabilities, configuration compatibility, or persistence | [Compatibility boundary](docs/compatibility.md) and [machine-readable profile](docs/compatibility-profile.json) |
| CLI or configuration behavior | [CLI](docs/cli.md) and [configuration](docs/configuration.md) |
| Rust client API | [API guide](docs/api.md) and [client examples](crates/watchman-client/examples) |
| Tests, native watchers, parity, or real Unison acceptance | [Testing](docs/testing.md) and [CI workflow](.github/workflows/rust.yml) |
| Git, Jest, Django, Metro, or Mercurial integration | [Downstream sandbox guide](docs/downstream-sandbox-plan.md), including its local runner check and separate Boat VM workflow |
| Packaging or releases | [Development](docs/development.md), [release workflow](.github/workflows/release.yaml), and [archive configuration](.goreleaser.yaml) |

`.scratch/` contains historical assessments, ticket evidence, and proposed
follow-up plans. Consult it when the task references that work; verify status
claims against current source and tests. `.scratch/STATE.md` is generated and
must not be edited manually.

## Preserve these boundaries

- Keep the dependency direction: `watchman-client` depends on `serde_bser`;
  `watchman` and `unison-fsmonitor` depend on `watchman-client`. New client code
  belongs in `watchman-client`; preserve the compatibility re-exports in
  [the daemon library](crates/watchman/src/lib.rs).
- Keep `PROTOCOL_VERSION` separate from the Rust package version. Consumers
  use the wire version for legacy compatibility checks; a crate release is
  not a reason to change it.
- For wire-format changes, preserve byte paths and response shapes. Use the
  [protocol corpus](tests/protocol-corpus/README.md) and existing framing tests;
  its fixed frames come from the format specification, so generating expected
  bytes with the serializer under test would remove that independent check.
- Update the relevant public docs when behavior changes. Compatibility claims
  must match the profile and executed evidence; configured CI jobs or skipped
  tests alone do not establish qualification.

## Reuse before adding

| Need | Use |
| --- | --- |
| Atomic file write | `persistence::write_file_atomically` (`crates/watchman/src/persistence.rs`) |
| Path to and from bytes | `unison_fsmonitor::path_codec::{path_to_bytes, path_from_bytes}`; in the daemon, `protocol_value::{path_from_bytes, byte_string_value, path_value}` |
| Nearest existing ancestor | `Path::ancestors` |
| VCS marker directories | `config::VCS_DIRS` |
| Default socket path | `daemon::default_socket_path` |
| BSER capability bits, opcodes, magic, versions | the `BSER_*` constants exported by `serde_bser` |
| Diagnostic redaction | `redact_*` in `crates/watchman/src/diag.rs` |
| Watcher names, `auto` resolution, notify failure reasons | `watcher::{INOTIFY, FSEVENTS, default_watcher, known_watcher_names, is_notify_failure_reason}` |
| Temporary directories in tests | `tempfile` (short `wm-` prefix when a Unix socket path lives inside) |
| Environment and global-config guards, temp dirs, `wait_until`/`wait_for_socket`, daemon and git fixtures, fake `watchman` CLI and daemon in tests | `crates/watchman/tests/common/` (`mod common;`) for integration tests; `watchman::test_support` for unit tests |
| Hex fixtures in tests | `watchman_client::test_support::decode_hex_fixture` |
| Mutex/RwLock acquisition in the daemon (poison is fatal) | `crate::sync::{lock, read, write}` (`crates/watchman/src/sync.rs`) |
| Test-only `unwrap`/`expect`/`panic` in integration-test helpers | start the test crate with `#![cfg(test)]` so `clippy.toml`'s test allowances apply |

## Validate the change

Run commands from the repository root with Rust 1.100 or newer (`mise.toml`
pins 1.100.0). If using `mise`, prefix Cargo commands with `mise exec --`.

During Rust development, start with the affected package and test target, for
example:

```sh
cargo test --locked -p watchman-client --test framing
```

For the complete local Rust gate, use the
[clean-checkout commands](docs/testing.md#clean-checkout-gate), maintained
alongside [CI](.github/workflows/rust.yml).

- Build the workspace before process tests after changing the daemon or helper.
  The Unison test helper reuses an existing daemon binary and builds it only
  when missing, so `cargo test -p unison-fsmonitor` alone can use stale code.
- Tests that mutate process environment need serialization and restoration.
  Reuse `env_lock_guard` and `EnvVarGuard` in
  [daemon test support](crates/watchman/tests/common/mod.rs), or the local suite's
  existing locking pattern; retain `--test-threads=1` for process suites.
- Use isolated roots, sockets, and state paths for daemon tests. Root-discovery
  fixtures need their own `.watchmanconfig`. Reuse the
  [Unison process fixtures](crates/unison-fsmonitor/tests/common/mod.rs) for
  helper tests; they own their endpoints and clean up child processes.
- Parity and real-Unison acceptance are separate, ignored suites. Follow
  [testing setup](docs/testing.md) when those behaviors change. For parity,
  use `scripts/run-compatibility-parity.sh` with the pinned oracle and consumers;
  it enforces the scenario set and one semantic attempt. Record missing
  prerequisites as unrun checks.
- For documentation-only changes, verify links and commands against source and
  run `git diff --check`; Rust builds and tests are unnecessary unless executable
  examples changed. Report checks actually run and any remaining limitations.
