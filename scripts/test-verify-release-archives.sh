#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
verifier=(bash "$root/scripts/verify-release-archives.sh")
temporary_dir=$(mktemp -d "${TMPDIR:-/tmp}/test-verify-release-archives.XXXXXX")
trap 'rm -rf "$temporary_dir"' EXIT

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
case "${1:-}" in
  --version)
    exit 0
    ;;
  --foreground)
    mkdir -p "$runtime_dir"
    printf '%s\n' "$socket" > "$runtime_dir/watchman-$(id -u).sockname"
    trap 'exit 0' TERM INT
    while [[ ! -e "$runtime_dir/shutdown" ]]; do sleep 0.01; done
    printf 'state\n' > "$statefile"
    exit 0
    ;;
  --no-spawn)
    case "${2:-}" in
      get-sockname)
        [[ -f "$runtime_dir/watchman-$(id -u).sockname" ]]
        printf '{"sockname":"%s"}\n' "$socket"
        ;;
      shutdown-server)
        : > "$runtime_dir/shutdown"
        printf '{"shutdown-server":true}\n'
        ;;
      *) exit 1 ;;
    esac
    ;;
  diag)
    [[ ${2:-} == --watchman-cli-path && ${3:-} == "$0" ]]
    printf 'watchman diag report\n\n## discovery\n'
    ;;
  shutdown-server)
    : > "$runtime_dir/shutdown"
    printf '{"shutdown-server":true}\n'
    ;;
  *)
    exit 1
    ;;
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

archive="$dist/watchman_0.0.0_${archive_os}_${archive_arch}.tar.gz"
create_archive "$archive"
write_checksums
"${verifier[@]}" "$dist"

if [[ "$archive_os" != other && "$archive_arch" != other ]]; then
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
fi

rm "$dist/checksums.txt"
expect_failure

write_checksums
printf '%064d  %s\n' 0 "$(basename "$archive")" > "$dist/checksums.txt"
expect_failure

create_archive "$archive" false
write_checksums
expect_failure
