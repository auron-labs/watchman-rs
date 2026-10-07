# Test end to end on Linux

Use this guide to qualify a release candidate on Linux x86_64. Run the source,
real-application, and packaged-binary checks against the same revision. A pass
in one layer does not replace the others.

## Prepare an isolated host

Use a disposable Ubuntu 24.04 x86_64 VM for the pinned upstream parity lane.
Other Linux hosts can run the source tests, but do not substitute a different
upstream Watchman package for the declared oracle.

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

## 3. Run pinned upstream parity and independent clients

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
WATCHMAN_CPP_BIN=/usr/bin/watchman WATCHMAN_PARITY_LOG="$qualification_dir/parity.log" \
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
python3 tests/compatibility-consumers/downstream/test_runner.py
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
