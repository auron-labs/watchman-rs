#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

PIP_BREAK_SYSTEM_PACKAGES=1 python3 -m pip install --user --upgrade --disable-pip-version-check \
  --require-hashes --requirement "$root/tests/compatibility-consumers/build-requirements.txt"
PIP_BREAK_SYSTEM_PACKAGES=1 python3 -m pip install --user --force-reinstall --disable-pip-version-check \
  --no-build-isolation --requirement "$root/tests/compatibility-consumers/requirements.txt"
npm ci --prefix "$root/tests/compatibility-consumers/node" --ignore-scripts --no-audit --no-fund
# shellcheck source=cargo-command.sh
source "$root/scripts/cargo-command.sh"
"${cargo_command[@]}" fetch --locked --manifest-path "$root/tests/compatibility-consumers/rust/Cargo.toml"
