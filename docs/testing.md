# Testing

## Primary checks

The repository’s documented verification commands are:

```sh
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --workspace --all-targets -- -D warnings
```

Without `mise`:

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
```

CI runs build/test on Linux and macOS, then adds a dedicated Ubuntu parity job for the ignored Rust-vs-upstream C++ smoke test.

## What the tests cover

From the source tree, tests are concentrated around:

- daemon argument parsing and startup behavior,
- global/local configuration loading,
- root admission rules,
- client discovery and protocol behavior,
- CLI diagnostics such as `audit` and `rage`,
- and a parity smoke test against an upstream C++ Watchman binary.

## Practical tips

- Many tests mutate environment variables such as `WATCHMAN_SOCK` and `WATCHMAN_RUST_EXIT_AFTER_BIND`, so follow the existing locking patterns in test helpers when adding new env-sensitive tests.
- If a test depends on root discovery, create a `.watchmanconfig` file in the temp root.
- If you are debugging a failing `audit`, remember that exit code `2` means the Watchman query failed, while `1` means the diff found filesystem differences.
- To run the parity smoke test locally, install an upstream `watchman` binary and run `WATCHMAN_CPP_BIN="$(command -v watchman)" cargo test -p watchman --test cpp_smoketest -- --ignored`.
