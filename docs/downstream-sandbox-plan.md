# Downstream compatibility tests in a sandbox

Research date: 2026-09-30. Local source inspected at
`0d9bbc28356786a0b1d77802384a2847b69cf5e8`.

Test real applications against our daemon and original Meta Watchman with the
same project versions, dependencies, fixtures, and filesystem mutations.
Start on Linux x86_64 in disposable containers hosted on a Boat sandbox. This
document describes the smoke runner and the additional qualification scenarios.
The initial Boat run completed on 2026-10-01 and exposed the failures described
below.

## Run the smoke matrix

Install and sign in to the [Boat CLI](https://docs.boat.dev/quickstart), then run
from the repository root with Python 3:

```sh
python3 scripts/run-downstream-boat.py --output /tmp/watchman-downstream-results
# A smaller first run:
python3 scripts/run-downstream-boat.py --projects git jest --output /tmp/watchman-git-jest
# Review the source archive without creating a VM:
python3 scripts/run-downstream-boat.py --bundle-only --output /tmp/watchman-downstream-inputs
```

The output directory must be new. The script creates one disposable Boat VM,
builds the test image there, runs each selected project against original and
Rust Watchman, and repeats each case without a daemon as a negative control.
It downloads results and permanently deletes **only the VM it created**, even
after failure or interruption. Its two-hour TTL is a fallback cleanup deadline.
Account credentials are withheld with `--no-env`; runtime containers have no
network access, host mounts, or elevated privileges.

Inputs are the current working-tree source, including uncommitted edits,
selected by an allowlist. `source.json` records every uploaded file's SHA-256.
The image builds our daemon with Rust 1.98.1 and locked Cargo dependencies;
original Watchman is the existing checksum-pinned Ubuntu 4.9.0 package for Git,
Jest, Django, and Mercurial. Metro uses a separate `original_modern` baseline,
the checksum-pinned [Meta v2026.07.27.00 Linux release](https://github.com/facebook/watchman/releases/tag/v2026.07.27.00).
Its pin is recorded in [modern-original.json](../tests/compatibility-consumers/downstream/modern-original.json).
The existing parity profile and 4.9.0 oracle stay unchanged.
Jest 30.2.0 and Metro 0.87.0 use a committed npm lockfile. Django 6.0.6,
Mercurial 7.2.4, pywatchman 3.0.0, and their Python dependencies use hashed
requirements. Git and OS dependencies come from Ubuntu 24.04 repositories;
the manifest records their resolved versions, the shipped hook hash, binary
hashes, and the final image identity. Those OS inputs are recorded rather than
fully locked to an Ubuntu repository snapshot.

The implemented checks cover Git status versus a full scan after edits,
creation, rename, deletion, and ignored files; Jest cold/warm test discovery and
execution after changes; Django Watchman-backed HTTP reload and child PID
replacement after an atomic save; Metro live bundle refresh after an atomic
dependency edit; and Mercurial paranoid/on status versus scans and update
state commands. Successful protocol calls and subscription delivery are traced
without changing application requests or bypassing fallback behavior. Every
positive container first verifies the selected daemon PID/socket and live
edit-to-subscription delivery. Negative controls must reject the absent daemon.

`results/summary.json` lists every case; per-case directories contain results,
protocol traces, application logs, and daemon logs. Any missing case, timeout,
baseline failure, compatibility failure, or failed artifact export makes the
command exit nonzero.
The extended cases below, native macOS qualification, and existing independent
Rust-client/native watcher suites remain separate work; this smoke matrix does
not claim to implement every proposed qualification scenario.

Check orchestration without Boat using:

```sh
python3 tests/compatibility-consumers/downstream/test_runner.py
```

The initial Boat run completed all 20 cases: all 10 negative controls passed,
and Git and Metro passed against Rust Watchman. Jest retained removed/renamed
test paths in its warm cache, and Mercurial received `mode: null` for deleted
files where its client expects an integer. Django selected `StatReloader`
against Rust; its original-daemon baseline also timed out after the harness
mutated the view before its project subscription was acknowledged.

The current source retains deleted files' last-known stat metadata, reports a
separate protocol compatibility version, and waits for Django's project
subscription acknowledgment before editing the view. It also replaces and
replays a reused subscription when uniqueness enforcement is disabled, matching
both pinned upstream versions. Django refreshes its subscriptions after HTTP
requests and depends on this behavior.
The daemon also releases its state lock before the idle accept-loop sleep so
Django's short availability probe can receive a timely response.

A local rerun of the same container matrix after these fixes passed all 20
cases: both daemon lanes for each project and all 10 negative controls. The
corrected source has not yet been rerun in a Boat VM.

## Projects to test

These projects have optional Watchman integrations. They do not require
Watchman for every use, so a successful application run alone proves little.

| Order | Project and primary evidence | Integration to exercise | Runtime |
| --- | --- | --- | --- |
| 1 | [Git's bundled Watchman hook](https://github.com/git/git/blob/master/templates/hooks/fsmonitor-watchman.sample) | `core.fsmonitor` hook: CLI `watch`, `clock`, and incremental `query`; NUL-delimited change tokens and paths | Git, Perl, `JSON::PP` |
| 2 | [Jest's Watchman crawler](https://github.com/jestjs/jest/blob/main/packages/jest-haste-map/src/crawlers/watchman.ts) | `jest-haste-map`: capability negotiation, `watch-project`, cold glob queries, cached `since` queries, file metadata | Node, locked Jest dependencies |
| 3 | [Django's autoreloader](https://github.com/django/django/blob/main/django/utils/autoreload.py) | `WatchmanReloader` through `pywatchman`: `watch-project`, `clock`, filtered `subscribe`, reload after a change | Python, Django, `pywatchman` |
| 4 | [Metro's Watchman watcher](https://github.com/react/metro/blob/main/packages/metro-file-map/src/watchers/WatchmanWatcher.js) | React Native's bundler: file crawling and live subscriptions, relative roots, deletion events, requested metadata, reconnect | Node, locked Metro dependencies; no mobile SDK |
| 5 | [Mercurial's fsmonitor integration](https://book.mercurial-scm.org/read/scaling.html), verified in the [official 7.2.4 source](https://www.mercurial-scm.org/release/mercurial-7.2.4.tar.gz) | Optional `fsmonitor` extension: incremental working-copy status and comparison with a filesystem scan | Python, Mercurial and its bundled Watchman client |

Git and Jest provide small initial query tests. Django and Metro add real
subscription consumers. Mercurial adds a second VCS workload with its own
correctness comparison. These priorities are recommendations for this repo,
not upstream support claims.

## Local gaps to measure honestly

- **Django version gate:** Django rejects a Watchman `version` below `4.9`
  and selects `StatReloader`. Protocol responses now use `PROTOCOL_VERSION`
  (`4.9.0`) from [lib.rs](../crates/watchman/src/lib.rs); the
  [crate version](../crates/watchman/Cargo.toml) remains `0.2.0`. The smoke
  test still requires actual Watchman subscriptions and reload delivery.
- **Metro negotiation:** its
  [file-map implementation](https://github.com/react/metro/blob/main/packages/metro-file-map/src/index.js)
  requires `field-content.sha1hex`, `relative_root`, `suffix-set`, and
  `wildmatch`. Our advertised list contains all four. Verify negotiation and
  the subsequent live subscription rather than predicting success from the list.
- **Implemented versus qualified:** our
  [compatibility profile](compatibility-profile.json) omits `cmd-subscribe`,
  `cmd-watch`, and state-command capabilities, although
  [protocol.rs](../crates/watchman/src/protocol.rs) has command handlers for
  these paths. Missing advertisement alone does not mean a direct call fails.
  Record what each consumer actually requests. Do not alter advertisements,
  rewrite responses, or bypass application checks to make the test pass.

## Preparation and reproducibility

1. Select one released version of each project and resolve its source to an
   immutable revision. The branch links above are research evidence, not run
   inputs. Verify the selected release still has the inspected integration.
   Record the revision, archive/package integrity, runtime versions, and
   dependency lockfile digests in the run manifest.
2. Build our binaries with `cargo build --locked --release --workspace` in a
   Linux build image compatible with the runtime image. Record the current
   source revision, any working-tree diff, toolchain, and binary SHA-256.
3. Use the original Watchman already pinned in
   [compatibility-profile.json](compatibility-profile.json): Ubuntu 24.04 amd64
   `4.9.0-7build4`. Reuse the download and checksum verification in
   [the parity CI job](../.github/workflows/rust.yml). Keep its executable at
   `/opt/original/bin/watchman` and ours at `/opt/rust/bin/watchman`; leave no
   additional `watchman` executable on the ordinary runtime `PATH`.
4. Build a disposable test image containing the selected application packages,
   their dependencies, fixtures, and both binaries. Fetch dependencies during
   image preparation, using lockfiles or hashed Python requirements. Perform
   upstream build/install scripts inside the builder container with no host
   credentials or home-directory mounts. Record the final image digest.
5. Reuse the existing Python/Node/Rust consumer checks as a transport preflight.
   [The runner](../scripts/run-independent-watchman-consumers.sh) accepts an
   explicit socket and root. Install its pinned inputs inside the image;
   prebuild its Rust consumer, or provide offline Cargo caches and a writable
   target directory. Application tests then use their own locked client versions.

If a selected application cannot use its original Watchman baseline, report a
baseline failure. Metro requires `suffix-set`, which upstream documents as
[available since 5.0](https://facebook.github.io/watchman/docs/expr/suffix#suffix-set);
the local 4.9.0 run selected a fallback. The runner therefore uses the separately
pinned July 2026 original for Metro. Do not silently replace the repo's existing
parity oracle or blame Rust for an application/oracle mismatch.

## Boat execution host

Boat is a suitable host for the Linux matrix: it documents Ubuntu 24.04
x86_64 VMs, Docker/BuildKit, and installed Rust, Node, Python, and Git tooling.
Begin with one `default` VM (4 vCPU, 8 GB RAM, 50 GB workspace disk) and run the
cases sequentially in fresh containers. This reuses the planned isolation and
pinned images without introducing another orchestration system.
Sources: [machine capabilities](https://docs.boat.dev/machines) and
[quickstart](https://docs.boat.dev/quickstart).

Create it with `--no-env` so the test VM does not inherit account repositories,
secrets, or agent credentials. Use `--no-snapshots` for a disposable run, and
keep a two-hour TTL as a cleanup deadline. Export evidence before stopping:
with snapshots disabled, stopping erases the VM. These choices follow Boat's
[environment isolation](https://docs.boat.dev/environments) and
[snapshot lifecycle](https://docs.boat.dev/snapshots).

The [local runner](../scripts/run-downstream-boat.py) captures Boat's creation
JSONL, including an early sandbox ID if provisioning fails. It uses the explicit
owned ID for upload, SSH, download, and cleanup. The
[remote runner](../scripts/run-downstream-boat-remote.sh) builds the image and
executes the matrix; neither script uses `current` in automation.

The reviewed input bundle must contain the exact selected source and fixture
inputs, including any recorded working-tree changes, rather than a recursive
copy of the workstation or credential directories. Build the locked test image
inside the VM. Keep network access for dependency preparation; the application
test containers still use `--network=none`, with HTTP assertions made inside
each container. Public service exposure and coding-agent credentials are not
needed for these tests.

Boat documents remote commands, SSH, and file transfer in its
[CLI reference](https://docs.boat.dev/cli-reference). `boat exec` has a maximum
synchronous timeout of 600 seconds; use SSH for the potentially longer build
and matrix, or detached commands with status polling. A detached result is
only a pass after it reports a completed zero exit code. Preserve case logs in
`/home/user/watchman-downstream/results`, continuing through compatibility
failures so all projects get a result.

Before the matrix, record the kernel, architecture, filesystem type, tool
versions, and inotify limits. Run the existing
[Linux watcher](../crates/watchman/tests/linux_watcher.rs) and
[subscription](../crates/watchman/tests/subscription_semantics.rs) checks,
then require a real edit-to-subscription delivery check with the suite's
container mount options. Boat does not explicitly promise Watchman/inotify or
Unix-socket behavior; this preflight verifies the fit rather than inferring
qualification from its VM description.

The local runner collects results even if the remote matrix exits nonzero,
then runs `boat delete ID --yes`, which follows deletion to completion. This
avoids relying on an ambiguous terminal state after `stop` with snapshots
disabled. Artifact export and cleanup have bounded timeouts. The TTL counts
from creation, including builds, so a TTL stop
during a test is a setup failure. Boat's documented
[long-running-task behavior](https://docs.boat.dev/long-running-tasks) explains
this timer and command lifecycle. Snapshot reuse is unnecessary for the first
run; add it only if repeated dependency preparation becomes expensive.

Boat's documented machines are Linux, so native macOS FSEvents/APFS
qualification remains a separate VM/CI lane. The Boat CLI was not present on
the local workstation when this plan was updated; provisioning and execution
remain implementation steps.

## Test containers and daemon selection

Use a fresh container per project, implementation, and scenario, preferably
with a rootless Docker engine. Bake inputs into the image and use private
writable directories for fixtures, caches, sockets, and state. Disable runtime
network access; local Django/Metro HTTP requests stay inside the container.
Keep Docker's default seccomp policy, drop capabilities, and limit resources.
These settings use standard
[Docker run options](https://docs.docker.com/engine/containers/run/),
[rootless mode](https://docs.docker.com/engine/security/rootless/), and
[tmpfs mounts](https://docs.docker.com/engine/storage/tmpfs/).

The remote runner uses the following container settings with its built image:

```sh
WM_ARTIFACT_DIR=$(mktemp -d /tmp/watchman-downstream-results.XXXXXX)
docker run --rm --init --pull=never \
  --network=none --read-only --user=1000:1000 \
  --cap-drop=ALL --security-opt=no-new-privileges=true \
  --pids-limit=256 --cpus=2 --memory=2g \
  --tmpfs /work:rw,nosuid,nodev,exec,uid=1000,gid=1000,mode=0700,size=1g \
  --tmpfs /tmp:rw,nosuid,nodev,uid=1000,gid=1000,mode=0700,size=256m \
  --env HOME=/work/home --env XDG_RUNTIME_DIR=/work/runtime \
  --env TMPDIR=/tmp --env WATCHMAN_CONFIG_FILE=/work/watchman.json \
  "${WM_TEST_IMAGE:?Set the prepared image digest}" git rust positive \
  >"$WM_ARTIFACT_DIR/git-rust.log" 2>&1
```

The runner writes evidence under `/work/results`, exports a compressed archive
through stdout before exit, and decodes it on the remote host. This preserves
tmpfs contents, which disappear when a container stops. It separately retains
container stdout/stderr and its exit code. The remote host enforces a 120-second
case timeout and removes any
remaining container after a timeout. A missing result is a setup failure.
There are no mounts of the host home, repository, Watchman socket, or Docker
socket. Runtime fixtures are synthetic and disposable.

Inside each container:

1. Create `/work/home`, `/work/runtime`, `/work/bin`, and `/work/results`; write
   `{}` to `/work/watchman.json` and fixture `.watchmanconfig` files. Keep
   runtime directories owner-only and socket paths short.
2. Set `WM_BIN` to the chosen absolute binary and `WATCHMAN_SOCK` to
   `/work/runtime/daemon/w.sock`. Let Rust create and mark its socket directory;
   precreate that directory only for original Watchman. Clear inherited Watchman
   overrides and test-only startup variables. Start the daemon directly in the foreground with
   `--sockname`, explicit state/pid/log paths, and `--no-save-state`.
3. Put this small discovery wrapper first on `PATH`:

   ```sh
   #!/bin/sh
   exec "$WM_BIN" --sockname="$WATCHMAN_SOCK" --no-spawn --no-local "$@"
   ```

   The wrapper preserves the application's encoding and request arguments.
   Explicit `--sockname` works with both implementations; do not rely on every
   original client honoring `WATCHMAN_SOCK`. These are documented
   [Watchman CLI options](https://facebook.github.io/watchman/docs/cli-options).
4. Within five seconds, require `get-sockname` to return exactly the selected
   socket and `get-pid` to identify the foreground daemon. Save version and
   capability responses. Parse JSON errors as well as CLI exit codes.
5. Require an application-originated watch/query or subscription against that
   endpoint, plus the project's backend evidence below. A preflight watch alone
   is insufficient. Use existing application debug logging; where needed,
   record real client commands/responses at the test adapter's client boundary
   without mocking them or changing their results.
6. Run each mutation once, waiting on observable results with a 15-second
   deadline. Allow notification coalescing; compare final state and meaningful
   events rather than exact callback counts. Bound a whole case to two minutes.
   Save the first failed operation; do not retry failed semantic scenarios.
7. Stop application process groups, then the selected daemon, with a
   three-second shutdown grace period. Delete the container after collecting
   evidence. Never issue a bare host `watchman shutdown-server` or share state
   files between implementations.

## Application workflows and assertions

### Git: real Watchman hook and incremental status

Create a small repository and commit tracked files. Install the selected Git
release's actual `templates/hooks/fsmonitor-watchman.sample` as an executable
`.git/hooks/query-watchman`. Configure:

```sh
git config core.fsmonitor .git/hooks/query-watchman
git config core.fsmonitorHookVersion 2
git config core.untrackedCache true
```

Run `git status --porcelain=v1 -uall` twice, then after modifying a tracked file,
adding an untracked file/directory, renaming, deleting, and changing ignore
rules. At each step compare with
`git -c core.fsmonitor=false status --porcelain=v1 -uall` on the same fixture.

Require `GIT_TRACE_FSMONITOR=1` evidence that the hook ran and application query
evidence from the selected daemon, including a `since` token on a warm query.
Inspect the hook's NUL-delimited token and paths, including a filename
containing a space. Reject hook errors or scanning fallback even when status
output is correct. Keep the fixture initially unwatched so the hook's own
watch-registration path is exercised.

### Jest: cold crawl and cached changes

Use a tiny project with two test files and a shared module. Run the installed
Jest CLI with `--watchman=true --listTests --json`, followed by
`--watchman=true --runInBand`; use a case-local `cacheDirectory`. Mutate test
files and shared code, reuse that cache, and assert the discovered test set and
test outcomes reflect additions, removals, renames, and edits.

Add a nested project under a parent `.watchmanconfig` to test `watch-project`
root consolidation. Require actual `watch-project` and `query` calls, including
a `since` query on a warm run. Fail on the Node-crawler retry path in
[Jest's crawler dispatcher](https://github.com/jestjs/jest/blob/main/packages/jest-haste-map/src/crawlers/index.ts),
not just stderr strings. Unit tests that mock `fb-watchman` do not qualify.

### Django: backend selection, then development reload

Install Django and pinned `pywatchman` in the sandbox. Start a minimal
`manage.py runserver 127.0.0.1:8000 --nothreading` fixture with autoreload logging
enabled. Require `WatchmanReloader`, acknowledged subscriptions, and actual
subscription delivery. Edit an imported view and assert the response changes
and the serving child restarts. Then introduce and repair a syntax error;
require recovery. Test an atomic save and a watched template change using
Django's template-directory watching behavior.

Fail if Django chooses `StatReloader`; do not count polling reloads as Watchman
success. Wait for the project file subscription acknowledgment before mutating
the view: a subscription to an imported dependency does not establish readiness.

### Metro: live bundle changes without a mobile build

Start a minimal JavaScript Metro server with `resolver.useWatchman=true`, one
entry file, and an imported module. Set project-local caches and enable
`Metro:WatchmanWatcher` debug logging. Confirm a successful initial bundle;
change an export and request another bundle from the same running server.
Require changed bundle content and a real Watchman subscription event.

Test file creation/deletion and recovery of a missing import, an atomic save,
and an additional `watchFolders` directory under a common marked parent.
Require the four capability checks listed above and a successful
`watch-project` → `clock` → `subscribe` sequence with requested metadata.
Reject another watcher backend. In a separate recovery case, restart the
daemon on the same isolated socket and check reconnect/resubscribe and a
subsequent edit, comparing behavior with the original daemon.

### Mercurial: fsmonitor against a full scan

Start with Mercurial 7.2.4: its
[official source archive](https://www.mercurial-scm.org/release/mercurial-7.2.4.tar.gz)
was read directly for this research, with SHA-256
`85839e0f39e6cb893a88932aa36ef661759f3c5c5de4551ad26bd9df53cb71a2`.
Its `hgext/fsmonitor/__init__.py` documents paranoid comparisons and contains
the query/fallback and update-state paths; `watchmanclient.py` implements
explicit executable selection.

Create a repository with two commits. Enable `extensions.fsmonitor` in its
isolated configuration, set `fsmonitor.watchman_exe=/work/bin/watchman`, and
begin with `fsmonitor.mode=paranoid`, which checks Watchman-derived status
against a normal scan. Preserve its bundled client rather than replacing it
with our Python preflight client.

Compare status after tracked modifications, unknown files, renames, removals,
ignore-rule changes, and switching between the two commits. Capture
`hg --debug status` and real Watchman requests. Require no fsmonitor mismatch,
unavailable warnings, or `fsmonitor: fallback to core status` debug entries.
Repeat in `fsmonitor.mode=on`, comparing each result
with `hg --config extensions.fsmonitor=! status` so paranoid mode cannot mask
a bad incremental result. Treat update-state behavior as a separate scenario:
require successful state-enter/state-leave responses as well as correct status,
because the extension can swallow state-command errors.

## Proving the harness and reporting results

For each adapter, run a separate negative control with its selected socket
unavailable and auto-spawn disabled. The **harness** must reject the result as
missing Watchman evidence, even if the application succeeds through fallback.
This control checks the assertions; it is not a product compatibility result.

Report one row per project/scenario with both implementations' results,
selected versions/digests, backend evidence, normalized application output,
and the first divergent operation. Do not compare opaque clocks, PIDs,
timestamps, or random subscription identifiers across runs.

- **Pass:** both runs use the selected daemon and satisfy the application
  assertions, with equivalent user-visible results.
- **Compatibility failure:** original Watchman passes; ours fails selection,
  negotiation, behavior, delivery, or recovery.
- **Baseline failure:** the original daemon also fails; investigate the chosen
  project/oracle combination before attributing it to our implementation.
- **Setup failure:** missing dependencies, sandbox limits, timeouts, or absent
  evidence prevent qualification. A skipped or mocked test is not a pass.

Keep any Django backend fallback visible as a failure. Continue the other
cases to collect evidence, but do not turn a partial run into a blanket
compatibility claim. Existing parity and Unison tests remain separate evidence.

## Remaining qualification work

1. Rerun the corrected matrix in a disposable Boat VM. The initial Boat run
   exercised provisioning; local container reruns do not establish a passing
   Boat result for the corrected source.
2. Extend the implemented application smoke tests with the recovery, nested-root,
   syntax-repair, and template scenarios proposed above. Existing independent
   Rust-client and native watcher suites remain separate checks.
3. Run the complete matrix manually in CI, preserving failure logs. Promote
   stable passing cases to pull-request checks; keep recovery/extended cases
   scheduled until their runtime is understood. Schedule creation is a future
   implementation step, not an action performed by this plan.
4. Repeat passing workflows in disposable native macOS VMs for FSEvents and
   case-insensitive/case-sensitive APFS. A Linux container on a Mac exercises
   Linux notifications and does not establish macOS behavior.

The smoke matrix covers Git and Jest against both daemons, followed by Django
reloads, a real Metro subscription workload, and Mercurial status updates.
Add large-repository benchmarks or full mobile builds only after these cases
identify a concrete need.
