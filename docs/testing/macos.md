# Test end to end on macOS

Use this guide on native macOS hosts to qualify the daemon, client, Unison
helper, and packaged candidate. Repeat it on macOS x86_64 and arm64 if releasing
both archives. Linux containers on a Mac and Boat VMs test Linux notifications,
not FSEvents.

## Prepare an isolated native host

Use a disposable macOS VM or a dedicated test account with a short checkout
path. The [CI workflow](../../.github/workflows/rust.yml) targets macOS 15 Intel
and arm64 separately. Do not use Rosetta execution as native arm64 evidence.

Install Xcode Command Line Tools, Homebrew, stable Rust with `rustfmt` and
`clippy`, Git, Python 3 with pip, and Node.js with npm. The commands below install
Unison, Bash 5, and upstream build dependencies through Homebrew. The consumer
installer replaces user-installed Python dependencies and installs locked npm
inputs; run it only in this isolated environment.

Run commands from the repository root. Examples use `mise exec --` for Cargo;
omit that prefix when using stable Rust directly. Process tests own their
roots, sockets, and children. Never clean them up by stopping an unrelated host
Watchman daemon. Build the workspace before helper process tests to avoid
reusing a stale `target/debug/watchman`.

Start a Bash session and record the candidate and host:

```sh
set -euo pipefail
qualification_dir=$(mktemp -d /tmp/wm-e2e-macos.XXXXXX)
git rev-parse HEAD > "$qualification_dir/revision.txt"
git status --short > "$qualification_dir/worktree.txt"
git diff --binary > "$qualification_dir/worktree.patch"
sw_vers > "$qualification_dir/host.txt"
uname -m >> "$qualification_dir/host.txt"
diskutil info / >> "$qualification_dir/host.txt"
mise exec -- rustc -Vv > "$qualification_dir/toolchain.txt"
mise exec -- cargo -V >> "$qualification_dir/toolchain.txt"
brew install unison bash
unison -version > "$qualification_dir/unison.txt"
parity_bash="$(brew --prefix bash)/bin/bash"
"$parity_bash" --version
```

Require native `x86_64` or `arm64` to match the candidate archive, and GNU Bash 5
for the parity wrapper. For final qualification use a clean, committed revision.
If testing development changes, preserve untracked inputs as well as the diff.
Save all evidence outside temporary storage after the run.

## 1. Run the source and real-Unison gates

Run the [clean-checkout gate](../testing.md#clean-checkout-gate):

```sh
mise exec -- cargo build --locked --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --locked --workspace --all-targets -- -D warnings
mise exec -- cargo test --locked --workspace --doc
mise exec -- cargo test --locked --workspace --tests -- --test-threads=1
```

Then execute real `unison -repeat watch` acceptance for each forced backend:

```sh
UNISON_BIN="$(command -v unison)" UNISON_FSMONITOR_BACKEND=notify \
  mise exec -- cargo test --locked -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1 --nocapture \
  2>&1 | tee "$qualification_dir/unison-notify.log"
UNISON_BIN="$(command -v unison)" UNISON_FSMONITOR_BACKEND=watchman \
  mise exec -- cargo test --locked -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1 --nocapture \
  2>&1 | tee "$qualification_dir/unison-watchman.log"
```

Both commands must execute and pass the acceptance test. The fixture creates
private Unison state, discovers the built helper, and checks synchronization
after an edit. The Watchman run also checks registration with its isolated
daemon. Missing Unison, an ignored test, or only one forced backend leaves a
qualification gap.

For helper recovery failures, isolate the existing process suite:

```sh
mise exec -- cargo test --locked -p unison-fsmonitor --test watchman_e2e -- --test-threads=1 --nocapture
```

Also require the [release guardrails and dependency audit](LINUX.md#1-build-and-run-the-source-gate).
Run those commands natively if collecting a self-contained macOS report.

## 2. Build the pinned oracle and run parity

Use [the modern oracle guide](modern-oracle.md) for the primary source-pinned
development target on each native architecture. Keep its build receipt and
parity output separate from the legacy lane below. Both lanes require native
execution; a target declaration is not a qualification result.

The following procedure retains the explicit legacy 4.9 regression target.

Do not use Homebrew's Watchman as the oracle. The repository installer builds
only the source revision declared by the [compatibility profile](../compatibility-profile.json),
using Homebrew for build tools. It creates an installed executable and a build
receipt. Keep the upstream source checkout unmodified for receipt validation.

Use a new source directory; the installer rejects an existing one:

```sh
export WATCHMAN_ORACLE_SOURCE_DIR="$qualification_dir/oracle-source"
bash scripts/install-pinned-macos-watchman.sh "$qualification_dir/oracle" \
  > "$qualification_dir/oracle-build.log" 2>&1
export WATCHMAN_CPP_BIN="$qualification_dir/oracle/bin/watchman"
export WATCHMAN_ORACLE_RECEIPT="$qualification_dir/oracle/watchman-oracle-receipt"
export WATCHMAN_ORACLE_SOURCE_REVISION="$(git -C "$WATCHMAN_ORACLE_SOURCE_DIR" rev-parse HEAD)"
export WATCHMAN_PARITY_TARGET=legacy
bash scripts/install-pinned-watchman-consumers.sh
WATCHMAN_PARITY_LOG="$qualification_dir/parity.log" \
  "$parity_bash" scripts/run-compatibility-parity.sh
```

Success requires the full declared scenario set with no skips. The wrapper
revalidates the source revision, clean checkout, receipt, version, and executable
digest, and runs the pinned Python, Node, and Rust clients against each daemon.
Each semantic scenario runs once. A local executable digest identifies this
build; it is not a cross-host reproducibility claim.

## 3. Exercise native FSEvents on both APFS case modes

The ordinary workspace run leaves the native APFS test ignored. Create two
disposable disk images and run it explicitly. These commands mount new volumes;
do not substitute an existing user volume. Keep the same shell so its cleanup
trap owns the mount paths.

```sh
detach_test_images() {
  hdiutil detach "$qualification_dir/apfs-insensitive" || true
  hdiutil detach "$qualification_dir/apfs-sensitive" || true
}
trap detach_test_images EXIT

for mode in insensitive sensitive; do
  filesystem=APFS
  if [[ "$mode" == sensitive ]]; then
    filesystem="Case-sensitive APFS"
  fi
  image="$qualification_dir/$mode.dmg"
  mount="$qualification_dir/apfs-$mode"
  hdiutil create -quiet -size 64m -fs "$filesystem" -volname "watchman-$mode" "$image"
  mkdir "$mount"
  hdiutil attach -nobrowse -mountpoint "$mount" "$image"
done

export FSEVENTS_CASE_INSENSITIVE_ROOT="$qualification_dir/apfs-insensitive"
export FSEVENTS_CASE_SENSITIVE_ROOT="$qualification_dir/apfs-sensitive"
mise exec -- cargo test --locked -p watchman --test fsevents_watcher \
  native_fsevents_observes_case_rename_churn_and_recrawl -- --ignored --exact --test-threads=1 --nocapture \
  2>&1 | tee "$qualification_dir/fsevents.log"
detach_test_images
trap - EXIT
```

Require the named test to execute and pass, not report zero tests. It validates
both case modes, attaches the live FSEvents backend, makes a case-only rename
and a burst of changes, then checks recrawl recovery. Ordinary events come from
the host stream. The dropped-stream classification is injected into the attached
root's production outcome path; this does not prove an actual kernel overflow.
If detaching fails, close processes using these test volumes and retry detaching
only these paths before discarding the VM.

## 4. Record the downstream application scope

The [downstream runner](../downstream-sandbox-plan.md) currently builds and runs
Linux containers. Running it from macOS gives Linux evidence only. There is no
native macOS eight-project runner in the repository.

For native downstream qualification, repeat the guide's application workflows
in disposable native macOS fixtures with explicit daemon selection. Use the
same pinned application inputs where available; report unavailable platform
inputs as setup gaps. Require real Watchman use, observable edit delivery,
normalized output comparisons against the pinned upstream daemon, restart
behavior, and missing-daemon negative controls. Repeat on both APFS case modes
and retain versions, filesystem details, logs, and the first divergent scenario.
Do not claim that a Linux matrix pass establishes these macOS workflows.

## 5. Verify each native candidate archive

Prepare the exact candidate archives and their matching `checksums.txt` in
`dist/`. Use the [release configuration](../../.goreleaser.yaml) and
[workflow](../../.github/workflows/release.yaml) without publishing test artifacts.
Every archive must contain both binaries and `LICENSE` under one directory.

```sh
bash scripts/verify-release-archives.sh dist \
  2>&1 | tee "$qualification_dir/archive.log"
```

The verifier checks all archive checksums and contents, but executes only the
single host-native archive. Run once on Intel and once on arm64. The packaged
smoke checks discovery/auto-spawn, watch/query, subscription acknowledgement and
initial delivery, forced helper startup, diagnostics, shutdown, and state removal.
It does not replace real-Unison acceptance or live post-edit event checks.

Save the revision, toolchain, oracle receipt/build log, APFS test output, both
Unison logs, parity log, and archive hashes. Record failed or unrun checks rather
than treating workflow configuration as a completed qualification.
