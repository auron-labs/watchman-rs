#!/usr/bin/env bash
set -euo pipefail

# Builds the macOS parity oracle from the exact upstream commit.  This never
# accepts a Homebrew Watchman executable as an oracle.
prefix=${1:?usage: install-pinned-macos-watchman.sh PREFIX}
revision=8e0ba724d85de2c89f48161807e878667b9ed089
repository=https://github.com/facebook/watchman.git
source_dir=${WATCHMAN_ORACLE_SOURCE_DIR:-"${TMPDIR:-/tmp}/watchman-oracle-${revision}"}

[[ ! -e "$source_dir" ]] || {
  echo "pinned oracle source directory already exists: $source_dir" >&2
  exit 1
}
git init --quiet "$source_dir"
git -C "$source_dir" remote add origin "$repository"
git -C "$source_dir" fetch --quiet --depth=1 origin "$revision"
git -C "$source_dir" checkout --quiet --detach FETCH_HEAD
[[ $(git -C "$source_dir" rev-parse HEAD) == "$revision" ]] || {
  echo "upstream Watchman checkout did not resolve the pinned revision" >&2
  exit 1
}
[[ $(git -C "$source_dir" remote get-url origin) == "$repository" ]] || {
  echo "upstream Watchman checkout has an unexpected origin" >&2
  exit 1
}
[[ -z $(git -C "$source_dir" status --porcelain) ]] || {
  echo "upstream Watchman checkout is not clean" >&2
  exit 1
}

# Homebrew supplies build tools only; the executable under test is always the
# checked-out upstream source built below.
HOMEBREW_NO_AUTO_UPDATE=1 brew install autoconf automake libtool pkg-config pcre
mkdir -p "$prefix"
(cd "$source_dir" && ./autogen.sh && ./configure --prefix="$prefix" && make -j2 && make install)
oracle="$prefix/bin/watchman"
[[ -x "$oracle" ]] || { echo "pinned macOS Watchman build produced no executable" >&2; exit 1; }
version=$("$oracle" --version)
[[ $version == 4.9.0* ]] || { echo "pinned macOS Watchman has unexpected version: $version" >&2; exit 1; }
digest=$(shasum -a 256 "$oracle" | awk '{print $1}')
receipt="$prefix/watchman-oracle-receipt"
cat > "$receipt" <<EOF
repository=$repository
revision=$revision
source_dir=$source_dir
oracle=$oracle
version=$version
sha256=$digest
EOF
printf 'WATCHMAN_CPP_BIN=%s\nWATCHMAN_ORACLE_RECEIPT=%s\nWATCHMAN_ORACLE_SOURCE_DIR=%s\nWATCHMAN_ORACLE_SOURCE_REVISION=%s\n' \
  "$oracle" "$receipt" "$source_dir" "$revision"
