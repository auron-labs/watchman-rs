#!/usr/bin/env bash
set -euo pipefail

dist_dir=${1:-dist}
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

found_archive=false
for archive in "$dist_dir"/*.tar.gz; do
  [[ -e "$archive" ]] || continue
  found_archive=true
  contents=$(tar -tzf "$archive")
  grep -Eq '(^|/)watchman$' <<<"$contents"
  grep -Eq '(^|/)unison-fsmonitor$' <<<"$contents"
  grep -Eq '(^|/)LICENSE$' <<<"$contents"

  # A release host can execute only its own target archive. Still inspect all
  # archives above, and smoke both binaries from the matching one.
  [[ "$host_archive_os" != unsupported && "$host_archive_arch" != unsupported ]] || continue
  [[ "$archive" =~ _${host_archive_os}_${host_archive_arch}\.tar\.gz$ ]] || continue
  unpacked=$(mktemp -d)
  trap 'rm -rf "$unpacked"' RETURN
  tar -xzf "$archive" -C "$unpacked"
  daemon=$(find "$unpacked" -type f -name watchman -print -quit)
  helper=$(find "$unpacked" -type f -name unison-fsmonitor -print -quit)
  [[ -n "$daemon" && -n "$helper" ]]
  "$daemon" --version
  [[ "$(printf 'VERSION 1\n' | "$helper")" == "VERSION 1" ]]
  rm -rf "$unpacked"
  trap - RETURN
done

"$found_archive" || {
  echo "no release archives found in $dist_dir" >&2
  exit 1
}
