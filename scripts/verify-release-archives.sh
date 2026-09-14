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
  arm64|aarch64) host_archive_arch='(arm64|aarch64)' ;;
  *) host_archive_arch=unsupported ;;
esac

fail() {
  echo "$*" >&2
  exit 1
}

[[ -f "$checksums_file" ]] || fail "release checksums not found: $checksums_file"

temporary_dir=$(mktemp -d "${TMPDIR:-/tmp}/verify-release-archives.XXXXXX")
trap 'rm -rf "$temporary_dir"' EXIT
archive_names="$temporary_dir/archive-names"
checksum_names="$temporary_dir/checksum-names"

shopt -s nullglob
archives=("$dist_dir"/*.tar.gz)
(( ${#archives[@]} > 0 )) || fail "no release archives found in $dist_dir"
for archive in "${archives[@]}"; do
  basename "$archive"
done | LC_ALL=C sort > "$archive_names"

# GoReleaser writes SHA-256 checksums as "hash  filename". Restrict entries
# to the release archives so a stale or unrelated checksum set cannot pass.
if ! awk '
  NF != 2 || $1 !~ /^[[:xdigit:]]{64}$/ || $2 !~ /^[^/]+\.tar\.gz$/ { exit 1 }
  { filename = $2; sub(/^\*/, "", filename); print filename }
' "$checksums_file" | LC_ALL=C sort > "$checksum_names"; then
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

if [[ "$host_archive_os" != unsupported && "$host_archive_arch" != unsupported ]]; then
  (( ${#native_archives[@]} == 1 )) || fail "expected exactly one host-native release archive, found ${#native_archives[@]}"

  native_archive=${native_archives[0]}
  root=$(validated_archive_root "$native_archive")
  unpacked=$(mktemp -d "$temporary_dir/unpacked.XXXXXX")
  tar -xzf "$native_archive" -C "$unpacked" -- "$root/watchman" "$root/unison-fsmonitor"
  "$unpacked/$root/watchman" --version
  [[ "$(printf 'VERSION 1\n' | "$unpacked/$root/unison-fsmonitor")" == "VERSION 1" ]]
fi
