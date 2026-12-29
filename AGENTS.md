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
  `watchman` and `unison-fsmonitor` depend on `watchman-client` and
  `error-reporting`; the client library never reports errors itself. New client code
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
| Atomic file write | `atomic_file::write_file_atomically` (`crates/watchman/src/atomic_file.rs`) |
| Path to and from bytes | `unison-fsmonitor`'s `monitor::{argument_path, unison_path_bytes}` (Unison's `/`-joined relative paths); in the daemon, `wire_value::{path_to_bytes, byte_string_value, path_value}`; bytes to a daemon path: `PathBuf::try_from(serde_bser::bytestring::ByteString)` |
| Root-relative paths: inside-the-root test, client-supplied `relative_root`, macOS `/private/var` aliasing | `root_relative::{relative_to_root, stays_inside, normalize_lexically, normalize_relative_root, prefer_private_var}` (its module comment states the backslash policy; `normalize_lexically` is the one `.`/`..` resolver, and a `..` that climbs above the start is an escape) |
| Clock strings (`c:...`, `n:<cursor>`), `since` resolution, named cursors | `view::clock` (`parse_clock`, `render_clock`, `ClockState::resolve_since`) |
| File-type letters (`f`, `d`, `l`, ...) | `pdu::FileType` (`Display` and `TryFrom<String>`); the query engine rejects `?` as a type term |
| Glob matching | `query::glob::GlobMatcher` (a port of upstream `wildmatch.c`; `matches_generated` for the glob generator, `matches_term` for `match`/`imatch`) |
| Nearest existing ancestor | `Path::ancestors` |
| VCS marker directories | `config::VCS_DIRS` |
| Default socket path | `daemon::default_socket_path` |
| Request framing, request decoding, envelope encoding | `wire_codec::{split_frame, decode_request, decode_envelope, encode_envelope}` (the daemon and the CLI request client) |
| BSER capability bits, opcodes, magic, versions | the `BSER_*` constants exported by `serde_bser` |
| Splitting BSER frames off a byte stream, size limits | `serde_bser::frame::{complete_frame_len, FrameHeader, Limits}` |
| Diagnostic redaction | `redact_*` in `crates/watchman/src/cli/diag.rs`; local paths with `error_reporting::redact_paths` |
| Reporting a fatal error or panic to Sentry | `error_reporting::{init, capture}` |
| Watcher names, `auto` resolution, backend selection, notify failure reasons | `watcher::{WatcherKind, default_watcher, known_watcher_names, is_notify_failure_reason}` (`WatcherKind::platform_default`, `name`, `from_name`) |
| Temp dirs (`tempdir`, `temp_root`, `subdir`, `marked_dir`), `wait_until`/`wait_for_socket`/`connect_unix_stream`, `env_lock` + `EnvVarGuard`, `write_executable`, scripted `watchman` CLI (`FakeCli`), fake BSER daemon (`spawn_fake_daemon`) | the dev-only `test-support` crate (`crates/test-support`); a dev-dependency of `watchman`, `watchman-client` and `unison-fsmonitor`, shared by unit and integration tests |
| Daemon-specific fixtures: `Daemon`, `ForegroundDaemon`, `RunningDaemon`, in-process state server, `GlobalConfig`, git fixtures, `output_within` | `crates/watchman/tests/common/` (`mod common;`) |
| Driving a daemonless `ProtocolState` with exact change sets | `ProtocolState::apply_watcher_outcome` (feature `test-hooks`, enabled by the package's own dev-dependency) |
| Connecting a client to a daemon endpoint (Unix socket or Windows named pipe) | `watchman_client::connect_endpoint` |
| Running a child process with a deadline | the `process_control` crate (`ChildExt::controlled_with_output().time_limit`), as in `scm::command` and `common::output_within` |
| Reading BSER frames and `with_global_config` in integration tests | `common::{read_bser_frame, with_global_config}` (`crates/watchman/tests/common/`) |
| Hex fixtures in tests | `hex::decode` (dev-dependency), trimming the fixture text; split frames with `serde_bser::frame::complete_frame_len` |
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
  Hold `test_support::env_lock()` and scope changes with
  `test_support::EnvVarGuard` (re-exported by
  [daemon test support](crates/watchman/tests/common/mod.rs)); one lock serves
  every test binary, so process-global state such as logging and poison is
  covered too. Retain `--test-threads=1` for process suites. Run daemons as
  child processes (`ForegroundDaemon`, `Daemon::start`), not in the test process.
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
