# Contributing

## Development Setup

This repository uses stable Rust and includes a `mise.toml` file:

```sh
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
```

If you do not use `mise`, install stable Rust and run the same `cargo` commands directly.

## Before Opening a Pull Request

Run the checks that match CI:

```sh
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --workspace --all-targets -- -D warnings
```

## Pull Requests

- Keep changes focused.
- Add or update tests when behavior changes.
- Document user-facing changes in the README when installation, configuration, or usage changes.
- Use conventional commit prefixes when practical so release automation can classify changes cleanly.
