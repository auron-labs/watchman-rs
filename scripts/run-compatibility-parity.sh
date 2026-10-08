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
if ((status != 0)); then
  printf 'compatibility profile validation failed\n' >&2
  exit "$status"
fi

profile_digest_output=$(sed -nE 's/.*COMPATIBILITY_ORACLE_SHA256: ([0-9a-fA-F]{64})[[:space:]]*$/\1/p' "$profile_log")
profile_digests=()
if [[ -n "$profile_digest_output" ]]; then
  mapfile -t profile_digests <<<"$profile_digest_output"
fi
if ((${#profile_digests[@]} != 1)); then
  printf 'compatibility profile validation did not emit one oracle SHA-256\n' >&2
  exit 2
fi
expected_digest=${profile_digests[0]}
actual_digest=

host_os=$(uname -s)
if [[ $host_os == Darwin ]]; then
  expected_revision=$(sed -nE '/"macos_oracle"/,/^[[:space:]]*}/ s/^[[:space:]]*"source_revision": "([0-9a-f]{40})",?$/\1/p' "$profile")
  if [[ -z "$expected_revision" || ${WATCHMAN_ORACLE_SOURCE_REVISION:-} != "$expected_revision" ]]; then
    printf 'macOS parity requires the pinned source-built oracle revision %s\n' "$expected_revision" >&2
    exit 1
  fi
else
  expected_revision=
fi

validate_macos_oracle() {
  local receipt=${WATCHMAN_ORACLE_RECEIPT:-}
  local source_dir=${WATCHMAN_ORACLE_SOURCE_DIR:-}
  [[ -f "$receipt" && -n "$source_dir" ]] || {
    printf 'macOS parity requires an oracle receipt and source directory\n' >&2
    return 1
  }
  local repository revision receipt_source oracle version digest actual_digest actual_version
  repository=$(sed -nE 's/^repository=(.+)$/\1/p' "$receipt")
  revision=$(sed -nE 's/^revision=([0-9a-f]{40})$/\1/p' "$receipt")
  receipt_source=$(sed -nE 's/^source_dir=(.+)$/\1/p' "$receipt")
  oracle=$(sed -nE 's/^oracle=(.+)$/\1/p' "$receipt")
  version=$(sed -nE 's/^version=(.+)$/\1/p' "$receipt")
  digest=$(sed -nE 's/^sha256=([0-9a-f]{64})$/\1/p' "$receipt")
  [[ $repository == https://github.com/facebook/watchman.git && $revision == "$expected_revision" &&
    $receipt_source == "$source_dir" && $oracle == "$WATCHMAN_CPP_BIN" &&
    $version == 4.9.0* && -n $digest ]] || {
    printf 'macOS oracle receipt does not match the pinned source/build identity\n' >&2
    return 1
  }
  local source_repository source_revision source_status
  source_repository=$(git -C "$source_dir" remote get-url origin)
  source_revision=$(git -C "$source_dir" rev-parse HEAD)
  source_status=$(git -C "$source_dir" status --porcelain)
  [[ $source_repository == "$repository" && $source_revision == "$revision" &&
    -z $source_status ]] || {
    printf 'macOS oracle source checkout provenance is invalid\n' >&2
    return 1
  }
  actual_digest=$(shasum -a 256 "$WATCHMAN_CPP_BIN" | awk '{print $1}')
  [[ $actual_digest == "$digest" ]] || {
    printf 'macOS oracle executable digest differs from its build receipt\n' >&2
    return 1
  }
  actual_version=$("$WATCHMAN_CPP_BIN" --version)
  [[ $actual_version == "$version" ]] || {
    printf 'macOS oracle executable version differs from its build receipt\n' >&2
    return 1
  }
}

required_scenario_output=$(sed -nE 's/.*COMPATIBILITY_REQUIRED_SCENARIO: ([[:alnum:]_]+)[[:space:]]*$/\1/p' "$profile_log")
required_scenarios=()
if [[ -n "$required_scenario_output" ]]; then
  mapfile -t required_scenarios <<<"$required_scenario_output"
fi
if ((${#required_scenarios[@]} == 0)); then
  printf 'compatibility profile declares no required parity scenarios\n' >&2
  exit 2
fi

if [[ -n "$expected_revision" ]]; then
  validate_macos_oracle
elif command -v sha256sum >/dev/null 2>&1; then
  actual_digest=$(sha256sum "$WATCHMAN_CPP_BIN" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
  actual_digest=$(shasum -a 256 "$WATCHMAN_CPP_BIN" | awk '{print $1}')
else
  printf 'no SHA-256 utility is available to validate the oracle\n' >&2
  exit 2
fi
if [[ -z "$expected_revision" && "$actual_digest" != "$expected_digest" ]]; then
  printf 'oracle digest mismatch: expected %s, got %s\n' "$expected_digest" "$actual_digest" >&2
  exit 1
fi

set +e
(cd "$root" && "${command[@]}" test --locked -p watchman --test cpp_smoketest -- --ignored --test-threads=1 --nocapture) 2>&1 | tee "$parity_log"
status=${PIPESTATUS[0]}
set -e
if ((status != 0)); then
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

executed_scenario_output=$(sed -nE 's/^test (cpp_and_rust_[[:alnum:]_]+) \.\.\. ok$/\1/p' "$parity_log")
executed_scenarios=()
if [[ -n "$executed_scenario_output" ]]; then
  mapfile -t executed_scenarios <<<"$executed_scenario_output"
fi
if ((${#executed_scenarios[@]} != ${#required_scenarios[@]})); then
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
if ((${#required_set[@]} != 0)); then
  printf 'compatibility parity did not execute declared scenario(s):\n' >&2
  printf '  %s\n' "${!required_set[@]}" >&2
  exit 1
fi

printf 'compatibility parity executed exactly %d declared required scenario(s)\n' \
  "${#executed_scenarios[@]}"
