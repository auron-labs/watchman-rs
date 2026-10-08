#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
socket=${1:?usage: run-independent-watchman-consumers.sh SOCKET ROOT}
watch_root=${2:?usage: run-independent-watchman-consumers.sh SOCKET ROOT}
[[ $# -eq 2 ]] || {
  echo 'usage: run-independent-watchman-consumers.sh SOCKET ROOT' >&2
  exit 2
}
[[ "$socket" = /* && "$watch_root" = /* ]] || {
  echo 'consumer socket and root must be absolute paths' >&2
  exit 2
}

run_consumer() {
  local name=$1
  shift
  echo "running pinned ${name} Watchman consumer"
  "$@"
}

if command -v mise >/dev/null 2>&1; then
  cargo_command=(mise exec -- cargo)
else
  cargo_command=(cargo)
fi

run_consumer Python python3 "$root/tests/compatibility-consumers/python/watchman_consumer.py" "$socket" "$watch_root"
run_consumer Node node "$root/tests/compatibility-consumers/node/watchman-consumer.js" "$socket" "$watch_root"
run_consumer Rust "${cargo_command[@]}" run --locked --quiet \
  --manifest-path "$root/tests/compatibility-consumers/rust/Cargo.toml" -- "$socket" "$watch_root"
