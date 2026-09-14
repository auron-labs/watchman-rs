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
[[ $1 == --version ]]
EOF
  chmod +x "$package/watchman"
  if [[ "$include_helper" == true ]]; then
    cat > "$package/unison-fsmonitor" <<'EOF'
#!/usr/bin/env bash
read -r request
[[ $request == 'VERSION 1' ]]
printf 'VERSION 1\n'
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
