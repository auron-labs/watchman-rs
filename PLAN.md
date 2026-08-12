# Implementation plan: `watchman-client` and `unison-fsmonitor`

## Metadata and outcome

- Status: proposed; implementation not started
- Prepared: 2026-08-07
- Baseline commit: `5591467`
- Feasibility: feasible, with moderate implementation and integration risk
- Outcome: `unison -repeat watch` works with binaries built, tested, packaged, and installed from this workspace
- Primary release platforms: Linux x86_64, macOS x86_64, and macOS arm64
- Additional build/test platform: Windows x86_64; do not publish a Windows artifact until its complete named-pipe path passes end-to-end tests

Implement two crates in order:

1. `watchman-client`, a library-only extraction of the current client API and transports.
2. `unison-fsmonitor`, a library plus an executable of the same name, using Watchman subscriptions by preference and recursive native notifications as a startup fallback.

The helper remains a separate process because Unison discovers it by executable name and controls it over stdin/stdout. “Built into this project” therefore means one workspace, dependency graph, CI system, release process, and installation package—not one daemon executable.

The dependency graph must stay acyclic:

```text
serde_bser
    |
    v
watchman-client
    |             \
    v              v
watchman        unison-fsmonitor
                    |
                    v
              native notify backend
```

`watchman-client` must never depend on `watchman`. The daemon and helper may both depend on `watchman-client`. The daemon crate temporarily re-exports the client API so existing Rust callers have a migration window.

## Current status

### Existing capabilities

- `crates/serde_bser` supplies the serialization format used on the daemon connection.
- `crates/watchman/src/client.rs` already implements discovery, requests, typed queries, clocks, root resolution, subscriptions, and unsubscription.
- `crates/watchman/src/expr.rs`, `fields.rs`, and `pdu.rs` already define the typed client surface.
- The daemon already supplies socket discovery, project-root resolution, clocks, subscriptions, unilateral notifications, and unsubscription.
- Focused watcher and subscription paths are implemented and tested.
- Unix socket transport exists. Windows named-pipe server/client primitives exist, although the public client currently rejects Windows.
- CI already builds and tests Linux and macOS. Release packaging already produces the daemon for Linux and macOS.

### Blocking gaps

| Area | Current state | Required state |
| --- | --- | --- |
| Client boundary | Client code is inside the daemon crate | Independent client crate with no daemon dependency |
| Helper | No helper package or executable | Installable `unison-fsmonitor` V1 helper |
| Backend selection | No helper backend abstraction | Watchman first, native fallback before any watch starts |
| Protocol safety | No helper state machine | Race-free acknowledgements, checked writes, strict stdout |
| Watch lifetime | No replica/link ownership model | Opaque handles, logical owners, physical refcounts, exact `RESET` |
| Integration proof | No end-to-end watch-mode test | Direct protocol, daemon/helper, native, and real-Unison tests |
| Packaging | Only `watchman` is shipped | Both executables in archives and package installation |
| Platform claims | Windows documentation and code disagree | Explicit daemon/client/helper/artifact support matrix |
| Baseline health | Full stable gates are not currently green | Clean baseline before extraction |

### Baseline defects to fix first

- `cargo fmt --check` reports formatting differences and stable-toolchain warnings from unstable `rustfmt.toml` options.
- `cargo clippy --workspace --all-targets -- -D warnings` reports existing failures.
- `cargo test --workspace` can select an ambient `/tmp/.git` as a root marker, so one test resolves `/tmp` instead of its fixture. Each root-discovery fixture must create its own local marker.

Do not weaken quality gates to hide these defects.

## Scope and non-goals

In scope:

- Extract and harden the client API.
- Preserve the old client import path through temporary re-exports.
- Support Unix sockets and Windows named pipes in the client.
- Implement the Unison filesystem-monitor V1 protocol.
- Support multiple replicas in one helper.
- Handle directory, file, missing-path, and followed-link watches.
- Prefer Watchman and fall back to recursive native notifications only before an active watch exists.
- Add bounded Watchman recovery with conservative rescans.
- Add full tests, CI, release packaging, installation, and documentation.

Out of scope:

- Changes to Unison.
- Embedding the helper protocol into the daemon process.
- A second daemon protocol.
- Guaranteeing zero duplicate notifications.
- Guaranteeing the narrowest possible changed path; safe ancestor reports are allowed.
- Silent runtime switching between backends after watches exist.
- Removing compatibility re-exports in the same release.
- Publishing Windows artifacts before Windows end-to-end acceptance is green.

## Correctness invariants

1. False positives are allowed; false negatives are not.
2. Monitoring is active before `OK` for `START`, `DIR`, or `LINK`.
3. A path stays pending until a `CHANGES` drain atomically takes ownership of it.
4. Events arriving during response output enter the next pending set.
5. `WAIT` registration and pending-state inspection are atomic.
6. Every non-`WAIT` input clears the wait set before processing.
7. An active backend is never silently replaced.
8. Overflow, recrawl, fresh instance, or uncertain recovery queues a whole-replica rescan.
9. Physical watches have explicit logical owners and outlive every owner except the last.
10. `RESET` is idempotent and produces no response.
11. Protocol stdout contains no logs or incidental text.
12. Every protocol write is checked and flushed at a defined boundary.
13. Library code returns errors instead of printing them.
14. Tests own their environment, roots, endpoints, runtime files, and child cleanup.

## Target layout

```text
Cargo.toml
crates/
  serde_bser/
  watchman-client/
    Cargo.toml
    src/
      lib.rs
      client.rs
      endpoint.rs
      expr.rs
      fields.rs
      pdu.rs
      transport/
        mod.rs
        unix.rs
        windows.rs
    examples/
      glob.rs
      since.rs
      state.rs
      subscribe.rs
      trigger.rs
    tests/
      discovery.rs
      framing.rs
      public_api.rs
      subscriptions.rs
  watchman/
    Cargo.toml
    src/
      lib.rs
      named_pipe.rs
      protocol.rs
      session.rs
      state.rs
      subscription.rs
      watcher.rs
  unison-fsmonitor/
    Cargo.toml
    src/
      lib.rs
      main.rs
      backend.rs
      config.rs
      monitor.rs
      notify_backend.rs
      path_codec.rs
      protocol.rs
      registry.rs
      watchman_backend.rs
    tests/
      protocol_process.rs
      notify_e2e.rs
      watchman_e2e.rs
      unison_e2e.rs
```

Files may be consolidated when a module would only forward a type, but responsibilities must not be merged back across crate boundaries.

## Design: `watchman-client`

### Package contract

- Package name: `watchman-client`.
- Import name: `watchman_client`.
- Type: library only.
- Initial version: `0.1.0`.
- Depends on local `serde_bser` and never on `watchman`.
- Documentation describes client behavior only.

Move these responsibilities from `crates/watchman`:

- Connector, client task, request queue, generic requests, roots, subscriptions, clocks, and client errors.
- Query expressions, query fields, query-result macro, and typed client PDU types.
- BSER framing/splitting and decoding tests.
- Windows named-pipe client code.
- Current client examples.

Keep daemon lifecycle, listeners, named-pipe server, root management, query execution, watchers, subscriptions, triggers, diagnostics, persistence, and state in `watchman`. Import shared typed PDU definitions from `watchman-client`; do not duplicate them.

### Public API

Preserve these names:

- `CanonicalPath`, `Client`, `ConnectionLost`, `Connector`, `Error`, and `ResolvedRoot`
- `Subscription`, `SubscriptionData`, and `Value`
- `expr`, `fields`, `pdu`, and `prelude`
- `query_result_type!`

Add a platform-neutral endpoint:

```rust
pub enum Endpoint {
    #[cfg(unix)]
    UnixSocket(PathBuf),
    #[cfg(windows)]
    NamedPipe(PathBuf),
}
```

`Connector` exposes:

- `new()`
- `watchman_cli_path(path)`
- `endpoint(endpoint)`
- `unix_domain_socket(path)` on Unix
- `named_pipe_path(path)` on Windows
- `resolve_endpoint()`
- `connect()`

Keep `resolve_unix_domain_path()` on Unix for one compatibility release, deprecate it in favor of `resolve_endpoint()`, and migrate workspace callers.

### Discovery and transport

Discovery order:

1. Explicit `Connector` endpoint.
2. `WATCHMAN_SOCK` interpreted as the current platform's endpoint.
3. Explicit discovery executable.
4. `watchman` through `PATH`.

Interpret the discovered socket-name as a Unix socket on Unix and a named pipe on Windows. Preserve discovery exit status and stderr in typed errors. Never accept diagnostic stdout as protocol data.

For the helper, use `UNISON_FSMONITOR_WATCHMAN` when set, then a sibling `watchman` executable, then `PATH`. This lets a combined archive work without changing general client discovery.

Create a private `ReadWriteStream` abstraction over `AsyncRead + AsyncWrite + Unpin + Send`. Put Unix connection code in `transport/unix.rs` and named-pipe client code in `transport/windows.rs`. Leave only named-pipe server responsibilities in the daemon.

### Reliability work

Include this work during extraction:

- Remove direct stderr output from the client background task.
- Deliver terminal failures to all queued requests and active subscriptions.
- Remove subscription routing state when a subscribe request fails.
- Make cancellation tolerate an already-canceled subscription.
- Prove unilateral messages do not consume normal request responses.
- Bound maximum frame size.
- Preserve FIFO request ordering.
- Avoid debug output that exposes raw protocol payloads or environment values.
- Correct error text while retaining compatible public variants where possible.

### Compatibility

`crates/watchman/src/lib.rs` re-exports all primary client types, modules, prelude contents, and the macro from `watchman_client`. New code is documented against `watchman-client`. Do not deprecate the old path until the first release containing both paths; removal is a later semver decision.

### Required client tests

- Every discovery precedence branch.
- Both supported socket-name response fields.
- Non-zero discovery status with preserved stderr.
- Frame splits at every byte boundary, multiple frames per read, malformed frames, and oversized frames.
- FIFO response routing with interleaved unilateral notifications.
- Failed subscribe cleanup, cancellation, and connection-loss delivery.
- Unix socket process connection.
- Windows named-pipe process connection.
- Compile fixtures for both old and new import paths.
- Doctests and all moved examples.

## Design: `unison-fsmonitor`

### Package contract and configuration

- Package and binary name: `unison-fsmonitor`.
- Library target: `unison_fsmonitor` for a testable runner and core types.
- Initial version: `0.1.0`.
- No CLI arguments are needed for normal Unison invocation.
- Default backend mode is `auto`.
- Configuration is environmental:

| Variable | Values | Default | Purpose |
| --- | --- | --- | --- |
| `UNISON_FSMONITOR_BACKEND` | `auto`, `watchman`, `notify` | `auto` | Choose or require backend |
| `UNISON_FSMONITOR_WATCHMAN` | executable path | unset | Override discovery executable |
| `WATCHMAN_SOCK` | endpoint path | unset | Connect to a known daemon |
| `RUST_LOG` | filter expression | unset | Enable stderr diagnostics |

Invalid startup configuration goes to stderr. After protocol exchange begins, fatal errors also send percent-encoded `ERROR` to stdout when stdout remains writable.

### Protocol V1 codec

Lines contain an ASCII command followed by space-separated percent-encoded byte arguments. These bytes may remain unescaped:

```text
A-Z a-z 0-9 - _ . ~ ! * ' ( ) ; : @ & = + $ , / ? # [ ]
```

Encode every other byte as uppercase `%HH`. Decode uppercase or lowercase hexadecimal. Reject malformed and incomplete escapes without panicking.

On Unix, use `OsStringExt`/`OsStrExt` for lossless path-byte conversion. On Windows, use platform Unicode paths and reject values that cannot be represented without loss. Replica IDs are opaque byte strings, never path fragments.

### Commands

| Input | Behavior | Output |
| --- | --- | --- |
| `VERSION 1` | Confirm V1 without initializing a backend | `VERSION 1` |
| `DEBUG` | Enable debug diagnostics on stderr | none |
| `START <replica> <fspath> <path>` | Set scan context; cover `fspath/path` | `OK` after watch activation |
| `DIR <path1>` | Cover `fspath/path/path1` | `OK` after coverage |
| `LINK <path1>` | Resolve followed link and cover target | `OK` after coverage |
| `DONE` | End scan context | none |
| `WAIT <replica>` | Register asynchronous interest | `CHANGES <replica>` when dirty |
| `CHANGES <replica>` | Atomically drain pending paths | `RECURSIVE <path>` lines, then `DONE` |
| `RESET <replica>` | Remove replica state and ownership | none |

Returned `RECURSIVE` paths are relative to `fspath`. A followed-target event is reported through its link path inside the replica, never through the outside target.

Any non-`WAIT` input clears the complete wait set first. If a waited replica is already dirty, notify immediately. When an event dirties waited replicas, emit one `CHANGES <replica>` per dirty waited replica, flush once, and clear the wait set.

Unknown commands, bad arity, unsupported version, invalid encoding/path, or invalid state send `ERROR <message>`, flush, log detail to stderr, and exit non-zero. Never log and continue after failure of a command that expects `OK`; that would deadlock Unison.

### State model

One Tokio task owns protocol state and stdout:

```rust
struct Monitor<B, W> {
    backend: B,
    writer: W,
    replicas: HashMap<ReplicaId, Replica>,
    active_scan: Option<ScanContext>,
    waiting: HashSet<ReplicaId>,
    watches: WatchRegistry,
}
```

A `Replica` stores ID, canonical `fspath`, current scan base, logical watch ownership, followed-link mappings, deterministic deduplicated pending paths, and a generation number. `DIR` and `LINK` require an active scan. New `START` closes stale scan context. `DONE` is harmless if already closed.

Event rules:

- Normalize backend messages to changed, rescan-required, watch-failed, and backend-failed.
- Map to logical replica paths before updating pending state.
- Drop descendants when an ancestor is already pending.
- Cap pending paths; collapse to empty relative path (whole replica) on overflow.
- Fresh instance, recrawl, queue overflow, and uncertain recovery also queue empty relative path.
- `CHANGES` swaps out the pending set before writing. Concurrent events enter the replacement.
- Sort output deterministically.
- Failed stdout writes terminate the process.

### Backend interface and registry

Use an asynchronous, mockable backend interface:

```rust
#[async_trait]
trait Backend: Send {
    async fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch>;
    async fn unwatch(&mut self, watch: BackendWatch) -> Result<()>;
    async fn shutdown(&mut self);
}
```

`WatchRequest` carries logical watch ID, normalized path, role, replica generation, and path mapping. `BackendWatch` is opaque. Cleanup uses that handle, never a reconstructed path. Backend callbacks enter a bounded channel; channel overflow becomes whole-replica rescan.

The registry owns physical lifetimes:

```rust
struct WatchRegistry {
    physical: HashMap<PhysicalWatchKey, PhysicalWatch>,
    logical_to_physical: HashMap<LogicalWatchId, PhysicalWatchKey>,
}

struct PhysicalWatch {
    handle: BackendWatch,
    owners: HashSet<LogicalWatchId>,
}
```

Reuse exact physical watches, add logical owners, and unwatch only after the last owner leaves. Store mapping per owner because shared followed targets can map to different replica paths. Tag events with generation and ignore late events after `RESET`.

### Path normalization

- Existing directory: recursively watch it.
- Existing file: watch its parent and filter/map the filename.
- Missing path: watch nearest existing ancestor and preserve missing suffix for filtering/mapping.
- Followed link: watch resolved target but report the link's replica-relative path.
- Canonicalize only existing physical prefixes.
- Reject logical `..` escape from `fspath`.
- Store actual physical key and opaque backend handle for cleanup.

This explicitly fixes file-root unwatch errors and shared followed-link cleanup.

## Watchman backend

### Startup selection

Delay selection until first `START` so `VERSION` works even without a daemon. In `auto` mode try:

1. `WATCHMAN_SOCK`.
2. `UNISON_FSMONITOR_WATCHMAN`.
3. Sibling `watchman`.
4. `watchman` on `PATH`.

Selection requires connection plus a version request. If all attempts fail before any watch exists, `auto` selects native notifications. Forced `watchman` mode returns a fatal `START` error. Diagnostics go only to stderr.

### Subscription behavior

- Resolve normalized path through `Client::resolve_root`.
- Apply returned relative root.
- Use byte-name fields on Unix where possible.
- Retain subscription and pump task in the opaque handle.
- Process the initial result like any other batch.
- Fresh instance queues whole-replica rescan.
- State enter/leave is logged but not itself a change.
- Cancellation is watch failure.
- Empty file lists are valid.
- Convert results to physical paths, then route through logical mappings.

### Reset and recovery

On last owner removal, stop the pump and cancel the subscription with a bounded timeout. Treat “already absent” as successful cleanup. Tests inspect daemon subscription state after `RESET` and process exit.

Never hot-switch after activation. On connection loss:

1. Mark every owned replica root pending.
2. Pause new commands that require `OK`.
3. Reconnect and resubscribe after 100 ms, 500 ms, and 2 s.
4. Keep conservative root changes after successful recovery.
5. After exhaustion, send `ERROR`, flush, and exit.

Recovery counts/delays are injectable in tests, not first-release public configuration.

## Native backend

- Use `notify` recursively.
- Use the common path normalizer and registry.
- Map create, modify, metadata, remove, rename, and unknown events conservatively.
- Rename reports old and new paths when known, otherwise a safe ancestor.
- Callback/platform overflow queues whole-replica rescan.
- Runtime watcher failure is fatal; do not hot-switch.
- `DIR` may be bookkeeping-only when recursive root coverage is proven.
- `LINK` creates or shares a physical target watch and maps changes back to link path.
- Pass the same common event suite as the Watchman backend.

## Implementation phases

### Phase 0 — clean baseline

- [ ] Remove or replace stable-incompatible rustfmt options.
- [ ] Format existing code.
- [ ] Fix existing clippy failures without broad allows.
- [ ] Give root-discovery fixtures local `.watchmanconfig` files.
- [ ] Run failing tests alone, then their targets, then the workspace.

Exit:

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
```

Stop if baseline cleanup requires a public daemon behavior change; isolate and review that separately.

### Phase 1 — extract `watchman-client`

- [ ] Add crate to members/default members.
- [ ] Move client, expression, field, PDU, example, and client-test code.
- [ ] Split named-pipe client from server.
- [ ] Add path dependency from daemon.
- [ ] Import shared types instead of duplicating them.
- [ ] Add compatibility re-exports.
- [ ] Update macro paths and doctests.
- [ ] Add old/new import compile fixtures.

Exit:

```sh
cargo test -p watchman-client
cargo test -p watchman
cargo test --doc -p watchman-client
cargo test --doc -p watchman
cargo check --workspace
```

Never resolve cycles by depending back on the daemon.

### Phase 2 — harden client

- [ ] Add `Endpoint` and platform-neutral discovery.
- [ ] Preserve/deprecate Unix compatibility method.
- [ ] Wire Unix and Windows transport modules.
- [ ] Deliver task failures to every consumer.
- [ ] Clean failed subscription registration.
- [ ] Add frame-size limit and interleaving tests.
- [ ] Add Windows CI for named-pipe client and daemon tests.
- [ ] Correct transport documentation.

Exit: client tests, daemon tests, workspace tests, and platform-specific named-pipe tests pass.

### Phase 3 — protocol core with fake backend

- [ ] Add `unison-fsmonitor` crate and binary.
- [ ] Implement byte codec and typed commands/responses.
- [ ] Implement one-owner stdout writer.
- [ ] Implement monitor, replica, scan, wait, pending, and generation state.
- [ ] Implement fake backend, registry, and normalization.
- [ ] Add process-level protocol harness.

Required cases include all command arities, encoding edge cases, acknowledgement timing, watch failure, invalid state, wait-before/change-before, multiple replicas, wait cancellation, drain races, coalescing, overflow, idempotent reset, late events, shared watches, and broken stdout.

Exit:

```sh
cargo test -p unison-fsmonitor --lib
cargo test -p unison-fsmonitor --test protocol_process
cargo clippy -p unison-fsmonitor --all-targets -- -D warnings
```

### Phase 4 — Watchman backend

- [ ] Implement lazy selection/discovery.
- [ ] Resolve, subscribe, pump, map, and cancel.
- [ ] Handle initial/fresh/state/cancel/loss messages.
- [ ] Implement conservative bounded recovery.
- [ ] Cover directory, file, missing path, and followed link.
- [ ] Prove reset and exit remove subscriptions.

Exit:

```sh
cargo test -p unison-fsmonitor --test watchman_e2e -- --test-threads=1
cargo test -p watchman-client
cargo test -p watchman
```

If a successful subscription omits a class of change, fix daemon/client correctness instead of adding sleeps or polling.

### Phase 5 — native fallback

- [ ] Implement recursive native watches.
- [ ] Map event kinds and overflow.
- [ ] Cover files, missing paths, links, sharing, and cleanup.
- [ ] Prove auto fallback occurs only before activation.
- [ ] Prove runtime backend failure is fatal.

Exit:

```sh
UNISON_FSMONITOR_BACKEND=notify cargo test -p unison-fsmonitor --test notify_e2e -- --test-threads=1
cargo test -p unison-fsmonitor
```

### Phase 6 — real process acceptance

- [ ] Start isolated daemon and helper processes.
- [ ] Assert protocol-only stdout.
- [ ] Exercise create, write, metadata, rename, delete, nested directory, file root, missing path, and followed link.
- [ ] Exercise two replicas, independent drains, and resets.
- [ ] Exercise daemon restart, recovery, and exhausted recovery.
- [ ] Add real-Unison test gated by `UNISON_BIN` locally.
- [ ] Run real-Unison acceptance in Linux/macOS CI with forced Watchman and forced native modes.
- [ ] Prove a change synchronizes under `-repeat watch` without restarting Unison.

Exit:

```sh
cargo test -p unison-fsmonitor --test watchman_e2e -- --test-threads=1
cargo test -p unison-fsmonitor --test notify_e2e -- --test-threads=1
UNISON_BIN="$(command -v unison)" cargo test -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1
```

Direct protocol success is insufficient if Unison cannot find the helper or stays in scan mode.

### Phase 7 — CI, packaging, and documentation

- [ ] Register both new packages in release configuration and manifest at `0.1.0`.
- [ ] Add helper build with the daemon's Linux/macOS target matrix.
- [ ] Put both binaries and `LICENSE` in every archive.
- [ ] Install both binaries in the package formula.
- [ ] Add snapshot archive-content and executable smoke tests.
- [ ] Update README and API, architecture, configuration, getting-started, testing, troubleshooting, development, and index docs.
- [ ] Document crate migration, installation, helper/daemon discovery, fallback, logging, watch limits, recovery, and support matrix.
- [ ] Replace inaccurate Windows statements with separately tested daemon/client/helper/artifact status.
- [ ] Preserve applicable copyright/license notices for moved or incorporated code.

Install/release exit:

```sh
cargo install --path crates/watchman --root /tmp/watchman-rs-install
cargo install --path crates/unison-fsmonitor --root /tmp/watchman-rs-install
/tmp/watchman-rs-install/bin/watchman --version
test -x /tmp/watchman-rs-install/bin/unison-fsmonitor
goreleaser release --snapshot --clean
```

Inspect each archive automatically and execute both unpacked binaries.

## Test matrix

### Common filesystem cases

| Case | Minimum safe report |
| --- | --- |
| Create file | File or ancestor |
| Modify content | File or ancestor |
| Change metadata | Path or ancestor |
| Delete | Deleted path or parent |
| Rename inside root | Both paths or nearest common ancestor |
| Move in | New path or parent |
| Move out | Old path or parent |
| New nested tree | New directory or ancestor |
| Watched file root | File relative to replica |
| Previously missing path appears | Intended path or watched ancestor |
| Followed target changes | Link path inside replica |
| Overflow/recrawl/fresh | Empty path for whole replica |

Run the common suite against fake, native, and Watchman backends where meaningful. Tests accept conservative ancestors but reject absolute/outside paths and empty results after a known ordinary event.

### Timing and isolation

- Prefer readiness/acknowledgement/state polling over fixed sleeps.
- Give every process a bounded timeout and kill-on-drop guard.
- Serialize tests that mutate `WATCHMAN_SOCK`, `PATH`, or helper backend variables.
- Give every test unique runtime directory, endpoint, state/log files, and root marker.
- Never attach to a user's daemon by accident.

### CI support matrix

| Job | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Stable fmt/clippy | required | no | no |
| Workspace build/test | required | required | required |
| Unix client | required | required | n/a |
| Named-pipe daemon/client | n/a | n/a | required |
| Native helper | required | required | required where stable |
| Watchman helper | required | required | required before support claim |
| Real Unison | required | required | deferred with artifact |
| Release snapshot | required | required | deferred |

Windows can remain non-release-blocking only while docs call it work in progress and no artifact is published.

## Packaging and compatibility

First feature release:

- Publish both new packages at `0.1.0`.
- Use version plus local path for workspace dependencies.
- Keep old `watchman` client imports working.
- Ship generic `unison-fsmonitor` only; do not guess version-specific symlinks.
- Put daemon and helper in the same archive/formula.

After at least one release, separately decide whether to remove compatibility re-exports. The helper executable name, V1 behavior, environment names, encoding, and stdout are public compatibility surfaces from day one.

## Documentation requirements

Docs must directly answer:

1. Install both binaries on every machine where Unison runs a local replica.
2. Put `unison-fsmonitor` beside Unison or on `PATH`.
3. Explain helper discovery of Watchman: endpoint, explicit executable, sibling, then `PATH`.
4. Explain startup fallback and how to force either backend.
5. State that logs use stderr and stdout is protocol-only.
6. Show a bounded `-repeat watch` verification.
7. Separate daemon transport, client transport, helper backend, CI, and artifact support by platform.

Do not require copying code or binaries from outside this workspace. This workspace must build every declared artifact.

## Observability and robustness

- Use structured `tracing` to stderr.
- Log backend selection/fallback, watch add/remove, subscription start/cancel, overflow, fresh instance, recovery, and fatal transition.
- `DEBUG` raises logging without stdout.
- Bound line size, arguments, decoded bytes, BSER frames, backend channels, and pending paths.
- Never use replica IDs as paths.
- Never invoke a shell for executable discovery.
- Resolve sibling binaries from `current_exe` and exact names.
- Do not log raw protocol payloads or complete environment data.
- Review unsafe Windows handle ownership after the transport split.

## Risks and mitigations

| Risk | Mitigation |
| --- | --- |
| Macro/import breakage during extraction | Compatibility re-exports and compile fixtures |
| Ack precedes watch activation | Backend future completes before writer receives `OK` |
| Event races with drain | Swap pending set before output |
| Shared target removed early | Logical-owner reference counts |
| File cleanup uses wrong path | Store opaque normalized backend handle |
| Watchman disconnect creates gap | Root dirtying, bounded resubscribe, fatal exhaustion |
| Native queue overflow loses events | Convert overflow to whole-replica rescan |
| Logs corrupt protocol | Single stdout writer and process assertions |
| Ambient markers alter tests | Fixture-local root markers |
| Platform claim exceeds behavior | Separate support dimensions and release gates |
| Archive omits helper | Snapshot content/install smoke tests |

## Commit sequence

1. Baseline format/clippy/test isolation.
2. Empty client crate and workspace wiring.
3. Module/example/test moves and compatibility exports.
4. Endpoint/transport split.
5. Client reliability.
6. Empty helper crate and codec.
7. Protocol state machine and fake backend.
8. Registry and path normalization.
9. Watchman backend.
10. Native backend.
11. Real-Unison and recovery acceptance.
12. CI matrix.
13. Packaging and install smoke tests.
14. Documentation.

Every commit must compile and pass relevant tests; do not leave moves dependent on a later repair commit.

## Final verification

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace
cargo test --workspace
cargo test --doc --workspace
cargo test -p watchman-client
cargo test -p unison-fsmonitor --test protocol_process
cargo test -p unison-fsmonitor --test watchman_e2e -- --test-threads=1
cargo test -p unison-fsmonitor --test notify_e2e -- --test-threads=1
```

With Unison:

```sh
UNISON_BIN="$(command -v unison)" cargo test -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1
```

Installation and release:

```sh
cargo install --path crates/watchman --root /tmp/watchman-rs-install
cargo install --path crates/unison-fsmonitor --root /tmp/watchman-rs-install
test -x /tmp/watchman-rs-install/bin/watchman
test -x /tmp/watchman-rs-install/bin/unison-fsmonitor
goreleaser release --snapshot --clean
```

## Definition of done

- [ ] All eight phases meet their exit conditions.
- [ ] Existing stable gates are fixed, not weakened.
- [ ] `watchman-client` is independent of daemon implementation.
- [ ] Old client imports work for the transition release.
- [ ] Unix socket and Windows named-pipe client paths have platform tests.
- [ ] Every V1 command and error path has a process test.
- [ ] Both backends pass the common event matrix.
- [ ] File roots, missing paths, links, sharing, reset, and late events are covered.
- [ ] Fresh instance, cancellation, disconnect, recovery, and recovery exhaustion are covered.
- [ ] Real Unison remains in watch mode on Linux and macOS.
- [ ] CI is green on the declared matrix.
- [ ] Archives/installations include both binaries.
- [ ] Documentation accurately describes discovery, fallback, logging, troubleshooting, and platform status.
- [ ] No stdout exists outside the protocol writer.
- [ ] The workspace is self-contained for source dependencies and runtime steps.
