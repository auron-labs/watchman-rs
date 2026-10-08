#!/usr/bin/env bash
set -euo pipefail

dist_dir=${1:-dist}
checksums_file="$dist_dir/checksums.txt"
host_os=$(uname -s)
case "$host_os" in
  Darwin) host_archive_os=macos ;;
  Linux) host_archive_os=linux ;;
  *) host_archive_os=unsupported ;;
esac
case "$(uname -m)" in
  x86_64) host_archive_arch=x86_64 ;;
  arm64 | aarch64) host_archive_arch='(arm64|aarch64)' ;;
  *) host_archive_arch=unsupported ;;
esac

fail() {
  echo "$*" >&2
  exit 1
}

[[ -f "$checksums_file" ]] || fail "release checksums not found: $checksums_file"

temporary_dir=$(mktemp -d "${TMPDIR:-/tmp}/verify-release-archives.XXXXXX")
archive_daemon_cli=
archive_daemon_runtime=
archive_daemon_pidfile=

run_archive_shutdown() {
  [[ -n "$archive_daemon_cli" && -n "$archive_daemon_runtime" ]] || return 0

  env \
    -u WATCHMAN_SOCK \
    -u WATCHMAN_CPP_BINARY \
    -u WATCHMAN_BINARY \
    -u WATCHMAN_USE_RUST \
    -u WATCHMAN_RUST_BINARY \
    -u WATCHMAN_CONFIG_FILE \
    XDG_RUNTIME_DIR="$archive_daemon_runtime" \
    "$archive_daemon_cli" --no-spawn shutdown-server >/dev/null 2>&1 || true
}

is_archive_daemon_process() {
  local pid=$1
  local command

  command=$(ps -ww -p "$pid" -o command= 2>/dev/null) || return 1
  [[ "$command" == *"$archive_daemon_cli"* && "$command" == *"$archive_daemon_pidfile"* ]]
}

stop_archive_daemon() {
  local pid=

  run_archive_shutdown
  [[ -f "$archive_daemon_pidfile" ]] || return 0
  pid=$(<"$archive_daemon_pidfile") || {
    echo "cannot read archive daemon PID file: $archive_daemon_pidfile" >&2
    return 1
  }
  [[ "$pid" =~ ^[0-9]+$ ]] || return 0

  for _ in {1..20}; do
    kill -0 "$pid" 2>/dev/null || return 0
    sleep 0.05 || return 1
  done

  # This is a predicate: ps failures are explicitly converted to an
  # unverified result by is_archive_daemon_process, and must never authorize a
  # signal to the PID.
  # Recheck the same fail-closed predicate immediately before SIGKILL.
  # shellcheck disable=SC2310
  if ! is_archive_daemon_process "$pid"; then
    echo "refusing to signal unverified archive daemon PID $pid" >&2
    return 1
  fi
  kill -TERM "$pid" 2>/dev/null || true
  for _ in {1..20}; do
    kill -0 "$pid" 2>/dev/null || return 0
    sleep 0.05 || return 1
  done

  # shellcheck disable=SC2310
  if ! is_archive_daemon_process "$pid"; then
    echo "refusing to force-stop unverified archive daemon PID $pid" >&2
    return 1
  fi
  kill -KILL "$pid" 2>/dev/null || true
  for _ in {1..20}; do
    kill -0 "$pid" 2>/dev/null || return 0
    sleep 0.05 || return 1
  done

  echo "packaged archive daemon PID $pid did not stop" >&2
  return 1
}
cleanup_archive_smoke() {
  local result=$?
  local stop_status

  # Cleanup must run even when the smoke command failed; capture its result
  # without invoking the function in a conditional context that masks errors.
  set +e
  stop_archive_daemon
  stop_status=$?
  set -e
  if ((stop_status != 0)); then result=1; fi
  rm -rf "$temporary_dir" || result=1
  trap - EXIT
  exit "$result"
}
trap cleanup_archive_smoke EXIT
archive_names="$temporary_dir/archive-names"
checksum_names="$temporary_dir/checksum-names"

shopt -s nullglob
archives=("$dist_dir"/*.tar.gz)
((${#archives[@]} > 0)) || fail "no release archives found in $dist_dir"
for archive in "${archives[@]}"; do
  basename "$archive"
done | LC_ALL=C sort >"$archive_names"

# GoReleaser writes SHA-256 checksums as "hash  filename". Restrict entries
# to the release archives so a stale or unrelated checksum set cannot pass.
# The explicit length and slash checks avoid constructs that some BSD awk
# builds reject: interval regexes like {64} and bracket expressions that
# contain "/".
if ! awk '
  NF != 2 || length($1) != 64 || $1 !~ /^[[:xdigit:]]+$/ ||
    length($2) <= 7 || index($2, "/") != 0 || $2 !~ /\.tar\.gz$/ { exit 1 }
  { filename = $2; sub(/^\*/, "", filename); print filename }
' "$checksums_file" | LC_ALL=C sort >"$checksum_names"; then
  fail "invalid release checksum entry in $checksums_file"
fi

if ! cmp -s "$archive_names" "$checksum_names"; then
  echo "release archives and checksums differ:" >&2
  LC_ALL=C comm -3 "$archive_names" "$checksum_names" >&2
  exit 1
fi

# shasum is supplied by both macOS and common Linux distributions. Running it
# from dist makes each checksum filename resolve only within the release set.
(cd "$dist_dir" && shasum -a 256 -c checksums.txt)

validated_archive_root() {
  local archive=$1
  local contents

  if ! contents=$(tar -tzf "$archive"); then
    echo "cannot list archive: $archive" >&2
    return 1
  fi

  if ! awk -F/ '
    function remember(file) {
      count[file]++
      if (count[file] == 1) root[file] = $1
    }
    NF == 2 && $2 == "LICENSE" { remember("LICENSE") }
    NF == 2 && $2 == "watchman" { remember("watchman") }
    NF == 2 && $2 == "unison-fsmonitor" { remember("unison-fsmonitor") }
    END {
      if (count["LICENSE"] != 1 || count["watchman"] != 1 || count["unison-fsmonitor"] != 1 ||
          root["LICENSE"] != root["watchman"] || root["LICENSE"] != root["unison-fsmonitor"]) {
        exit 1
      }
      print root["LICENSE"]
    }
  ' <<<"$contents"; then
    echo "archive must contain one LICENSE, watchman, and unison-fsmonitor under the same directory: $archive" >&2
    return 1
  fi
}

native_archives=()
for archive in "${archives[@]}"; do
  root=$(validated_archive_root "$archive")
  [[ "$root" =~ ^[^./][^/]*$ && "$root" != -* ]] || fail "unsafe archive root: $archive"

  # A release host can execute only its own target archive. Still validate all
  # archives above, then smoke both binaries from the one native archive.
  [[ "$host_archive_os" != unsupported && "$host_archive_arch" != unsupported ]] || continue
  [[ "$archive" =~ _${host_archive_os}_${host_archive_arch}\.tar\.gz$ ]] || continue
  native_archives+=("$archive")
done

run_packaged() {
  env \
    -u WATCHMAN_SOCK \
    -u WATCHMAN_CPP_BINARY \
    -u WATCHMAN_BINARY \
    -u WATCHMAN_USE_RUST \
    -u WATCHMAN_RUST_BINARY \
    -u WATCHMAN_CONFIG_FILE \
    -u UNISON_FSMONITOR_WATCHMAN \
    -u UNISON_FSMONITOR_BACKEND \
    XDG_RUNTIME_DIR="$archive_runtime" \
    "$@"
}

archive_smoke() {
  local package_dir=$1
  local watchman="$package_dir/watchman"
  local helper="$package_dir/unison-fsmonitor"
  local archive_runtime
  local archive_root
  local runtime_socket
  local statefile
  local watch_output
  local query_output
  local subscription_output
  local discovered=

  archive_runtime=$(mktemp -d "$temporary_dir/runtime.XXXXXX")
  archive_daemon_cli=$watchman
  archive_daemon_runtime=$archive_runtime
  archive_daemon_pidfile="$archive_runtime/watchman.pid"
  chmod 700 "$archive_runtime"
  runtime_socket="$archive_runtime/watchman/watchman-$(id -u).sock"
  statefile="${runtime_socket%.sock}.state"
  archive_root=$(mktemp -d "$temporary_dir/root.XXXXXX")
  chmod 700 "$archive_root"
  printf '{}\n' >"$archive_root/.watchmanconfig"
  printf 'archive smoke\n' >"$archive_root/archive-smoke.txt"
  run_packaged "$watchman" --version

  # This request starts the detached daemon through the archive's own CLI.
  # Do not pre-start a foreground daemon: discovery and auto-spawn are part of
  # the installed-artifact contract being checked here.
  watch_output=$(run_packaged "$watchman" --pidfile "$archive_daemon_pidfile" watch-project "$archive_root")
  grep -Fq '"watch"' <<<"$watch_output" ||
    fail "packaged watchman did not watch the archive smoke root"

  # Probe the packaged CLI until the auto-spawned daemon has published its
  # endpoint. This checks discovery instead of injecting WATCHMAN_SOCK.
  for _ in {1..100}; do
    # A failed probe is the expected not-ready result; retry it, but preserve
    # the command status explicitly instead of relying on a conditional call.
    set +e
    discovered=$(run_packaged "$watchman" --no-spawn get-sockname 2>/dev/null)
    discovery_status=$?
    set -e
    if ((discovery_status == 0)) && grep -Fq "$runtime_socket" <<<"$discovered"; then
      break
    fi
    sleep 0.05
  done
  if [[ -z "$discovered" ]] || ! grep -Fq "$runtime_socket" <<<"$discovered"; then
    fail "packaged watchman did not publish its discovery socket"
  fi

  query_output=$(printf '["query","%s",{"fields":["name"]}]\n' "$archive_root" |
    run_packaged "$watchman" --no-spawn --json-command)
  grep -Fq 'archive-smoke.txt' <<<"$query_output" ||
    fail "packaged watchman query did not return the archive smoke file"

  subscription_output=$(printf '["subscribe","%s","archive-smoke",{"fields":["name"]}]\n' "$archive_root" |
    run_packaged "$watchman" --no-spawn --json-command)
  grep -Fq '"subscribe":"archive-smoke"' <<<"$subscription_output" ||
    fail "packaged watchman did not acknowledge the archive smoke subscription"
  grep -Fq '"subscription":"archive-smoke"' <<<"$subscription_output" ||
    fail "packaged watchman did not emit the archive smoke subscription result"

  # Forced Watchman mode cannot fall back to native notifications. The helper
  # receives the archive's daemon explicitly, while WATCHMAN_SOCK stays unset
  # so its connector must discover the daemon through that packaged binary.
  helper_output=$(
    env \
      -u WATCHMAN_SOCK \
      -u WATCHMAN_CPP_BINARY \
      -u WATCHMAN_BINARY \
      -u WATCHMAN_USE_RUST \
      -u WATCHMAN_RUST_BINARY \
      -u WATCHMAN_CONFIG_FILE \
      UNISON_FSMONITOR_BACKEND=watchman \
      UNISON_FSMONITOR_WATCHMAN="$watchman" \
      XDG_RUNTIME_DIR="$archive_runtime" \
      "$helper" <<EOF
VERSION 1
START archive-smoke $archive_root .
RESET archive-smoke
EOF
  )
  [[ "$helper_output" == $'VERSION 1\nOK' ]] ||
    fail "packaged unison-fsmonitor did not complete the forced Watchman V1 smoke"

  diag_output=$(run_packaged "$watchman" diag --watchman-cli-path "$watchman")
  grep -Fq 'watchman diag report' <<<"$diag_output" ||
    fail "packaged watchman diag did not produce a report"
  grep -Fq '## discovery' <<<"$diag_output" ||
    fail "packaged watchman diag did not discover the daemon"

  stop_archive_daemon

  [[ -f "$statefile" ]] || fail "packaged watchman did not write optional state"
  rm "$statefile"
  [[ ! -e "$statefile" ]] || fail "optional Watchman state could not be removed"

  archive_daemon_cli=
  archive_daemon_runtime=
  archive_daemon_pidfile=
}

if [[ "$host_archive_os" != unsupported && "$host_archive_arch" != unsupported ]]; then
  ((${#native_archives[@]} == 1)) || fail "expected exactly one host-native release archive, found ${#native_archives[@]}"

  native_archive=${native_archives[0]}
  root=$(validated_archive_root "$native_archive")
  unpacked=$(mktemp -d "$temporary_dir/unpacked.XXXXXX")
  tar -xzf "$native_archive" -C "$unpacked" -- "$root/watchman" "$root/unison-fsmonitor"
  archive_smoke "$unpacked/$root"
fi
