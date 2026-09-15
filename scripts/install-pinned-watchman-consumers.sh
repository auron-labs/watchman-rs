#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

PIP_BREAK_SYSTEM_PACKAGES=1 python3 -m pip install --user --force-reinstall --disable-pip-version-check \
  --requirement "$root/tests/compatibility-consumers/requirements.txt"
npm ci --prefix "$root/tests/compatibility-consumers/node" --ignore-scripts --no-audit --no-fund
if command -v mise >/dev/null 2>&1; then
  mise exec -- cargo fetch --locked --manifest-path "$root/tests/compatibility-consumers/rust/Cargo.toml"
else
  cargo fetch --locked --manifest-path "$root/tests/compatibility-consumers/rust/Cargo.toml"
fi
