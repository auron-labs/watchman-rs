#!/usr/bin/env bash
set -euo pipefail

# Builds the macOS parity oracle from the exact upstream commit.  This never
# accepts a Homebrew Watchman executable as an oracle.
prefix=${1:?usage: install-pinned-macos-watchman.sh PREFIX}
oracle_py="$(dirname "${BASH_SOURCE[0]}")/modern-watchman-oracle.py"
source_dir=${WATCHMAN_ORACLE_SOURCE_DIR:-"${TMPDIR:-/tmp}/watchman-oracle-legacy-source"}

python3 "$oracle_py" fetch-legacy "$source_dir"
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
python3 "$oracle_py" record-legacy "$prefix" "$source_dir"
