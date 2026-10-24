# Upstream parity TODO

This is the implementation and acceptance backlog as of 2026-10-19. Work in
priority order. An unchecked item means **not established for the target**, not
necessarily missing code. Reuse existing behavior and tests; implement only the
divergences demonstrated by contract review or a reproducer.

The exhaustive reference is [the upstream contract inventory](docs/upstream-contract/README.md)
and its eight companion JSON inventories. It covers legacy upstream revision
`8e0ba724d85de2c89f48161807e878667b9ed089` and modern revision
`765774121ba10a0d4bd8c458a8a76ab44af2dfa5`. It is a source map, not proof of parity.
The current [compatibility profile](docs/compatibility-profile.json) declares the
modern primary target and retains the explicit legacy oracle. The existing
supported behavior claim remains smaller than the inventory.

Recorded baseline: [the Linux campaign summary](e2e-response.md) reports 64 parity
passes, 29 failures, 17 filtered tests, and a passing 32-case downstream matrix
covering 63 scenario comparisons. Those are historical results, not results for
the current HEAD. The detailed report referenced there is absent from this
checkout; recover its traces or reproduce before naming individual failures.

## P0 — Make the target and failures actionable

- [x] **Define the version/platform/build target.** Modern source revision
  `765774121ba10a0d4bd8c458a8a76ab44af2dfa5` is primary; legacy 4.9 remains an
  explicit regression lane. Both retain Linux x86_64/inotify and native macOS
  Intel/arm64/FSEvents scope. The modern Release build uses PCRE2, disables Eden,
  records live source/build identity, and leaves wire `PROTOCOL_VERSION` unchanged.
  - Implemented: profile pin, private source-build helper, receipt validation in
    the wrapper and direct Rust tests, explicit target selection, regression tests,
    and [build/validation instructions](docs/testing/modern-oracle.md).
  - Qualification still unrun: full modern dependency build/native execution and
    complete parity scenarios. The next item owns version-specific scenario
    reconciliation; selecting modern does not erase legacy expectations or failures.
- [ ] **Reproduce and classify every recorded parity failure.** Restore the first
  failure traces where available, run the current candidate, and record each
  scenario as Rust defect, upstream-version difference, harness defect, or setup
  failure. Account for the 17 filtered tests and all declared required scenarios.
  - Tests to add/extend: one minimal regression per reproducible defect; comparator
    negative controls for missing files, incorrect types/shapes, and freshness.
    Preserve one semantic attempt; readiness polling must not hide failures.
  - Run: focused regressions, then the entire required parity gate. Retain source,
    binary/oracle identities, first traces, exit codes, and pass/fail/unrun counts.
- [ ] **Build a complete contract-to-test checklist.** Walk every `surfaces` entry
  and `unresolved` entry in all eight inventories. Record implementation owner,
  target applicability, existing test, missing test, and observed result. Resolve
  shared entries once and cross-reference them. Treat source inventory counts as
  inventory counts, not executable coverage.
  - Tests to add/extend: observable acceptance for every applicable entry, including
    defaults, invalid input, side effects, and version/platform gates. Explicitly
    mark exclusions; an exclusion narrows the parity claim rather than completing it.
  - Run: the owning suites listed below and both-daemon public-entrypoint cases.
  - 2026-10-23 checkpoint: the parity profile now requires 94 scenarios. The new
    `query_inventory` scenario has cases for all 19 expression names and all 30
    field names in both pinned query inventories, plus default/empty/invalid
    fields. `live_cli` checks replies and post-edit subscriptions with stdin
    open in JSON and BSER v1/v2. Their Rust-only executions and the three pinned
    clients' positive/missing-file controls are recorded in
    `.scratch/parity-2026-10-23/local-checks.json` and `consumers.json` beside it.
    These are local Linux results, not upstream-equivalence evidence. The full
    contract checklist remains open, including operand/error combinations and
    the other inventory chapters. Next: build the pinned modern oracle and run
    `scripts/run-compatibility-parity.sh`; no modern executable/receipt is
    available on this host. The gate now preserves failed/unrun case results
    and input fingerprints in `${WATCHMAN_PARITY_LOG:-parity.log}.json`.

## P1 — Close core daemon and client behavior gaps

For each item: first check existing implementation, add the failing acceptance
case, fix the responsible layer, then run its focused suite and upstream parity.
Do not normalize away errors, omitted/null distinctions, byte paths, or freshness.

- [ ] **Query generators and option parsing.** Verify path/depth, glob, suffix,
  since, relative roots, generator combinations, empty generators, ordering and
  deduplication, case sensitivity, glob escaping/dotfiles, synchronization and
  lock options, request IDs, and version-specific accepted/no-op options against
  [the query contract](docs/upstream-contract/queries.md). Implement missing
  effects at the query/view/synchronization owner, including query settling if
  required by the chosen target; client PDU fields alone do not establish support.
  - Tests: table-driven defaults/type/range/error cases; overlapping/empty
    generators; trailing slashes, outside-root paths, case-only rename; quiet-period
    settling under continuous changes; original-deadline timeout and independent
    client progress while another query is blocked.
  - Run: `query_semantics`, `root_resolution`, `state_model`, `cpp_smoketest`.
- [ ] **Every expression and result field.** Verify all 19 expression spellings
  and 30 result-field names in the inventory, operand arity/types/defaults,
  regex/build gates, timestamps and units, hashing errors, symlink targets,
  singleton scalar versus multi-field object rows, deleted-file metadata, and
  omitted/null/error behavior. Fix demonstrated parser/evaluation/rendering gaps.
  - Tests: positive and negative cases per expression/field; file/directory/link
    and removed-path fixtures; hash races and permission failures; JSON and BSER
    byte filenames, Unicode, literal Unix backslashes, hard links, and deep paths.
  - Run: `query_semantics`, `byte_paths`, `protocol_fixtures`, `cpp_smoketest`.
- [ ] **Clocks, cursors, and history.** Verify timestamp and clock-string queries,
  named cursor advancement, `empty_on_fresh_instance`, creation/observation clocks,
  history age-out, recrawl, restart, watch removal/re-addition, and root replacement.
  - Tests: no stale clock reuse; fresh empty snapshots; deleted/recreated roots;
    cursor isolation and invalidation; subscription resume compared with a full walk.
  - Run: `state_model`, `persistence_state`, `subscription_semantics`, `cpp_smoketest`.
- [ ] **Subscriptions, flushes, and session-owned state.** Verify initial results,
  duplicate-name policy, uniqueness options, unsubscribe, flush result categories
  and timeouts, `defer_vcs`, defer/drop interactions, overlapping states, metadata,
  state ownership, disconnect abandonment, and query-option validation. Honor the
  selected version's state acknowledgement/synchronization ordering.
  - Tests: acknowledgement followed by initial and post-edit events while input
    stays open; empty/fresh/SCM results; interleaved replies and unilateral events;
    invalid replacement leaves prior state intact; state-owner disconnect;
    slow readers, queue limits, unrelated-client progress, flush races/timeouts.
  - Run: daemon `subscription_semantics`, `protocol_surface`, `cpp_smoketest`;
    client `subscriptions` and `framing`; CLI process cases in `daemon_lifecycle`.
- [ ] **SCM and saved states.** Verify Git and Mercurial merge-base clocks,
  changed-file sets, merge-base changes, request propagation, saved-state selection,
  metadata, `omit_changed_files`, and fail-if-no-state semantics. Distinguish
  available local providers from external/build-gated providers; do not fabricate
  successful saved-state lookup or directory inclusion.
  - Tests: commits, dirty trees, merges, renames/deletions, repository errors,
    absent tools/providers, no matching state, lookup limits, byte paths, and
    subscriptions when the merge base changes without ordinary file changes.
  - Run: `scm_integration`, `trigger_saved_state`, `query_semantics`, `cpp_smoketest`.
- [ ] **Triggers.** Verify legacy and object forms, expressions, argv/stdin fields,
  stdin size/overflow, environment, working directory, output redirection,
  append behavior, child failure, replacement/deletion, settling, and persistence.
  - Tests: mutations during a running child are delivered later; overlapping
    children follow the contract; slow/broken stdin and heavy output do not freeze
    the daemon; argv limits, failed spawn, deletion during execution, and restart.
  - Run: `trigger_saved_state`, `persistence_state`, `cpp_smoketest` and existing
    phase tests containing trigger regressions.
- [ ] **Root discovery, configuration, and admission.** Reconcile all applicable
  [configuration entries](docs/upstream-contract/configuration.md): system/user/root
  precedence, missing/malformed files, startup versus root-lifetime settings,
  root markers, filesystem restrictions, ignore/VCS rules, symlink boundaries,
  watcher tuning, idle reaping, garbage collection, and runtime paths/permissions.
  - Tests: precedence and exact validation/defaults; `.watchmanconfig`-marked
    isolated roots; ignored subtree changes; config edits with documented reload
    semantics; unreadable files; forbidden roots/filesystems; symlink/path attacks;
    permission-denied traversal and recovery. Run permission tests as a non-root user.
  - Run: `config_access`, `root_resolution`, `daemon_lifecycle`, `linux_watcher`,
    `fsevents_watcher`, and applicable parity cases.
- [ ] **Watchers and conservative recovery.** Fix demonstrated Linux/macOS gaps
  in startup crawl, rename/delete/recreate, root replacement, rapid churn,
  permissions, recrawl classification, cookies, and synchronized views. Preserve
  native backend behavior and bounded recovery rather than silently losing changes.
  - Tests: injected overflow/drop plus separate real kernel-event experiments;
    case-sensitive/insensitive filesystems; exhausted watches; missing roots;
    concurrent crawl/edit; failed/retried cookies sharing one original deadline.
  - Run: `linux_watcher` on Linux; `fsevents_watcher` on native macOS APFS/APFSX;
    `subscription_semantics`, helper process tests, and daemon parity.
- [ ] **Persistence and daemon switching.** Verify clean same-version restoration
  of roots/triggers, fresh clocks, session-state cleanup, config reapplication,
  corrupt/unknown state behavior, `--no-save-state`, and independent upstream/Rust
  state paths. Add migration only if the declared compatibility target requires it.
  - Tests: restart with registrations; invalid/unwritable/truncated state; atomic
    replacement failures; no destructive overwrite; clean switching and stale
    discovery cleanup. Crash durability and upstream state import remain explicit
    exclusions unless separately designed and tested.
  - Run: `persistence_state`, `daemon_lifecycle`, `trigger_saved_state`, parity.

## P2 — Complete public entrypoints and negotiated surfaces

- [ ] **Commands and capability truthfulness.** Reconcile every command in
  [the command inventory](docs/upstream-contract/commands.md), including legacy
  `find`/`since`/trigger pattern syntax, root lifecycle, configuration, logging,
  state, subscription, synchronization, and administrative commands. Implement
  applicable missing behavior; explicitly classify build-only/debug commands.
  Advertise capabilities only after their complete behavior is proven.
  - Tests: request arity/types, unknown commands, response fields, warnings/errors,
    effects, required/optional capability negotiation, platform capabilities,
    and direct command invocation even when not advertised.
  - Run: `protocol_surface`, `protocol_fixtures`, `client_compat`, parity.
- [ ] **CLI and process lifecycle.** Reconcile every option/alias in
  [the CLI inventory](docs/upstream-contract/cli.md), argument boundaries, JSON/BSER
  input, encoding selection, pretty output, persistent mode, EOF, discovery,
  no-spawn/no-local, daemon option forwarding, auto-spawn, foreground/background,
  inherited listeners, signals, and service integration where in scope.
  - Tests: keep stdin open after a newline-delimited request and require a timely
    response; receive later subscription changes without closing stdin; fragmented
    input and version-specific EOF handling; clean stdout/stderr/status; spawn
    races, stale endpoints, inherited listener validation, shutdown cleanup.
    Reproduce `WATCHMAN-ISSUES.md` with isolated processes, not a shared user daemon.
  - Run: `daemon_lifecycle`, `diag_cli`, client `discovery`, packaged CLI checks.
- [ ] **Transport and BSER interoperability.** Preserve JSON newline framing,
  BSER v1/v2 negotiation and capability flags, byte strings, templates, omitted
  fields, partial reads, multiple frames, and response routing. Retain safe parser
  bounds even where old upstream is less defensive.
  - Tests: every split boundary, concatenated frames, incomplete trailing frames,
    malformed lengths/counts/templates, depth/size/non-finite values, and valid
    traffic after adversarial sessions. Extend independent fixed corpus frames;
    never generate expected bytes using the serializer under test.
  - Run: `serde_bser` library tests, client `framing`, daemon `protocol_fixtures`,
    `protocol_surface`, corpus tests through the workspace gate, bounded fuzzing.
- [ ] **Independent SDK and utility compatibility.** Extend the existing pinned
  Python, Node, and crates.io Rust consumers to the expanded target. Inventory
  installed tools and C++/Java/Ruby SDK entrypoints against
  [tools and SDKs](docs/upstream-contract/tools-and-sdks.md) and
  [additional SDKs](docs/upstream-contract/additional-sdks.md).
  - Tests: discovery, sync/async queries, encoders, errors/warnings, subscriptions,
    cancellation/disconnect, byte paths, and live output. Exercise applicable
    existing upstream clients/tools against both daemons; do not reimplement SDKs
    merely to provide daemon wire compatibility. Record unavailable build gates.
  - Run: existing independent-consumer gate, focused client `public_api`,
    `discovery`, `subscriptions`, and the eight-project downstream matrix.
- [ ] **Installation and packaging contract.** Reconcile runtime defaults, install
  paths, artifact contents, permissions, generated version/config values, and
  service startup with [the build/install inventory](docs/upstream-contract/build-and-install.md).
  Decide whether ancillary upstream executables/SDK artifacts belong in the product
  scope. Upstream CMake/Autoconf flags and C++ ABI are not automatically Rust build
  requirements; document any resulting difference in the parity claim.
  - Tests: exact archive set/checksums, both executables and license, clean install,
    absent build tools, discovery/auto-spawn, post-edit subscription delivery,
    packaged real-Unison use, restart/reset, upgrade/rollback, state preservation,
    bad checksums and interrupted startup.
  - Run: archive verifier regression and publication-order scripts; host-native
    verification on every published architecture using the exact candidate archives.

## P3 — Add missing campaigns and collect qualification evidence

These tasks extend [the Linux qualification plan](docs/testing/LINUX.md), not a
second test framework. Keep seeds, first failures, traces, and measured resources.

- [ ] **Seeded differential filesystem campaign.** Reuse isolated daemon fixtures
  and parity comparisons. Replay creates/appends/truncates/atomic saves/deletes,
  moves, deep trees, links, permissions, Unicode/byte paths, queries, subscriptions,
  cursors, triggers, disconnects, and restarts. Compare both daemons with an
  independent walk and reconstructed subscription state after synchronization.
  - Tests: harness controls that deliberately omit files or corrupt freshness,
    seed replay, and minimized deterministic regressions from every found defect.
  - Run: initially 100 seeds × 1,000 mutations; selected 100,000-file fixtures.
    Compare state rather than exact event batching or opaque clock values.
- [ ] **Fault-injection campaign.** Add live process coverage for SIGKILL/restart,
  root deletion/recreation, slow clients, malformed/oversized traffic, resource
  exhaustion, disk-full/unwritable state, trigger stalls, startup races, and runtime
  path attacks. Restrict destructive resource/sysctl experiments to disposable VMs.
  - Tests: verify a subsequent real edit/request after recovery, unrelated-client
    progress, conservative rescan or explicit failure, and bounded cleanup.
  - Run: deterministic fault regressions plus separately recorded kernel-overflow
    experiments; failure to induce overflow is unrun evidence, not a pass.
- [ ] **Unison helper protocol and recovery.** Extend existing V1 fixtures for
  wrong arity/version, EOF/broken stdout, 64 KiB lines, 16 KiB decoded arguments,
  activation-before-OK, atomic drains, independent replicas/shared watch ownership,
  reset cleanup, and queue/pending-path overflow rescans. Preserve startup-only
  automatic fallback and fixed backend selection during recovery.
  - Tests: forced Watchman outage/reconnect, deleted nested targets, canonical and
    literal link paths, restart/reset loops, immediate edits after OK, and explicit
    failure beyond the retry budget. Require actual forced backend evidence.
  - Run: `protocol_process`, `notify_e2e`, `watchman_e2e`, then real Unison lanes:
    native notify, Rust helper/Rust daemon, and Rust helper/upstream daemon.
    Add the multi-replica and extended recovery workloads from the Linux guide.
- [ ] **Scale and concurrency campaign.** Add a repeatable release-binary workload
  for 1K/10K/100K files, multiple roots, 1/10/50 clients, cold/warm queries, hashing,
  subscriptions, and triggers. Set latency/memory budgets before qualification.
  - Tests: resource accounting and cleanup after client/root churn; independent
    correctness checkpoints during load; no starvation or silent dropped state.
  - Run: alternate daemon order; retain readiness, p95/p99 latency, CPU, RSS,
    descriptors, threads, watch counts, and recovery/reclamation measurements.
- [ ] **Soak campaigns.** Implement at least 24 hours per daemon comparison lane
  and each of the three real-Unison lanes. Mix quiet periods, bursts, client churn,
  planned restarts, reset cycles, and nonconflicting edits on both replicas.
  - Tests: periodic independent tree/hash checks and bounded recovery; track
    helper, daemon, and Unison resources separately. Longer outages must fail explicitly.
  - Run: retain full duration evidence; require no stale state, deadlocks, or
    sustained unexplained resource growth. A short smoke run does not qualify a soak.
- [ ] **Longer robustness campaigns.** Extend bounded codec/framing regressions
  to live-daemon JSON/query input, fragmented/concatenated PDUs, and helper protocol
  state transitions. Use native watcher/FFI sanitizers where supported.
  - Tests: deterministic seed replay, time/resource bounds, valid requests after
    malformed traffic, and regression corpus entries for every crash/hang.
  - Run: bounded fuzz commands below, then separately budgeted longer campaigns.
- [ ] **Native platform qualification.** Execute the complete candidate gates on
  Linux x86_64 and native macOS Intel/arm64; exercise both APFS case modes. Add a
  native macOS application runner before claiming the eight-project matrix there.
  - Tests: native FSEvents ordinary events, case-only rename, churn, recrawl,
    stalled synchronization, trigger settling, and exact native packaged binaries.
  - Run: [Linux](docs/testing/LINUX.md) and [macOS](docs/testing/macos.md) guides.
    Containers/Rosetta cannot substitute for native watcher/architecture evidence.
- [ ] **Windows, only if expanding the published support boundary.** Implement
  Windows helper process fixtures/recovery, native Unison discovery/acceptance,
  an identified upstream oracle and application lane, packaging, and a native
  install verifier. Workspace/named-pipe tests alone are insufficient.
  - Tests/run: follow [Windows acceptance gaps](docs/testing/windows.md), including
    named-pipe isolation, forced backends, restart, missing nested paths, and cleanup.
    Do not count Unix-gated suites running zero tests as Windows acceptance.
- [ ] **Reproducible execution and final evidence.** Resolve disposable Boat VM
  access or explicitly support an existing owned VM in the runner with lifecycle
  tests; retain source/image/dependency manifests and results outside `/tmp`.
  Obtain native macOS release-build infrastructure and exact unpublished archives.
  - Tests: existing runner/trace tests plus regressions for any runner change;
    missing tools, partial download, remote failure, and cleanup failure must not pass.
  - Run: all selected gates for one frozen candidate. Publish a pass/fail/unrun
    ledger with limitations and update compatibility docs/profile together. Do not
    mark parity complete while a required behavior or prerequisite is unresolved.

## Commands to run as work lands

Run from the repository root on stable Rust. Use existing isolated fixtures,
environment guards, bounded waits, and serial process tests. Build before helper
process tests so they cannot reuse a stale daemon. Replace `TEST_TARGET` below
with an existing target named in the relevant checklist item.

```sh
# Focused development loop; use the affected package and target.
mise exec -- cargo build --locked --workspace
mise exec -- cargo test --locked -p watchman --test TEST_TARGET -- --test-threads=1
mise exec -- cargo test --locked -p watchman-client --test framing
mise exec -- cargo test --locked -p serde_bser --lib
mise exec -- cargo test --locked -p unison-fsmonitor --test watchman_e2e -- --test-threads=1

# Full source gate for the candidate.
mise exec -- cargo metadata --locked --format-version 1 > /dev/null
mise exec -- cargo build --locked --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --locked --workspace --all-targets -- -D warnings
mise exec -- cargo test --locked --workspace --doc
mise exec -- cargo test --locked --workspace --tests -- --test-threads=1

# Parity: install the exact oracle and pinned consumers per the OS guide first.
# On macOS use the modern Bash required by that guide.
WATCHMAN_CPP_BIN=/absolute/path/to/pinned/watchman bash scripts/run-compatibility-parity.sh

# Real Unison acceptance: require an installed Unison and backend assertions.
UNISON_BIN="$(command -v unison)" UNISON_FSMONITOR_BACKEND=notify \
  mise exec -- cargo test --locked -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1
UNISON_BIN="$(command -v unison)" UNISON_FSMONITOR_BACKEND=watchman \
  mise exec -- cargo test --locked -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1

# Existing orchestration checks, then the actual isolated application matrix.
python3 tests/compatibility-consumers/downstream/test_runner.py
python3 tests/compatibility-consumers/downstream/test_trace_socket.py
python3 scripts/run-downstream-boat.py

# Existing bounded fuzz regressions; these do not replace longer campaigns.
mise exec -- cargo test --locked -p serde_bser --lib bounded_codec_fuzz_regression -- --ignored
mise exec -- cargo test --locked -p watchman-client --test framing bounded_framing_fuzz_regression -- --ignored

# Packaging guardrails and exact candidate archives, without publishing.
bash scripts/check-release-publication-order.sh
bash scripts/test-verify-release-archives.sh
bash scripts/verify-release-archives.sh dist

# With cargo-audit already installed on the isolated qualification host.
mise exec -- cargo audit --file Cargo.lock
git diff --check
```

New campaign commands do not exist yet: add their actual invocation and artifact
locations here when implemented. Do not substitute the example commands above
for the OS guides' prerequisite, host-identity, and artifact-retention steps.
