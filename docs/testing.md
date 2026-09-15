# Testing

## Clean-checkout gate

The `clean-checkout` CI job runs on supported Linux and macOS hosts. It uses
locked dependencies and runs:

```sh
mise exec -- cargo build --locked --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --locked --workspace --all-targets -- -D warnings
mise exec -- cargo test --locked --workspace --doc
mise exec -- cargo test --locked --workspace --tests -- --test-threads=1
```

After installing Unison, the same CI job also proves real `-repeat watch`
acceptance with each backend forced:

```sh
UNISON_BIN="$(command -v unison)" UNISON_FSMONITOR_BACKEND=notify \
  mise exec -- cargo test --locked -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1
UNISON_BIN="$(command -v unison)" UNISON_FSMONITOR_BACKEND=watchman \
  mise exec -- cargo test --locked -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1
```

CI also retains a Windows locked build-and-test job and a dedicated Ubuntu
parity job for the pinned, ignored Rust-vs-upstream C++ smoke test. The parity
wrapper validates the full profile, rejects an absent or mismatched oracle, and
requires exactly the declared scenario set.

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
