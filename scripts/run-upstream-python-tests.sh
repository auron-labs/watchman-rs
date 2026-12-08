#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export WATCHMAN_UPSTREAM_TEST_CWD="$PWD"

# shellcheck source=cargo-command.sh
source "$repo_root/scripts/cargo-command.sh"

cd "$repo_root"
"${cargo_command[@]}" build --locked -p watchman

cd "$repo_root/tests/upstream-python"
exec "${toolchain_exec[@]}" uv run --locked python -m watchman.runtests \
  --watchman-path "$repo_root/target/debug/watchman" \
  "$@"
