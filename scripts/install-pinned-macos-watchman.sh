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
source_revision=$(git -C "$source_dir" rev-parse HEAD)
[[ $source_revision == "$revision" ]] || {
  echo "upstream Watchman checkout did not resolve the pinned revision" >&2
  exit 1
}
source_repository=$(git -C "$source_dir" remote get-url origin)
[[ $source_repository == "$repository" ]] || {
  echo "upstream Watchman checkout has an unexpected origin" >&2
  exit 1
}
source_status=$(git -C "$source_dir" status --porcelain)
[[ -z $source_status ]] || {
  echo "upstream Watchman checkout is not clean" >&2
  exit 1
}

# Homebrew supplies build tools only; the executable under test is always the
# checked-out upstream source built below.
HOMEBREW_NO_AUTO_UPDATE=1 brew install autoconf automake libtool pkg-config pcre

# Homebrew's pkgconf ships pkg.m4 under its own prefix and links it into the
# Homebrew aclocal directory. Add that directory explicitly so autogen.sh can
# expand PKG_CHECK_MODULES regardless of how the formula is linked.
homebrew_pkgconf_aclocal="$(brew --prefix pkgconf)/share/aclocal"
export ACLOCAL_PATH="$homebrew_pkgconf_aclocal${ACLOCAL_PATH:+:$ACLOCAL_PATH}"

# autoconf 2.72+ reports syntax warnings for autogen.sh's PKG_CHECK_MODULES
# probe, which compares the whole probe output to exactly "ok". Disable that
# warning category for the bootstrap so the probe reports macro availability
# rather than the newer AC_INIT/AC_OUTPUT finalize diagnostics.
export WARNINGS=no-syntax

mkdir -p "$prefix"
# --enable-lenient is upstream's supported way to leave IRONMANCFLAGS at
# -Werror off; modern Xcode clang otherwise rejects newer warnings.
# --without-python skips the Python client, whose setup.py needs the now
# removed distutils on modern interpreters; only bin/watchman is the oracle.
# --disable-cppclient skips the Folly-linked C++ client library, whose
# upstream code predates the C++ standard modern Homebrew Folly requires.
# --disable-statedir drops the configure-time state directory so the oracle
# uses the system temporary directory for its default state, logs, and socket,
# and matches the Ubuntu package and the declared default-socket profile. The
# compiled-in prefix state directory would otherwise exceed SUN_LEN whenever
# the install prefix is long, aborting any command that spawns the default
# daemon instead of failing over to a usable socket.
(cd "$source_dir" && ./autogen.sh && ./configure --prefix="$prefix" --enable-lenient --without-python --disable-cppclient --disable-statedir && make -j2 && make install)
oracle="$prefix/bin/watchman"
[[ -x "$oracle" ]] || {
  echo "pinned macOS Watchman build produced no executable" >&2
  exit 1
}
version=$("$oracle" --version)
[[ $version == 4.9.0* ]] || {
  echo "pinned macOS Watchman has unexpected version: $version" >&2
  exit 1
}
digest=$(shasum -a 256 "$oracle" | awk '{print $1}')
receipt="$prefix/watchman-oracle-receipt"
cat >"$receipt" <<EOF
repository=$repository
revision=$revision
source_dir=$source_dir
oracle=$oracle
version=$version
sha256=$digest
EOF
printf 'WATCHMAN_CPP_BIN=%s\nWATCHMAN_ORACLE_RECEIPT=%s\nWATCHMAN_ORACLE_SOURCE_DIR=%s\nWATCHMAN_ORACLE_SOURCE_REVISION=%s\n' \
  "$oracle" "$receipt" "$source_dir" "$revision"
