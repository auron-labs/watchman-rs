# Linux beta qualification plan

Use this guide to qualify a release candidate on Linux x86_64. Run the source,
real-application, and packaged-binary checks against the same revision. A pass
in one layer does not replace the others.

The campaign covers the daemon, standalone Rust client, BSER codec, and
`unison-fsmonitor`. Sections 1–5 contain existing qualification commands.
Sections 6–10 specify additional harness work and experiments required for
this extended beta campaign; they are planned coverage, not completed tests.
Finish with the release decision in section 11.

## Freeze the candidate and scope

Use one clean, committed candidate throughout the campaign. Record source,
toolchain, dependency lockfiles, binary hashes, and release archive hashes.
After a blocking fix, rerun its reproducer, affected experiments, and the final
qualification gates against the resulting candidate.

Keep the beta claim within the [compatibility boundary](../compatibility.md):
owner-only local operation on explicitly qualified platforms. This plan
qualifies Linux x86_64 with inotify. Follow the separate
[macOS](macos.md) and [Windows](windows.md) guides for native platform evidence.
Linux containers on macOS do not establish FSEvents behavior.

Use the checksum-pinned Watchman 4.9.0 oracle for the declared parity gate.
Metro uses the downstream runner's separately pinned modern upstream baseline.
Keep additional modern-upstream experiments separate; do not replace the
declared oracle to make failures disappear.

The downstream guide records a full local Docker pass on 2026-10-06. Treat
that as historical evidence, not qualification of this candidate or a VM rerun.

## Prepare an isolated host

Use a disposable Ubuntu 24.04 x86_64 VM for the pinned upstream parity lane.
Other Linux hosts can run the source tests, but do not substitute a different
upstream Watchman package for the declared oracle.

Start with approximately 8 vCPUs, 16 GiB RAM, and 100 GiB disk. These are proposed
starting resources; measure actual usage and record any changes. Use fresh VMs
or reset snapshots between source/parity, application, stress/fault, and clean
packaged-runtime lanes. Give each daemon explicit binary, socket, state, and
runtime paths. Fetch dependencies during setup and run workloads offline where
practical, without host credentials or home-directory mounts.

The downstream runner uses tmpfs fixtures and a two-hour Boat VM TTL. Add
disk-backed ext4 experiments for filesystem qualification. Run overnight soaks
in separately managed disposable VMs with sufficient lifetime; the existing
Boat runner cannot host a 24-hour soak unchanged. Export evidence before VM
deletion and verify cleanup of only the VMs and processes owned by the campaign.

Install stable Rust with `rustfmt` and `clippy`, Git, Bash, Python 3 with pip,
Node.js with npm, and Unison. The parity setup also needs `curl`, `sha256sum`,
and permission to install apt packages. Install and sign in to the
[Boat CLI](https://docs.boat.dev/quickstart) only if running the downstream matrix.
Boat creates a billable VM; the runner deletes only the VM it creates.

Run every command below from the repository root, as an ordinary user.
Examples use `mise exec --` for Cargo. Without mise, omit that prefix and use
stable Rust directly. Keep the checkout path short: helper fixtures create
Unix sockets beneath `target/`, and socket paths have a platform length limit.

Do not use a production checkout, daemon, socket, or statefile. Process tests
own isolated fixtures and child processes. Do not issue a bare host
`watchman shutdown-server` to clean up tests.

Start a Bash session and record the candidate and host:

```sh
set -euo pipefail
qualification_dir=$(mktemp -d /tmp/wm-e2e-linux.XXXXXX)
git rev-parse HEAD > "$qualification_dir/revision.txt"
git status --short > "$qualification_dir/worktree.txt"
git diff --binary > "$qualification_dir/worktree.patch"
uname -a > "$qualification_dir/host.txt"
findmnt -T . >> "$qualification_dir/host.txt"
mise exec -- rustc -Vv > "$qualification_dir/toolchain.txt"
mise exec -- cargo -V >> "$qualification_dir/toolchain.txt"
unison -version > "$qualification_dir/unison.txt"
```

For final qualification, use a clean, committed candidate. A diff does not
capture untracked file contents; if testing development changes, retain those
inputs separately. Copy this evidence directory to durable storage when done.

## 1. Build and run the source gate

Run the [clean-checkout gate](../testing.md#clean-checkout-gate):

```sh
mise exec -- cargo metadata --locked --format-version 1 > /dev/null
mise exec -- cargo build --locked --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --locked --workspace --all-targets -- -D warnings
mise exec -- cargo test --locked --workspace --doc
mise exec -- cargo test --locked --workspace --tests -- --test-threads=1
```

Build before process tests, even when `target/debug/watchman` already exists.
The helper fixtures reuse that binary and otherwise can test stale daemon code.
Keep process suites serialized because some tests change environment variables.

The workspace run includes daemon startup, framing, query/subscription behavior,
native helper notifications, and helper recovery. To isolate a failure, rerun
the relevant target with output enabled:

```sh
mise exec -- cargo test --locked -p watchman --test daemon_lifecycle -- --test-threads=1 --nocapture
mise exec -- cargo test --locked -p watchman --test linux_watcher -- --test-threads=1 --nocapture
mise exec -- cargo test --locked -p unison-fsmonitor --test protocol_process -- --test-threads=1 --nocapture
mise exec -- cargo test --locked -p unison-fsmonitor --test notify_e2e -- --test-threads=1 --nocapture
mise exec -- cargo test --locked -p unison-fsmonitor --test watchman_e2e -- --test-threads=1 --nocapture
```

The Linux watcher target includes classification/recrawl regressions; it does
not alone establish live application delivery. Use the acceptance and parity
checks below for that evidence.

Also run the release guardrails and dependency audit from CI:

```sh
bash scripts/check-release-publication-order.sh
bash scripts/test-verify-release-archives.sh
mise exec -- cargo install cargo-audit --locked
mise exec -- cargo audit --file Cargo.lock
```

Installing `cargo-audit` changes the user's Cargo tools. Do this on the disposable
host, or use an existing installation. Save command output and exit status;
inspect any advisory rather than treating a failed audit as a pass.

## 2. Run real Unison with each backend forced

These ignored tests start real `unison -repeat watch` processes, discover the
helper, and require a file change to synchronize without restarting Unison.
The Watchman run also checks registration with its isolated daemon.

```sh
UNISON_BIN="$(command -v unison)" UNISON_FSMONITOR_BACKEND=notify \
  mise exec -- cargo test --locked -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1 --nocapture \
  2>&1 | tee "$qualification_dir/unison-notify.log"
UNISON_BIN="$(command -v unison)" UNISON_FSMONITOR_BACKEND=watchman \
  mise exec -- cargo test --locked -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1 --nocapture \
  2>&1 | tee "$qualification_dir/unison-watchman.log"
```

Each command must execute and pass the acceptance test. Missing Unison or an
ignored test left unrun is a missing gate, not success. The downstream Unison
scenario below forces only the Watchman backend and cannot replace both runs.

Record helper protocol, native-backend, Watchman-backend, and real-Unison
results separately. The ignored real-Unison test proves helper discovery and
a synchronized change; it does not establish the extended synchronization,
overflow, or soak coverage specified below.

## 3. Run pinned upstream parity and independent clients

The primary development target is now the modern source revision. Build and
run it using [the modern oracle guide](modern-oracle.md), preserving its receipt
and a separate parity log. Its initial failures still need classification;
the target declaration is not modern qualification evidence.

Also retain the explicit legacy regression lane below. Do not run the 4.9
package as the modern oracle.

The following installation replaces the VM's system Watchman package. Run it
only on the disposable Ubuntu host, not a workstation using upstream Watchman.
The hashes come from the [compatibility profile](../compatibility-profile.json).

```sh
curl --fail --location --retry 3 \
  --output "$qualification_dir/watchman.deb" \
  https://archive.ubuntu.com/ubuntu/pool/universe/w/watchman/watchman_4.9.0-7build4_amd64.deb
echo "b043bdeaef144ea68fe8423d2e19fa7c3c9b40789609d8bdc3925d62af144ec2  $qualification_dir/watchman.deb" | sha256sum --check
sudo apt-get update
sudo apt-get install -y "$qualification_dir/watchman.deb"
echo '2200f65fcfe997b91648ea44c003037fce03105368b599489f7c9c3c1d87410f  /usr/bin/watchman' | sha256sum --check
bash scripts/install-pinned-watchman-consumers.sh
WATCHMAN_PARITY_TARGET=legacy WATCHMAN_CPP_BIN=/usr/bin/watchman WATCHMAN_PARITY_LOG="$qualification_dir/parity.log" \
  bash scripts/run-compatibility-parity.sh
```

The consumer installer replaces user-installed Python client dependencies,
installs locked npm dependencies, and fetches the pinned Rust consumer.
The parity wrapper requires the exact oracle and scenario set, rejects skips,
and runs each semantic scenario once. It also exercises installed Python,
Node, and Rust clients against both isolated daemons. Preserve `parity.log` and
the first failure's traces; readiness polling is not permission to retry a
failed semantic scenario until it passes.

## 4. Run the real-application matrix

Check orchestration locally, then run all projects on Boat:

```sh
python3 -m unittest discover -s tests/compatibility-consumers/downstream -p 'test_*.py'
python3 scripts/run-downstream-boat.py --output "$qualification_dir/downstream"
```

The output directory must not already exist. The default selects Git, Jest,
Django, Metro, Mercurial, Unison, watchman-make, and Buck2. Require all 32 cases,
including 16 missing-daemon negative controls, and all eight parity comparisons
covering 63 application scenarios. Check `downstream/results/summary.json`,
per-case results, logs, traces, and exit codes. A partial project selection or
`--bundle-only` is not a full matrix pass.

The runner uploads allowlisted working-tree inputs, including uncommitted
changes; `source.json` records their hashes. Keep that manifest, image identity,
dependency manifest, and case artifacts together. See the
[downstream sandbox guide](../downstream-sandbox-plan.md) for isolation, pinned
application versions, and baseline-failure handling. This lane qualifies Linux
application behavior, not macOS or Windows notifications.

## 5. Verify the packaged candidate

Obtain the exact candidate's archives and `checksums.txt` in `dist/`, without
mixing versions. Follow the [release build configuration](../../.goreleaser.yaml)
and [release workflow](../../.github/workflows/release.yaml) when preparing them;
do not publish just to obtain test artifacts. Archives must include `LICENSE`
and both binaries under one top-level directory.

```sh
bash scripts/verify-release-archives.sh dist \
  2>&1 | tee "$qualification_dir/archive.log"
```

The verifier checks the complete checksum/archive set, then executes exactly
one host-native archive. On Linux x86_64, that must be the Linux x86_64 archive.
It checks packaged discovery/auto-spawn, watch/query, subscription acknowledgement
and initial delivery, forced Watchman helper startup, diagnostics, shutdown,
and optional-state removal. It does not run real Unison or prove a post-edit
subscription event; keep the earlier E2E gates.

Require zero exit status for every gate and retain the tested archive hashes.
Record any skipped, unavailable, or failed check explicitly. A configured CI
job or an earlier sandbox pass does not qualify a different candidate.

## 6. Add seeded randomized differential testing

Build a small replayable harness around isolated daemon processes and existing
fixtures. Reuse the comparison patterns in
[the parity tests](../../crates/watchman/tests/cpp_smoketest/main.rs).
Create equivalent trees for Rust and upstream, then replay identical seeded
operations. Keep filesystem mutation logs and wire traces for every run.

Cover file creation, append, truncation, overwrite, deletion, recreation,
atomic saves, file/directory moves, and deep subtree creation/removal. Include
symlinks, hard links, permissions, spaces, Unicode, and Linux byte paths. Change
ignore rules and configuration using their documented reload semantics.
Interleave queries, subscriptions, named cursors, triggers, disconnects, and
restarts with mutations.

At checkpoints, use supported synchronization barriers before comparing:

1. Rust query results with upstream query results.
2. Each daemon's full result with an independent filesystem walk.
3. State reconstructed from subscription batches with a synchronized full query.

Normalize roots, opaque clocks, PIDs, and inherently variable timestamps only
where justified. Preserve response shapes, field types, errors, deletion
information, and freshness flags. Do not require identical event counts or
batching; watcher coalescing is valid. Require correct observable state and
conservative recovery when continuity is lost.

Start with 100 seeds of 1,000 mutations on small and medium trees, then selected
runs on 100,000-file fixtures. This is an initial campaign budget, not existing
coverage. Minimize each failure into a deterministic regression. Preserve the
first failure even when diagnostic reruns succeed.

## 7. Exercise daemon faults and recovery

Run each fault in an isolated fixture. Check recovery and a subsequent edit or
request, rather than accepting reconnection alone.

| Fault | Required evidence |
| --- | --- |
| Graceful restart or SIGKILL during activity | Correct post-restart state and freshness handling |
| Root deletion, rename, and recreation | Correct lifecycle response and successful re-registration |
| Inotify watch or queue exhaustion | Explicit failure or conservative resynchronization |
| Slow subscription reader or abrupt disconnect | Bounded resources and responsive unrelated clients |
| Malformed, truncated, oversized, fragmented requests | No panic, runaway allocation, or session corruption |
| Disk full, unwritable or corrupt state | Documented conservative behavior and no destructive overwrite |
| Failed/slow triggers or heavy trigger output | Correct scheduling, cleanup, and persistence semantics |
| Concurrent startup or stale socket/discovery files | Correct ownership and daemon selection |
| Runtime-path permission and symlink attacks | Owner boundary retained; unrelated files remain intact |

Existing Linux watcher regressions inject overflow classifications. Add a live
overflow experiment with evidence that the kernel actually reported overflow.
An unsuccessful attempt to induce overflow leaves that experiment unrun.
Restrict sysctl changes and resource exhaustion to disposable fault VMs.

Persistence checks must respect the contract: clean same-version restart is
supported; crash durability and upstream state import are not promised.

## 8. Qualify unison-fsmonitor independently

Treat helper correctness as a release gate of its own. Use
[the shared process fixtures](../../crates/unison-fsmonitor/tests/common/mod.rs)
for new tests. They own endpoints, root markers, and child cleanup. Serialize
environment-sensitive tests and build the workspace before process tests.

### Protocol and backend invariants

Extend existing tests where needed to establish these invariants under load:

- Every V1 command, wrong arity, malformed input, unsupported version, oversized
  line/argument, EOF, and broken stdout has the specified result. Diagnostics
  stay on stderr; stdout remains protocol-only.
- Watch activation finishes before `OK`. An edit immediately after `OK` is
  observed. Concurrent event arrival and pending-change drains lose no change.
- Logical replicas have independent drains. Shared physical watches remain
  active until their last owner resets, then release their resources.
- File paths, missing start paths, nested roots, and followed links route changes
  correctly. Repeated START/RESET/WAIT cycles do not leak subscriptions or watches.
- `auto` falls back only during initial selection. Forced `watchman` cannot pass
  through native fallback. An active backend never changes during recovery.

Exercise the documented 64 KiB protocol-line and 16 KiB decoded-argument bounds.
Verify that exceeding the 256-event queue or 4,096 pending-path limit schedules
a whole-replica rescan. Use deterministic limit injection where appropriate,
then add a live burst experiment; record injected and live evidence separately.
See [helper configuration](../configuration.md#unison-fsmonitor) for the contract.

### Watchman outage and path recovery

Exercise graceful restart, SIGKILL, prolonged unavailability, and repeated
outages. Preserve the canonical logical watch target across recovery. Include
deletion of a watched nested directory during an outage, ancestor-based
resubscription, recreation of the original path, and a further observed edit.
Require a conservative whole-replica rescan after the connection gap.

Validate bounded retry exhaustion as an explicit V1 failure and unsuccessful
exit. Successful reconnection must restore watches and deliver later edits.
Retain regressions for deleted nested paths; do not weaken their assertions.

### Real Unison acceptance matrix

Run the same image-built helper and pinned Unison version in these three lanes:

| Lane | Selection and evidence |
| --- | --- |
| Native notify | Force `notify`; make Watchman unavailable and prove synchronization |
| Rust daemon | Force `watchman`; prove connection to the explicit Rust endpoint |
| Original daemon | Force `watchman`; prove connection to the pinned original endpoint |

The existing downstream Unison scenario covers the two daemon lanes using the
same Rust helper. It does not compare two helper implementations or establish
native-notify behavior. The existing ignored Cargo acceptance test starts the
repository daemon; an upstream endpoint requires extending the acceptance
harness, not merely changing `WATCHMAN_CPP_BIN` for that test.

For each lane, exercise initial sync, edits from either replica, atomic saves,
rename/delete, nested subtree creation/deletion, permission changes supported
by the selected Unison configuration, and repeated quiet/burst cycles. Avoid
simultaneous conflicting edits in the convergence workload. Add explicit
conflict cases with expected Unison outcomes separately.

Compare both replicas' paths and content hashes after synchronization. Compare
metadata only where the Unison configuration promises to synchronize it.
Require changes to propagate while Unison remains in `-repeat watch`; restarting
the application or falling back to periodic scanning cannot satisfy this check.
Observe helper selection and event delivery, and retain protocol traces without
rewriting traffic. Test missing-helper and missing-daemon negative controls;
verify that fallback cannot make a forced-backend failure appear successful.

## 9. Measure scale, concurrency, and soak stability

Use release binaries and equivalent limits for Rust and upstream. Start with
1,000, 10,000, and 100,000 files, multiple roots, and 1, 10, and 50 clients.
Alternate daemon run order and separate cold from warm measurements.

Measure initial crawl/readiness, query latency, mutation-to-observation p95/p99,
CPU, RSS, descriptors, threads, watch counts, restart recovery, and resource
reclamation. Include metadata queries, content hashing, subscriptions, and
trigger workloads. Set absolute latency/memory budgets before qualification
runs and investigate repeatable upstream-relative slowdowns.

Run a minimum 24-hour mixed daemon workload per comparison lane. Include quiet
periods, bursts, client churn, planned restarts, and periodic independent
filesystem checks. Require no stale state, deadlocks, or sustained unexplained
resource growth.

Also run 24-hour real-Unison workloads in all three helper lanes from section 8.
Use sequential nonconflicting changes from both replicas, periodic tree/hash
comparisons, and reset/re-registration cycles. In daemon lanes, include planned
outages within the recovery budget. Exercise longer outages separately as
expected explicit failures. Track helper resources separately from Unison and
daemon resources so a helper leak cannot be hidden in aggregate measurements.

## 10. Expand fuzzing and packaged acceptance

Run the existing bounded codec fuzz regression explicitly (the corrupted-frame
framing check runs in the normal `watchman-client` suite):

```sh
mise exec -- cargo test --locked -p serde_bser --lib bounded_codec_fuzz_regression -- --ignored
```

Then add longer, time-bounded campaigns for BSER/framing boundaries, fragmented
and concatenated requests, JSON/query validation, and adversarial live-daemon
input followed by valid requests. Extend helper V1 input fuzzing to protocol
state transitions and size bounds. Retain seeds and failing inputs. Use
sanitizers where supported, especially around native watcher/FFI boundaries.
Longer campaigns require additional harness work; the existing scheduled
bounded regressions do not establish their coverage.

After section 5, test the exact packaged binaries in a clean runtime VM:

- Receive a subscription event after a new filesystem edit.
- Run real Unison with the packaged helper, forcing `notify` and `watchman`
  separately. Select the extracted helper explicitly; Cargo acceptance uses
  its built helper and cannot establish archive behavior.
- Repeat restart/path recovery and verify later synchronization.
- Exercise installation paths containing spaces and helper sibling discovery.
- Switch from upstream to Rust, then roll back using separate runtime/state
  paths and the documented [clean-switch procedure](../compatibility.md#restart-persistence-and-clean-switching).

Record archive hashes and executable paths for each packaged acceptance run.
Do not publish artifacts merely to obtain test inputs.

## 11. Make the beta release decision

| Criterion | Required result |
| --- | --- |
| Source, parity, applications, Unison, archives | Complete pass for the exact candidate |
| Randomized comparisons | No unresolved reproducible divergence within the declared scope |
| Fault recovery | No silent loss of correctness; recovery or explicit failure |
| Helper protocol, backends, real synchronization | All three acceptance lanes and helper invariants established |
| Protocol robustness | No unresolved crash, hang, or unbounded-resource defect |
| Daemon and helper soaks | No stale state or sustained unexplained resource growth |
| Packaged installation and rollback | Tested using the actual candidate artifacts |
| Platform claims | Supported by native execution evidence |
| Known limitations | Documented and reflected in release claims |

Classify failures as implementation, upstream baseline, harness, or setup
failures. Preserve the first failure and its reproducer. A baseline failure,
missing prerequisite, timeout, unavailable artifact, or skipped test leaves
qualification incomplete. Diagnostic reruns do not erase the original result.

Produce one durable evidence bundle containing manifests, command output and
exit codes, exact scenario counts, logs, traces, seeds, minimized reproducers,
resource measurements, tested archive hashes, and a pass/fail/unrun table.
Record the final release verdict and every unresolved limitation. Repeat native
qualification on macOS Intel and arm64 before including those platforms in the
beta claim; the repository currently lacks a native macOS eight-project runner.
