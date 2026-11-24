#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
workflow=.github/workflows/release.yaml
config=.goreleaser.yaml
steps='.jobs.package-release.steps'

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

build=$(step_index 'Build release artifacts')
verify=$(step_index 'Verify release archives')
archive_upload=$(step_index 'Upload verified release artifacts')
brew_upload=$(step_index 'Publish verified Homebrew formula')

((build < verify)) || fail 'archive verification must follow the release build'
((verify < archive_upload)) || fail 'archive verification must precede GitHub archive upload'
((verify < brew_upload)) || fail 'archive verification must precede Homebrew publication'

# Every string scalar in the workflow in document order (run scripts, uses, with-inputs, other jobs).
workflow_text=$(yq -r '.. | select(tag == "!!str")' "$workflow")

# Line number of the one line matching the pattern, as a plain integer.
text_line() {
  local matches
  matches=$(grep -En "$1" <<<"$workflow_text" | cut -d: -f1 || true)
  [[ -n "$matches" && "$matches" != *$'\n'* ]] || fail "expected exactly one workflow line matching $1"
  printf '%s\n' "$matches"
}

verify_line=$(text_line '^bash scripts/verify-release-archives\.sh dist$')
archive_upload_line=$(text_line '^[[:space:]]*gh release upload[[:space:]]')
brew_upload_line=$(text_line '^[[:space:]]*gh api --method PUT /repos/aaronflorey/homebrew-tap/contents/Formula/watchman\.rb[[:space:]]*\\?$')
((verify_line < archive_upload_line)) || fail 'archive verification command must precede GitHub archive upload'
((verify_line < brew_upload_line)) || fail 'archive verification command must precede Homebrew publication'

verify_run=$(yq ".jobs.package-release.steps[$verify].run" "$workflow")
[[ $verify_run == 'bash scripts/verify-release-archives.sh dist' ]] ||
  fail 'Verify release archives step must run the archive verifier'

build_uses=$(yq ".jobs.package-release.steps[$build].uses" "$workflow")
[[ $build_uses =~ ^goreleaser/goreleaser-action@[0-9a-f]{40}$ ]] || fail 'release build must use a pinned GoReleaser release'
build_version=$(yq ".jobs.package-release.steps[$build].uses | line_comment" "$workflow")
[[ $build_version =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'release build must use a pinned GoReleaser release'
build_args=$(yq ".jobs.package-release.steps[$build].with.args" "$workflow")
[[ $build_args =~ (^|[[:space:]])--skip=publish([[:space:]]|$) ]] || fail 'release build must skip GoReleaser publishing'
goreleaser_actions=$(grep -Ec '^goreleaser/goreleaser-action@' <<<"$workflow_text" || true)
[[ $goreleaser_actions == 1 ]] || fail 'release workflow must contain exactly one GoReleaser build'

if sed -n "$((verify_line + 1)),\$p" <<<"$workflow_text" | grep -Eq '(^|[[:space:]])(cargo|goreleaser)([[:space:]]|$)'; then
  fail 'publication must use the artifacts verified from the single release build'
fi

brew_uploads=$(yq '[.brews[].skip_upload] | unique' "$config" -o=json -I=0)
[[ $brew_uploads == '[true]' ]] || fail 'GoReleaser must not directly upload Homebrew formulas'

for build_id in daemon unison-fsmonitor; do
  build_count=$(yq "[.builds[] | select(.id == \"$build_id\")] | length" "$config")
  [[ $build_count == 1 ]] || fail "expected one $build_id build configuration"
  flags=$(yq ".builds[] | select(.id == \"$build_id\") | .flags | join(\" \")" "$config")
  [[ " $flags " == *' --locked '* ]] || fail "$build_id build must use --locked"
  [[ " $flags " == *' --release '* ]] || fail "$build_id build must use --release"
done
