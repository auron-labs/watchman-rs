# shellcheck shell=bash disable=SC2034
# Sourced by the scripts that run Cargo: defines toolchain_exec (the prefix that
# selects the mise-pinned toolchain when mise is installed) and cargo_command.
if command -v mise >/dev/null 2>&1; then
  toolchain_exec=(mise exec --)
else
  toolchain_exec=()
fi
cargo_command=("${toolchain_exec[@]}" cargo)
