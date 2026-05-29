# Testing

## Primary checks

The repository’s documented verification commands are:

```sh
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
```

Without `mise`:

```sh
cargo build --workspace
cargo test --workspace
```

CI mirrors those two commands on Linux and macOS.

## What the tests cover

From the source tree, tests are concentrated around:

- daemon argument parsing and startup behavior,
- global/local configuration loading,
- root admission rules,
- client discovery and protocol behavior,
- CLI diagnostics such as `audit` and `rage`.

## Practical tips

- Many tests mutate environment variables such as `WATCHMAN_SOCK` and `WATCHMAN_RUST_EXIT_AFTER_BIND`, so follow the existing locking patterns in test helpers when adding new env-sensitive tests.
- If a test depends on root discovery, create a `.watchmanconfig` file in the temp root.
- If you are debugging a failing `audit`, remember that exit code `2` means the Watchman query failed, while `1` means the diff found filesystem differences.
