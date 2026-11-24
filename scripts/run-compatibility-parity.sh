#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
: "${WATCHMAN_CPP_BIN:?Set WATCHMAN_CPP_BIN to the absolute pinned upstream executable}"
export WATCHMAN_PARITY_TARGET=${WATCHMAN_PARITY_TARGET:-modern}
case "$WATCHMAN_PARITY_TARGET" in
  modern | legacy) ;;
  *)
    printf 'WATCHMAN_PARITY_TARGET must be modern or legacy\n' >&2
    exit 2
    ;;
esac

# shellcheck source=cargo-command.sh
source "$root/scripts/cargo-command.sh"

parity_log=${WATCHMAN_PARITY_LOG:-$root/parity.log}
profile_log=$(mktemp "${TMPDIR:-/tmp}/watchman-compatibility-profile.XXXXXX")
trap 'rm -f "$profile_log"' EXIT

parity_test=("${cargo_command[@]}" test --locked -p watchman --test cpp_smoketest)
parity_command=("${parity_test[@]}" -- --ignored --test-threads=1 --nocapture)

in_root() {
  (cd "$root" && "$@")
}

# Runs a command with its output retained in a log; returns the command's own status.
run_logged() {
  local log=$1 pipeline_status=(0 0)
  shift
  "$@" 2>&1 | tee "$log" || pipeline_status=("${PIPESTATUS[@]}")
  if ((pipeline_status[1] != 0)); then
    printf 'could not retain output in %s\n' "$log" >&2
    exit "${pipeline_status[1]}"
  fi
  return "${pipeline_status[0]}"
}

status=0
# shellcheck disable=SC2310 # the status is captured on purpose; errexit must not end the script here
run_logged "$profile_log" in_root "${parity_test[@]}" compatibility_profile_is_complete -- --exact --nocapture || status=$?
if ((status != 0)); then
  printf 'compatibility profile validation failed\n' >&2
  exit "$status"
fi

rust_bin=$(sed -nE 's/^COMPATIBILITY_RUST_BIN: (.+)$/\1/p' "$profile_log")
if [[ -z "$rust_bin" || ! -x "$rust_bin" ]]; then
  printf 'compatibility profile validation did not identify the Rust executable\n' >&2
  exit 2
fi

host_os=$(uname -s)
# Fail before the long run; the parity gate repeats the executable and revision checks.
if [[ $WATCHMAN_PARITY_TARGET == modern ]]; then
  python3 "$root/scripts/modern-watchman-oracle.py" check >/dev/null
elif [[ $host_os == Darwin ]]; then
  python3 "$root/scripts/modern-watchman-oracle.py" check --target legacy >/dev/null
fi

rustc_version=$("${toolchain_exec[@]}" rustc --version)

status=0
# shellcheck disable=SC2310 # the status is captured on purpose; errexit must not end the script here
run_logged "$parity_log" in_root "${parity_command[@]}" || status=$?

python3 "$root/scripts/check-parity-results.py" "$parity_log" \
  --status "$status" --target "$WATCHMAN_PARITY_TARGET" \
  --oracle "$WATCHMAN_CPP_BIN" --rust-bin "$rust_bin" \
  --rustc "$rustc_version" \
  --command "${parity_command[@]}"
