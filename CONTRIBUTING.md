# Contributing

## Development Setup

Use stable Rust, optionally through `mise`. See
[Development](docs/development.md#local-workflow) for the build workflow.

## Before Opening a Pull Request

For Rust changes, run the [clean-checkout gate](docs/testing.md#clean-checkout-gate).
That page also covers parity, native watcher tests, and real-Unison acceptance.
For documentation-only changes, check affected links, examples, and
`git diff --check`.

## Pull Requests

- Keep changes focused.
- Add or update tests when behavior changes.
- Document user-facing changes in the README when installation, configuration, or usage changes.
- Use conventional commit prefixes when practical so release automation can classify changes cleanly.
