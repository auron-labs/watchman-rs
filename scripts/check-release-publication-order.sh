#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
workflow=.github/workflows/release.yaml
config=.goreleaser.yaml
steps='.jobs.publish.steps'

fail() {
  printf 'release publication guard: %s\n' "$*" >&2
  exit 1
}

# Index of the one step with this name, as a plain integer.
step_index() {
  local matches
  matches=$(yq "${steps} | to_entries | map(select(.value.name == \"$1\") | .key) | .[]" "$workflow")
  [[ -n "$matches" && "$matches" != *$'\n'* ]] || fail "expected exactly one step named: $1"
  printf '%s\n' "$matches"
}

download=$(step_index 'Download draft release')
verify=$(step_index 'Verify release archives')
publish=$(step_index 'Publish verified release')
brew_upload=$(step_index 'Publish verified Homebrew cask')

((download < verify)) || fail 'archive verification must check the draft release'
((verify < publish)) || fail 'archive verification must precede release publication'
((publish < brew_upload)) || fail 'release publication must precede Homebrew publication'

verify_run=$(yq "${steps}[$verify].run" "$workflow")
[[ $verify_run == 'bash scripts/verify-release-archives.sh dist' ]] ||
  fail 'Verify release archives step must run the archive verifier'

draft_only=$(yq '.jobs.release.with.publish' "$workflow")
[[ $draft_only == false ]] || fail 'the release build must leave the release as a draft'

brew_uploads=$(yq '[.homebrew_casks[].skip_upload] | unique' "$config" -o=json -I=0)
[[ $brew_uploads == '[true]' ]] || fail 'GoReleaser must not directly upload Homebrew casks'

for build_id in daemon unison-fsmonitor; do
  build_count=$(yq "[.builds[] | select(.id == \"$build_id\")] | length" "$config")
  [[ $build_count == 1 ]] || fail "expected one $build_id build configuration"
  flags=$(yq ".builds[] | select(.id == \"$build_id\") | .flags | join(\" \")" "$config")
  [[ " $flags " == *' --locked '* ]] || fail "$build_id build must use --locked"
  [[ " $flags " == *' --release '* ]] || fail "$build_id build must use --release"
done
