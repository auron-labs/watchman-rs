# Downstream compatibility tests in a sandbox

Research date: 2026-09-30. Local source inspected at
`0d9bbc28356786a0b1d77802384a2847b69cf5e8`.

Test real applications against our daemon and original Meta Watchman with the
same project versions, dependencies, fixtures, and filesystem mutations.
Start on Linux x86_64 in disposable containers hosted on a Boat sandbox. This
document describes the eight-project real-application runner and its scenarios.
The initial Boat run completed on 2026-10-01 and exposed the failures described
below. The earlier five-project smoke matrix passed all 20 cases in Boat on
2026-10-05; that result does not qualify the expanded matrix below.

## Run the application parity matrix

Install and sign in to the [Boat CLI](https://docs.boat.dev/quickstart), then run
from the repository root with Python 3:

```sh
# Complete default: all eight projects, 32 cases.
python3 scripts/run-downstream-boat.py
# Exercise the three added projects (12 positive/negative cases):
python3 scripts/run-downstream-boat.py --projects unison watchman-make buck2
# A smaller first run:
python3 scripts/run-downstream-boat.py --projects git jest
# Review the source archive without creating a VM:
python3 scripts/run-downstream-boat.py --bundle-only
```

The output directory must be new. The script creates one disposable Boat VM,
builds the test image there, runs each selected project against original and
Rust Watchman, compares their normalized application results scenario by
scenario, and repeats each case without a daemon as a negative control.
It downloads results and permanently deletes **only the VM it created**, even
after failure or interruption. Its two-hour TTL is a fallback cleanup deadline.
Account credentials are withheld with `--no-env`; runtime containers have no
network access, host mounts, or elevated privileges.

Inputs are the current working-tree source, including uncommitted edits,
selected by an allowlist. `source.json` records every uploaded file's SHA-256.
The image builds our daemon with Rust 1.100.0 and locked Cargo dependencies;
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

The default selection runs eight projects in 32 cases: a positive and negative
control for each of two daemon lanes per project (Metro's original lane uses
the separately pinned modern baseline). Positive runs cover 63 application
scenarios per daemon:

| Project | Scenarios |
| --- | --- |
| Git (8) | Cold/warm status, edits/creation/ignored files, rename/deletion, ignore-rule changes, nested creation/deletion, daemon restart recovery; every status compared with a full scan |
| Jest (8) | Cold/warm discovery, test execution, creation, rename/deletion, shared-module edits and execution, nested project root consolidation, daemon restart with a reused cache |
| Django (5) | Watchman backend selection and initial HTTP response, atomic-save reload and child replacement, syntax-error reporting, syntax repair, template cache refresh without restarting the child |
| Metro (7) | Initial bundle and nested-root consolidation, atomic save, module creation/deletion, missing-import recovery, external watchFolder edit, daemon outage and recovery followed by another edit; compare whether an application restart is needed |
| Mercurial (14) | Cold/warm status, edits/creation/ignored files, rename/deletion, ignore-rule changes, revision update with state-enter/state-leave, daemon restart recovery; repeated in paranoid and on modes with full-scan comparisons |
| Unison (8) | Initial sync, edits from each replica, atomic save, rename/delete, nested subtree creation/deletion, daemon restart and a further synchronized edit |
| watchman-make (6) | Initial command, matching/nonmatching edits, nested glob creation, atomic save, settled edit burst |
| Buck2 (7) | Cold/warm build, edit/create/rename-delete/directory mutations, daemon recovery; compare build output and native event-log evidence |

The original five-project scope remains 42 scenarios; the three additions add
21 scenarios (8 Unison, 6 watchman-make, 7 Buck2). Negative controls add no
application scenarios.

The common preflight traces daemon selection, endpoint/version, and live
edit-to-subscription delivery. Python and Node client calls are observed at
their client boundaries; Unison helper traffic is observed through a
byte-transparent wiretap. These observers do not change requests, responses,
or fallback behavior. Buck2 is not protocol-traced: its native event logs
verify the Watchman provider, connected version, filesystem change events,
action counts, and build-daemon reuse. Negative controls must reject the absent
daemon.

`results/summary.json` lists every case and a `parity` comparison for each
project. Per-case directories contain normalized `scenarios.json` results,
protocol traces, application logs, and daemon logs. Parity compares application
results rather than opaque clocks, PIDs, or raw bundles. Any missing scenario,
application-output difference, timeout, baseline failure, compatibility failure,
or failed artifact export makes the command exit nonzero. The report preserves
the first failed or divergent scenario. Negative controls remain mandatory.
The first expanded run passed Git (8 comparisons), Jest (8), Mercurial (14),
and all 10 negative controls. Django and Metro then exposed fixture issues:
Django's URLconf syntax-error fixture lost the failed view from its initial
subscription, and Metro's `watchFolders` omitted the app directory. The
fixtures were changed to exercise syntax repair in an installed app's model
and to include the Metro app directory. The historical failed run in
`downstream-test-run/` records a Django original-baseline timeout at
`template-change` and both Metro lanes failing at `daemon-recovery`; its Metro
traces include an unhandled `ECONNRESET`. The runner now recognizes that socket
error under the requested-restart, first-application, and native unhandled
Watchman-error gates, with local regression coverage.

The earlier provided matrix in `test-run/` is the eight-project, 32-case run
captured before the subsequent local rerun below; it supersedes the earlier
five-project, 20-case description of that directory. Its summary records 29
passing cases and three positive baseline failures:
Django/original at `atomic-save`, and both Unison lanes at `daemon-recovery`.
All 16 negative controls passed. Six projects completed parity comparisons for
50 scenarios; both Metro lanes completed `daemon-recovery` with
`WATCHMAN_RECONNECTED` and `application_restarted: true`. The 161-file
`source.json` includes Unison, watchman-make, and Buck2. The older five-project
20-case result remains historical and does not establish the three added
projects. This saved `test-run/` result is not the outcome of the later run:
that fresh Docker matrix passed all 32 cases, as recorded below. Native macOS
and the independent protocol/Rust-client/native watcher suites remain separate
from these Linux real-application comparisons.

The Django baseline timeout is a harness race, not a missed original-daemon
notification. In the failing original run, `trace.jsonl` received `views.py`
while Django was refreshing subscriptions; repeated HTTP polling emitted many
`request_finished` signals, while `django.log` never recorded Django processing
the file notification. The local fix waits for the existing
`observe_django()` watch-update marker after the last HTTP request before each
relevant edit, then waits for both the traced Watchman event and Django's native
`notified as changed`/reloader restart before fetching the next page. The
template case likewise waits for its handler before its single response check.
On 2026-10-06, the actual Docker image built from the current source ran all
five Django scenarios successfully against both original and Rust Watchman;
both missing-daemon controls also passed. Each positive lane recorded just
four completed HTTP requests (initial page, atomic-save, syntax repair, and
template refresh), and the atomic-save and syntax-repair requests came after a
new `WatchmanReloader` had started. Logs, traces, and per-case results are in
`/tmp/opencode/watchman-smoke-fixes/`. This targeted local result does not
replace or qualify the separate 32-case matrix. The image-built
`run.py` and `trace_clients.py` hashes were respectively
`609e8ab2a1ba9f9396bd866fa7c3355386462081d8b3ed1d8a4d40c9f91db6ad` and
`1d12a1b10cd831cf5b4c3bd3d697fd47ba3575cffc7277595f68095304055767`, matching
the checkout used for the rerun below.

### Added-project integration scope and local Docker result

Unison is exercised with real `unison -repeat watch`, but it does not speak the
Watchman protocol directly. Both daemon lanes force the same image-built Rust
`unison-fsmonitor` helper to its Watchman backend; a byte-transparent observer
records helper protocol traffic. The lanes therefore compare that helper
against each daemon, not Unison's native notification backend or two different
helper implementations. The independent Unison acceptance tests still force
`notify` and `watchman` separately; see [testing](testing.md).
`watchman-make` and Buck2 are direct Watchman integrations. watchman-make uses
the Ubuntu Watchman package's executable and locked Python `pywatchman`; Buck2
uses its native Watchman file-watcher provider and event log.

The added inputs are pinned as follows. Buck2's release-date artifact and
source commit are `2026-10-01` and
`2484d70a6f8a5b1f26cbdfdbd7758c9c5b746f49`; its compressed archive SHA-256 is
`828aba01bf80e8ba50ed27d89be86efe0246b3807c3d040e1ea7b4810a55fb78` and the
built image recorded executable SHA-256 is
`8507b6d1c786c2978df9667138a23949eb5291785e7e5ae97f764560bb1a01b7`.
Unison was resolved by Ubuntu 24.04 apt as package `unison-2.53`
`2.53.3-2build2` (Unison 2.53.3); that OS package version is recorded but is
not independently checksum-pinned. This is the version in the added-project
Docker image manifest; the separate local Unison run logged Unison 2.53.7.
Do not conflate those environments. Ubuntu's apt-resolved
`python3-pywatchman` `4.9.0-7build4` package supplies
`/usr/bin/watchman-make`; its installed script SHA-256 is
`10adc69e314da8b1db2091697d64f27399a743cbc2cb88aa3483e8989f635214`. That
utility package is not independently checksum-pinned. The original Watchman
daemon is a separate `watchman` `4.9.0-7build4` package, checksum-pinned at
`b043bdeaef144ea68fe8423d2e19fa7c3c9b40789609d8bdc3925d62af144ec2`.
watchman-make and Django use the locked virtualenv client `pywatchman==3.0.0`,
installed from the hash-locked source archive
`efd32a17391a5872118c55041da71a20960e46ba4b73440c24efac287eea911e` in
[requirements.txt](../tests/compatibility-consumers/downstream/requirements.txt).

The earlier added-project Docker run (before the local Unison helper fix below)
ran the actual Docker build and all 12 new-project cases from an
allowlisted source bundle (revision `fecec9f2cb1d73d5969f96b0c9b5a4be63f2edb8`,
161 uploaded file hashes) on Linux x86_64. The built image digest was
`sha256:23da4f355997819f2948ee7148c38f5d090e83494000acaea0c71911cc00e20f`.
All four watchman-make cases and all four Buck2 cases passed, including both
negative controls; parity compared all 6 watchman-make and 7 Buck2 scenarios.
Buck2 event logs identify its Watchman provider and version 4.9.0, capture
edit/create/rename/delete/nested-directory changes, retain one Buck2 daemon,
and report zero actions on the warm build. Both Unison negative controls
passed, but both positive daemon lanes failed at `daemon-recovery`: the nested
subtree was created and deleted successfully on both replicas, then the helper
exhausted bounded recovery while resolving `CanonicalPath` values for the now-
deleted logical nested watch paths. The Rust-lane trace contains three
successful post-restart `version` calls but no following `watch-project`; the
original-lane helper also exhausts recovery. These are real helper failures,
not skipped scenarios or a daemon parity pass. Preserve
the complete artifacts under
`/tmp/opencode/new-smoke-context-fixed/watchman-downstream/results/`; do not
weaken nested deletion or recovery assertions. The preceding Docker attempt
found that the copied `buck2/` fixture directory collided with the binary path;
the image now installs Buck2 at `/opt/buck2` and explicitly selects it.

The existing Git project was also rerun against both daemons in four
Docker cases; both positive runs compared all eight scenarios successfully and
both negative controls rejected the missing daemon. Its artifacts are under
`/tmp/opencode/new-smoke-context-git/watchman-downstream/results/`.
These Git and added-project runs are targeted historical evidence; the
added-project Unison failures are superseded by the later helper fix and reruns
below.

The Unison recovery failure was fixed in the helper without weakening nested
deletion or recovery checks. Successful subscriptions retain the canonical
original watch target. If that path has disappeared during a daemon outage,
recovery subscribes from its nearest existing directory for that attempt while
keeping the original canonical target in the logical watch slot, so later
recovery continues to cover the original path when it is recreated. A
successful recovery requests a conservative whole-replica rescan; if the
daemon remains unavailable, the existing bounded retries end in an explicit
failure rather than success.

### Subsequent full local Docker matrix

On 2026-10-06, all 32 fresh cases ran in the same immutable image,
`sha256:bd10379070bf08b56556874d13cfedc26a6ae9b8398bcbbdd49774593cc1f0dd`,
using the existing isolated container settings documented below (`--network=none`,
`--read-only`, `--user=1000:1000`, `--cap-drop=ALL`, and
`no-new-privileges`). All 32 cases passed, including all 16 negative controls;
all eight project parity comparisons passed and covered 63 application-scenario
comparisons. The `run.py` and `trace_clients.py` hashes recorded in the image
match the current checkout, as listed above. Full summary and per-case
results/logs/exit codes are preserved under
`/tmp/opencode/watchman-smoke-fixes/full-matrix/summary.json` and the sibling
per-case artifacts.

The separate targeted Unison rerun is preserved under
`/tmp/opencode/watchman-smoke-fixes/unison-{original,rust}-{positive,negative}/`.
Both positive daemon lanes passed all eight Unison scenarios, with parity across
those eight; both missing-daemon controls passed. These are local Docker results,
not a Boat rerun or qualification of native macOS, protocol parity, or
real-Unison acceptance beyond the separate tests described in
[testing](testing.md).

Check orchestration without Boat using:

```sh
python3 -m unittest discover -s tests/compatibility-consumers/downstream -p 'test_*.py'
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
2026-10-05 Boat rerun also passed all 20 cases in sandbox `bx_3m5qqfu9` on
Linux x86_64 (kernel `6.8.0-117-generic`, ext4 host filesystem). Its exported
`results/summary.json`, per-case `result.json` files, and exit-code files agree:
all 10 positive cases and all 10 negative controls passed. Positive cases also
include daemon and subscription preflight evidence.

The input manifest records source revision
`fecec9f2cb1d73d5969f96b0c9b5a4be63f2edb8`; all 154 uploaded file hashes match
the checkout inspected before expanding the application scenarios. The image identity is
`sha256:4cf4b848e6c312694c4d30e8c22b7e26cf81421defe8d93c7f242964ed3d3c70`,
and the Rust daemon SHA-256 is
`9a19d0ea1bd9575667b0da3389e4ec8d28075d635a0090c8de2d8e38b46ee25e`.
The supplied artifact directory is `downstream-test-run/`; preserve its source,
image, dependency manifests, and per-case evidence with the run. This result
qualifies the earlier Linux smoke cases for those inputs, not the expanded
application parity matrix, native macOS behavior, protocol parity, or
real-Unison acceptance.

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
| 6 | [Unison](https://github.com/bcpierce00/unison) | Real `-repeat watch` through the Rust `unison-fsmonitor` helper, forced to Watchman; bidirectional edits, nested deletion, and daemon recovery | Ubuntu Unison package and Rust helper |
| 7 | [watchman-make](https://facebook.github.io/watchman/docs/watchman-make) | Installed command-line client with `pywatchman`: matching/nonmatching globs, nested files, atomic save, and burst settling | Ubuntu Watchman package, Python |
| 8 | [Buck2](https://github.com/facebook/buck2) | Native Watchman file-watcher provider; verify provider/version, filesystem event log, incremental action counts, and daemon recovery | Pinned Buck2 Linux binary |

Git and Jest provide query/crawler workloads; Django, Metro, and watchman-make
exercise real subscriptions; Mercurial supplies a VCS correctness comparison;
Buck2 provides native event-log evidence. Unison tests the helper boundary
rather than a direct Watchman client. These are repository integration tests,
not upstream support claims.

## Local gaps to measure honestly

- **Django version gate:** Django rejects a Watchman `version` below `4.9`
  and selects `StatReloader`. Protocol responses now use `PROTOCOL_VERSION`
  (`4.9.0`) from [lib.rs](../crates/watchman/src/lib.rs); the
  [crate version](../crates/watchman/Cargo.toml) remains `0.2.0`. The smoke
  runner requires actual Watchman subscriptions and reload delivery.
- **Metro negotiation:** its
  [file-map implementation](https://github.com/react/metro/blob/main/packages/metro-file-map/src/index.js)
  requires `field-content.sha1hex`, `relative_root`, `suffix-set`, and
  `wildmatch`. Our advertised list contains all four. Verify negotiation and
  the subsequent live subscription rather than predicting success from the list.
- **Implemented versus qualified:** our
  [compatibility profile](compatibility-profile.json) omits `cmd-subscribe`,
  `cmd-watch`, and state-command capabilities, although
  [the protocol module](../crates/watchman/src/protocol/mod.rs) has command handlers for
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
   [the Linux parity setup](testing/LINUX.md#3-run-pinned-upstream-parity-and-independent-clients). Keep its executable at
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
qualification remains a separate VM/CI lane. The successful Linux smoke run
above establishes Boat execution for the earlier smoke matrix.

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
container stdout/stderr and its exit code. The remote host enforces a 300-second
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
   events rather than exact callback counts. Bound a whole case to five minutes.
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
and the serving child restarts. Then introduce and repair a syntax error in
an installed app's model;
require recovery. Test an atomic save and a watched template change using
Django's template-directory watching behavior.

Before changing the template, observe that Django has completed subscription
updates after the last HTTP request. Wait for its template-change handler to
process the event before requesting the changed page. HTTP polling itself
causes Django to replace subscriptions and can strand events received while
performing those updates. Readiness observations do not change Django's
requests or responses.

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
Reject another watcher backend. Restart the daemon on the same isolated socket
and observe Metro's native behavior. If it reconnects, require resubscription
and a subsequent edit. If it exits with an unhandled Watchman socket error,
preserve the exit code, connection errors, and application log, then restart
Metro with the same fixture and cache and require resubscription plus a new
edit. Compare the `application_restarted` outcome as well as the resulting
bundle: a crash in one lane and automatic recovery in the other is a parity
failure. Any unrelated crash or failed recovery remains a failure.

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

1. Execute the expanded application parity matrix and retain its per-scenario
   comparisons. The earlier 20-case smoke run does not establish results for
   the newly added scenarios.
2. Run the complete matrix manually in CI, preserving failure logs. Promote
   stable passing cases to pull-request checks; keep recovery/extended cases
   scheduled until their runtime is understood. Schedule creation is a future
   implementation step, not an action performed by this plan.
3. Repeat passing workflows in disposable native macOS VMs for FSEvents and
   case-insensitive/case-sensitive APFS. A Linux container on a Mac exercises
   Linux notifications and does not establish macOS behavior.

The application parity matrix covers Git, Jest, Django, Metro, Mercurial,
Unison, watchman-make, and Buck2. Add large-repository benchmarks or full mobile
builds only after these cases identify a concrete need.
