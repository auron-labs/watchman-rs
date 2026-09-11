#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
: "${WATCHMAN_CPP_BIN:?Set WATCHMAN_CPP_BIN to the absolute pinned upstream executable}"
profile="$root/docs/compatibility-profile.json"

if command -v mise >/dev/null 2>&1; then
  command=(mise exec -- cargo)
else
  command=(cargo)
fi

if [[ ! -f "$profile" ]]; then
  printf 'compatibility profile is missing: %s\n' "$profile" >&2
  exit 2
fi

if [[ "$WATCHMAN_CPP_BIN" != /* ]]; then
  printf 'WATCHMAN_CPP_BIN must be an absolute path\n' >&2
  exit 2
fi
if [[ ! -x "$WATCHMAN_CPP_BIN" ]]; then
  printf 'WATCHMAN_CPP_BIN is not an executable file: %s\n' "$WATCHMAN_CPP_BIN" >&2
  exit 2
fi

profile_log=$(mktemp "${TMPDIR:-/tmp}/watchman-compatibility-profile.XXXXXX")
parity_log=${WATCHMAN_PARITY_LOG:-$root/parity.log}
trap 'rm -f "$profile_log"' EXIT

set +e
(cd "$root" && "${command[@]}" test --locked -p watchman --test cpp_smoketest compatibility_profile_is_complete -- --exact --nocapture) 2>&1 | tee "$profile_log"
status=${PIPESTATUS[0]}
set -e
if (( status != 0 )); then
  printf 'compatibility profile validation failed\n' >&2
  exit "$status"
fi

mapfile -t profile_digests < <(
  sed -nE 's/.*COMPATIBILITY_ORACLE_SHA256: ([0-9a-fA-F]{64})[[:space:]]*$/\1/p' "$profile_log"
)
if (( ${#profile_digests[@]} != 1 )); then
  printf 'compatibility profile validation did not emit one oracle SHA-256\n' >&2
  exit 2
fi
expected_digest=${profile_digests[0]}

mapfile -t required_scenarios < <(
  sed -nE 's/.*COMPATIBILITY_REQUIRED_SCENARIO: ([[:alnum:]_]+)[[:space:]]*$/\1/p' "$profile_log"
)
if (( ${#required_scenarios[@]} == 0 )); then
  printf 'compatibility profile declares no required parity scenarios\n' >&2
  exit 2
fi

if command -v sha256sum >/dev/null 2>&1; then
  actual_digest=$(sha256sum "$WATCHMAN_CPP_BIN" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
  actual_digest=$(shasum -a 256 "$WATCHMAN_CPP_BIN" | awk '{print $1}')
else
  printf 'no SHA-256 utility is available to validate the oracle\n' >&2
  exit 2
fi
if [[ "$actual_digest" != "$expected_digest" ]]; then
  printf 'oracle digest mismatch: expected %s, got %s\n' "$expected_digest" "$actual_digest" >&2
  exit 1
fi

set +e
(cd "$root" && "${command[@]}" test --locked -p watchman --test cpp_smoketest -- --ignored --test-threads=1 --nocapture) 2>&1 | tee "$parity_log"
status=${PIPESTATUS[0]}
set -e
if (( status != 0 )); then
  exit "$status"
fi

if grep -Eq '(^|[[:space:]])PARITY_SKIP([:]|[[:space:]])' "$parity_log"; then
  printf 'compatibility parity reported an unapproved skip\n' >&2
  exit 1
fi

declare -A required_set=()
for scenario in "${required_scenarios[@]}"; do
  required_set["$scenario"]=1
done

mapfile -t executed_scenarios < <(
  sed -nE 's/^test (cpp_and_rust_[[:alnum:]_]+) \.\.\. ok$/\1/p' "$parity_log"
)
if (( ${#executed_scenarios[@]} != ${#required_scenarios[@]} )); then
  printf 'compatibility parity executed %d of %d declared required scenario(s)\n' \
    "${#executed_scenarios[@]}" "${#required_scenarios[@]}" >&2
  exit 1
fi
for scenario in "${executed_scenarios[@]}"; do
  if [[ -z "${required_set[$scenario]+present}" ]]; then
    printf 'compatibility parity executed undeclared scenario: %s\n' "$scenario" >&2
    exit 1
  fi
  unset 'required_set[$scenario]'
done
if (( ${#required_set[@]} != 0 )); then
  printf 'compatibility parity did not execute declared scenario(s):\n' >&2
  printf '  %s\n' "${!required_set[@]}" >&2
  exit 1
fi

printf 'compatibility parity executed exactly %d declared required scenario(s)\n' \
  "${#executed_scenarios[@]}"
