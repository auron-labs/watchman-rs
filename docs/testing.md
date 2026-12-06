# Testing

## End-to-end testing by OS

Use these guides to qualify one candidate revision, including process tests,
real applications where supported, and host-native packaged binaries:

- [Linux x86_64](testing/LINUX.md)
- [macOS x86_64 and arm64](testing/macos.md)
- [Windows x86_64](testing/windows.md), including the remaining acceptance gaps

Keep source, downstream, and archive evidence separate. A configured CI job,
skipped test, or successful run on another OS does not establish qualification.

## Clean-checkout gate

Routine CI runs formatting, workspace Clippy, lockfile validation, release
guardrail tests, and a dependency audit on Linux. The `clean-checkout` job
builds and tests on Linux x86_64, macOS 15 Intel, and macOS 15 arm64, verifying
each declared architecture and using locked dependencies. The equivalent
local source gate is:

```sh
mise exec -- cargo build --locked --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --locked --workspace --all-targets -- -D warnings
mise exec -- cargo test --locked --workspace --doc
mise exec -- cargo test --locked --workspace --tests -- --test-threads=1
```

After installing Unison, the same CI job requires real `-repeat watch`
acceptance with each backend forced:

```sh
UNISON_BIN="$(command -v unison)" UNISON_FSMONITOR_BACKEND=notify \
  mise exec -- cargo test --locked -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1
UNISON_BIN="$(command -v unison)" UNISON_FSMONITOR_BACKEND=watchman \
  mise exec -- cargo test --locked -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1
```

Each run copies `UNISON_BIN` into a directory that holds only the Rust helper
and uses that directory as `PATH`, because Unison prefers a helper beside its
own executable, such as the one a release archive ships.

These are separate helper-backend acceptance runs. The downstream Unison
application scenario instead forces the Rust helper's Watchman backend in both
daemon lanes; it does not compare the native-notify backend or an upstream
helper.

The trigger tests run `wtrig_helper` (`crates/watchman/src/bin/wtrig_helper.rs`)
as the trigger program on hosts without a POSIX shell. The package enables the
`test-trigger-helper` feature for its own tests through a self dev-dependency,
so the helper is built for `cargo test` and `cargo clippy --all-targets` but
not by `cargo build`, `cargo install`, or release builds. The same dev-dependency
enables `test-hooks`, which exposes `ProtocolState::apply_watcher_outcome` so
integration tests can feed exact change sets into a state without a native
watcher.

Fixtures shared by several crates (temp dirs, condition waits, the environment
lock, the scripted `watchman` CLI and the fake BSER daemon) live in the
`crates/test-support` crate (`publish = false`, a dev-dependency only).
Daemon-specific fixtures stay in `crates/watchman/tests/common`.

The workflow also configures a Windows locked build-and-test job. Process
suites run serially on every OS. Protocol-corpus and framing regressions run
as part of the workspace tests, not in a duplicate job. Formatting and Clippy
run once on Linux rather than on each supported host.

The macOS `clean-checkout` runs include the native FSEvents case-rename, churn,
and recrawl regression on temporary case-insensitive APFS and case-sensitive
APFS images. They use host-generated ordinary FSEvents changes but inject the
documented dropped-stream classification; they do not claim that hosted CI
induces a kernel overflow. Workflow configuration is not a record of a
successful CI run.

Full pinned-upstream parity and the downstream application matrix are manual
qualification checks, not CI jobs. This avoids upstream source builds and
large comparison suites on every push or pull request. Follow the OS guides
above to run them before claiming candidate qualification; routine CI success
does not replace that evidence. The separate weekly/manual protocol-fuzz
workflow remains bounded to ten minutes.

## What the tests cover

From the source tree, tests are concentrated around:

- daemon argument parsing and startup behavior,
- global/local configuration loading,
- root admission rules,
- client discovery and protocol behavior,
- CLI diagnostics such as `audit` and `diag`, including the `rage` redirect,
- and a parity smoke test against an upstream C++ Watchman binary.

## Practical tips

The primary modern source target and explicit legacy 4.9 lane are described in
[the oracle guide](testing/modern-oracle.md). The parity wrapper defaults to
`modern` and requires its source/build receipt; select
`WATCHMAN_PARITY_TARGET=legacy` for the original OS-guide oracle procedures.

The Python tooling under `scripts/` and `tests/compatibility-consumers/` targets
Python 3.10, the CI lint runner's version, so it avoids `hashlib.file_digest`
and `asyncio.timeout`. `scripts/check-release-publication-order.sh` reads the
release workflow and GoReleaser configuration with `yq` (pinned in `mise.toml`;
preinstalled on GitHub's Ubuntu runners).

The parity harness includes a matrix for every expression and result-field name
in the pinned [query inventory](upstream-contract/queries.inventory.json): 19
expression result sets, all 30 fields in object and singleton rows, timestamp
units against filesystem metadata, default/empty field lists, and invalid-field
rejection. A regular test reconciles the matrix names with both source versions.
This closes name coverage for that matrix; it does not cover every operand,
query option, command, configuration key, or SDK API in the full upstream inventory.

The live CLI scenario keeps stdin open for JSON and BSER v1/v2 requests. It
requires a one-shot reply, then a persistent subscription acknowledgement,
initial snapshot, and post-edit event before closing input. Query comparisons
sort file lists and otherwise compare the whole response, including errors,
warnings, and missing or null fields; a scenario that needs a narrower view uses
a named projection in `comparison_support.rs`. Required permission tests fail under root,
and a process that exceeds the shutdown deadline fails instead of counting a
forced kill as successful exit.

To test the harness without an oracle:

```sh
python3 -m unittest discover -s tests/compatibility-consumers -p 'test_*.py'
mise exec -- cargo test --locked -p watchman --test cpp_smoketest -- --test-threads=1
```

The second command runs the Rust side of the query-inventory scenario and the
comparator controls; ignored differential cases remain unverified. The full parity command
below always executes the selected oracle and writes per-scenario results and
input identities next to the raw log; see [the evidence gate](compatibility.md#evidence-gate).

Run the eight-project downstream matrix with
`python3 scripts/run-downstream-boat.py`. Its default selection runs 32
positive/negative cases and compares 63 application scenarios per daemon.
See the [downstream sandbox guide](downstream-sandbox-plan.md) for Boat setup,
project-specific integration scope, recorded results, and the separate
qualification work still outstanding.

- Many tests mutate environment variables such as `WATCHMAN_SOCK`; hold `test_support::env_lock()` and use `test_support::EnvVarGuard` when adding new env-sensitive tests.
- If a test depends on root discovery, create a `.watchmanconfig` file in the temp root.
- Helper protocol and native-notification coverage lives in
  `crates/unison-fsmonitor/tests`; its Watchman test creates an isolated daemon
  and marked runtime directory.
- To run real Unison acceptance locally, use
  either forced-backend command above after installing Unison.
- If you are debugging a failing `audit`, remember that exit code `2` means the Watchman query failed, while `1` means the diff found filesystem differences.
- To run the required parity gate locally, provide the absolute path to the
  executable matching [`compatibility-profile.json`](compatibility-profile.json)
  and run `WATCHMAN_CPP_BIN=/absolute/path/to/watchman bash
  scripts/run-compatibility-parity.sh`. Semantic scenarios run once; only
  readiness polling is bounded and retried.
