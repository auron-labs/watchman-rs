#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
usage='usage: run-independent-watchman-consumers.sh SOCKET ROOT'
[[ $# -eq 2 ]] || {
  echo "$usage" >&2
  exit 2
}
socket=$1
watch_root=$2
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

# shellcheck source=cargo-command.sh
source "$root/scripts/cargo-command.sh"

run_consumer Python python3 "$root/tests/compatibility-consumers/python/watchman_consumer.py" "$socket" "$watch_root"
run_consumer Node node "$root/tests/compatibility-consumers/node/watchman-consumer.js" "$socket" "$watch_root"
run_consumer Rust "${cargo_command[@]}" run --locked --quiet \
  --manifest-path "$root/tests/compatibility-consumers/rust/Cargo.toml" -- "$socket" "$watch_root"
