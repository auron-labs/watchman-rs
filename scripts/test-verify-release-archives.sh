#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
verifier=(bash "$root/scripts/verify-release-archives.sh")
temporary_dir=$(mktemp -d "${TMPDIR:-/tmp}/test-verify-release-archives.XXXXXX")
unrelated_pid=
cleanup_test() {
  if [[ -n "$unrelated_pid" ]]; then
    kill "$unrelated_pid" 2>/dev/null || true
    wait "$unrelated_pid" 2>/dev/null || true
  fi
  rm -rf "$temporary_dir"
}
trap cleanup_test EXIT
export VERIFY_TEST_LOG="$temporary_dir/packaged-commands.log"
: > "$VERIFY_TEST_LOG"

case "$(uname -s)" in
  Darwin) archive_os=macos ;;
  Linux) archive_os=linux ;;
  *) archive_os=other ;;
esac
case "$(uname -m)" in
  x86_64) archive_arch=x86_64 ;;
  arm64|aarch64) archive_arch=arm64 ;;
  *) archive_arch=other ;;
esac

dist="$temporary_dir/dist"
package="$temporary_dir/package"
mkdir -p "$dist" "$package"

create_archive() {
  local archive=$1
  local include_helper=${2:-true}

  rm -f "$package"/*
  printf 'license\n' > "$package/LICENSE"
  cat > "$package/watchman" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

[[ -z ${WATCHMAN_SOCK+x} && -z ${WATCHMAN_CPP_BINARY+x} && -z ${WATCHMAN_BINARY+x} ]]
[[ -z ${WATCHMAN_USE_RUST+x} && -z ${WATCHMAN_RUST_BINARY+x} && -z ${WATCHMAN_CONFIG_FILE+x} ]]
runtime_dir="$XDG_RUNTIME_DIR/watchman"
socket="$runtime_dir/watchman-$(id -u).sock"
statefile="${socket%.sock}.state"
printf '%s\n' "$*" >> "$VERIFY_TEST_LOG"

if [[ " $* " == *' --version '* ]]; then
  exit 0
fi
if [[ " $* " == *' watch-project '* ]]; then
  mkdir -p "$runtime_dir"
  : > "$runtime_dir/daemon"
  printf '%s\n' "$socket" > "$runtime_dir/watchman-$(id -u).sockname"
  if [[ -n ${VERIFY_TEST_PIDFILE_PID:-} ]]; then
    for ((index = 1; index <= $#; index++)); do
      if [[ ${!index} == --pidfile ]]; then
        next_index=$((index + 1))
        printf '%s\n' "$VERIFY_TEST_PIDFILE_PID" > "${!next_index}"
        break
      fi
    done
  fi
  printf '{"watch":"%s"}\n' "${!#}"
  exit 0
fi
if [[ " $* " == *' get-sockname '* ]]; then
  [[ -f "$runtime_dir/daemon" ]]
  printf '{"sockname":"%s"}\n' "$socket"
  exit 0
fi
if [[ " $* " == *' shutdown-server '* ]]; then
  [[ -f "$runtime_dir/daemon" ]] || exit 1
  printf 'state\n' > "$statefile"
  rm -f "$runtime_dir/daemon"
  printf '{"shutdown-server":true}\n'
  exit 0
fi
if [[ ${1:-} == diag ]]; then
  [[ ${2:-} == --watchman-cli-path && ${3:-} == "$0" ]]
  [[ -f "$runtime_dir/daemon" ]]
  printf 'watchman diag report\n\n## discovery\n'
  exit 0
fi

request=$(cat)
[[ -f "$runtime_dir/daemon" ]]
case "$request" in
  *'"query"'*) printf '{"files":["archive-smoke.txt"]}\n' ;;
  *'"subscribe"'*)
    printf '{"subscribe":"archive-smoke"}\n'
    printf '{"subscription":"archive-smoke","unilateral":true}\n'
    ;;
  *) exit 1 ;;
esac
EOF
  chmod +x "$package/watchman"
  if [[ "$include_helper" == true ]]; then
    cat > "$package/unison-fsmonitor" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ ${UNISON_FSMONITOR_BACKEND:-} == watchman ]]
[[ -n ${UNISON_FSMONITOR_WATCHMAN:-} && -z ${WATCHMAN_SOCK+x} ]]
[[ -z ${WATCHMAN_CPP_BINARY+x} && -z ${WATCHMAN_BINARY+x} && -z ${WATCHMAN_USE_RUST+x} ]]
[[ -z ${WATCHMAN_RUST_BINARY+x} && -z ${WATCHMAN_CONFIG_FILE+x} ]]
"$UNISON_FSMONITOR_WATCHMAN" --no-spawn get-sockname >/dev/null
[[ ${VERIFY_TEST_HELPER_FAIL:-} != 1 ]]
while IFS= read -r request; do
  case "$request" in
    'VERSION 1') printf 'VERSION 1\n' ;;
    START\ *) printf 'OK\n' ;;
    RESET\ *) ;;
    *) exit 1 ;;
  esac
done
EOF
    chmod +x "$package/unison-fsmonitor"
  fi
  tar -C "$temporary_dir" -czf "$archive" package
}

write_checksums() {
  (cd "$dist" && shasum -a 256 -- *.tar.gz > checksums.txt)
}

expect_failure() {
  if "${verifier[@]}" "$dist"; then
    printf 'expected archive verifier to fail\n' >&2
    exit 1
  fi
}

expect_rejected_checksum() {
  local description=$1
  local entry=$2

  printf '%s\n' "$entry" > "$dist/checksums.txt"
  if "${verifier[@]}" "$dist" 2>"$temporary_dir/verify.err"; then
    printf 'expected archive verifier to reject %s\n' "$description" >&2
    exit 1
  fi
  grep -Fq 'invalid release checksum entry' "$temporary_dir/verify.err" || {
    printf 'archive verifier rejected %s for the wrong reason\n' "$description" >&2
    cat "$temporary_dir/verify.err" >&2
    exit 1
  }
}

archive="$dist/watchman_0.0.0_${archive_os}_${archive_arch}.tar.gz"
create_archive "$archive"
write_checksums
"${verifier[@]}" "$dist"

if [[ "$archive_os" != other && "$archive_arch" != other ]]; then
  grep -Fq 'watch-project' "$VERIFY_TEST_LOG"
  grep -Fq 'get-sockname' "$VERIFY_TEST_LOG"
  grep -Fq -- '--json-command' "$VERIFY_TEST_LOG"
  grep -Fq 'diag --watchman-cli-path' "$VERIFY_TEST_LOG"
  if grep -Fq -- '--foreground' "$VERIFY_TEST_LOG"; then
    printf 'archive verifier must exercise detached auto-spawn, not foreground startup\n' >&2
    exit 1
  fi

  sleep 30 &
  unrelated_pid=$!
  VERIFY_TEST_PIDFILE_PID=$unrelated_pid expect_failure
  kill -0 "$unrelated_pid" 2>/dev/null || {
    printf 'archive verifier signaled an unrelated PID from a stale pidfile\n' >&2
    exit 1
  }
  kill "$unrelated_pid"
  wait "$unrelated_pid" 2>/dev/null || true
  unrelated_pid=

  rm "$archive"
  create_archive "$dist/watchman_0.0.0_other_other.tar.gz"
  write_checksums
  expect_failure

  rm "$dist"/*.tar.gz
  create_archive "$archive"
  if [[ "$archive_arch" == arm64 ]]; then
    duplicate_arch=aarch64
  else
    duplicate_arch=$archive_arch
  fi
  create_archive "$dist/watchman_0.0.1_${archive_os}_${duplicate_arch}.tar.gz"
  write_checksums
  expect_failure

  rm "$dist"/*.tar.gz
  create_archive "$archive"
  write_checksums

  shutdown_count=$(grep -Fc 'shutdown-server' "$VERIFY_TEST_LOG" || true)
  VERIFY_TEST_HELPER_FAIL=1 expect_failure
  [[ $(grep -Fc 'shutdown-server' "$VERIFY_TEST_LOG" || true) -gt $shutdown_count ]] || {
    printf 'archive verifier did not stop the auto-spawned daemon after a failed smoke\n' >&2
    exit 1
  }
fi

rm "$dist/checksums.txt"
expect_failure

write_checksums
printf '%064d  %s\n' 0 "$(basename "$archive")" > "$dist/checksums.txt"
expect_failure

# The validator must reject hashes that are not exactly 64 hexadecimal
# characters and archive names that escape the release set on BSD awk too.
archive_name=$(basename "$archive")
archive_stem=${archive_name%.tar.gz}
expect_rejected_checksum "a short checksum" \
  "$(printf '%063d' 0)  $archive_name"
expect_rejected_checksum "a non-hexadecimal checksum" \
  "$(printf 'g%.0s' {1..64})  $archive_name"
expect_rejected_checksum "an archive name with a path separator" \
  "$(printf '%064d' 0)  nested/$archive_name"
expect_rejected_checksum "an archive name with the wrong extension" \
  "$(printf '%064d' 0)  $archive_stem.zip"

create_archive "$archive" false
write_checksums
expect_failure
