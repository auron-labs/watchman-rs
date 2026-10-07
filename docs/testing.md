# Testing

## End-to-end testing by OS

Use these guides to qualify one candidate revision, including process tests,
real applications where supported, and host-native packaged binaries:

- [Linux x86_64](testing/linux.md)
- [macOS x86_64 and arm64](testing/macos.md)
- [Windows x86_64](testing/windows.md), including the remaining acceptance gaps

Keep source, downstream, and archive evidence separate. A configured CI job,
skipped test, or successful run on another OS does not establish qualification.

## Clean-checkout gate

The configured `clean-checkout` CI job targets Linux x86_64, macOS 15 Intel,
and macOS 15 arm64 hosts. It verifies the declared architecture, uses locked
dependencies, and runs:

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

These are separate helper-backend acceptance runs. The downstream Unison
application scenario instead forces the Rust helper's Watchman backend in both
daemon lanes; it does not compare the native-notify backend or an upstream
helper.

The workflow also configures a Windows locked build-and-test job plus dedicated
Ubuntu and native macOS parity jobs. The latter builds the exact source-pinned
upstream oracle rather than using Homebrew's Watchman binary, then runs the
FSEvents case-rename, churn, and recrawl regression on temporary
case-insensitive APFS and case-sensitive APFS images. The source-build receipt
is revalidated against the checkout and executable; its digest is local-build
identity, not a cross-host reproducibility claim. The parity wrapper validates
the full profile, rejects an absent or mismatched oracle, and requires exactly
the declared scenario set. The APFS tests use host-generated ordinary FSEvents
changes but inject the documented dropped-stream classification; they do not
claim that hosted CI induces a kernel overflow. Workflow configuration is not a
record of a successful CI run.

## What the tests cover

From the source tree, tests are concentrated around:

- daemon argument parsing and startup behavior,
- global/local configuration loading,
- root admission rules,
- client discovery and protocol behavior,
- CLI diagnostics such as `audit` and `diag`, including the non-Facebook
  `rage` redirect,
- and a parity smoke test against an upstream C++ Watchman binary.

## Practical tips

Run the eight-project downstream matrix with
`python3 scripts/run-downstream-boat.py`. Its default selection runs 32
positive/negative cases and compares 63 application scenarios per daemon.
See the [downstream sandbox guide](downstream-sandbox-plan.md) for Boat setup,
project-specific integration scope, recorded results, and the separate
qualification work still outstanding.

- Many tests mutate environment variables such as `WATCHMAN_SOCK` and `WATCHMAN_RUST_EXIT_AFTER_BIND`, so follow the existing locking patterns in test helpers when adding new env-sensitive tests.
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
