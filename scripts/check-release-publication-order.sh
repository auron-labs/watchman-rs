#!/usr/bin/env bash
set -euo pipefail

workflow=.github/workflows/release.yaml
config=.goreleaser.yaml

fail() {
  printf 'release publication guard: %s\n' "$*" >&2
  exit 1
}

line_number() {
  local pattern=$1
  local count

  count=$(grep -Ec "$pattern" "$workflow" || true)
  [[ "$count" == 1 ]] || fail "expected one line matching $pattern, found $count"
  grep -En "$pattern" "$workflow" | cut -d: -f1
}

build_line=$(line_number '^[[:space:]]+- name: Build release artifacts$')
verify_line=$(line_number '^[[:space:]]+- name: Verify release archives$')
archive_upload_line=$(line_number '^[[:space:]]+- name: Upload verified release artifacts$')
brew_upload_line=$(line_number '^[[:space:]]+- name: Publish verified Homebrew formula$')
verify_command_line=$(line_number '^[[:space:]]*run: bash scripts/verify-release-archives\.sh dist$')
archive_upload_command_line=$(line_number '^[[:space:]]*gh release upload[[:space:]]')
brew_upload_command_line=$(line_number '^[[:space:]]*gh api --method PUT /repos/aaronflorey/homebrew-tap/contents/Formula/watchman\.rb[[:space:]]*\\?$')

((build_line < verify_line)) || fail 'archive verification must follow the release build'
((verify_line < archive_upload_line)) || fail 'archive verification must precede GitHub archive upload'
((verify_line < brew_upload_line)) || fail 'archive verification must precede Homebrew publication'
((verify_command_line < archive_upload_command_line)) || fail 'archive verification command must precede GitHub archive upload'
((verify_command_line < brew_upload_command_line)) || fail 'archive verification command must precede Homebrew publication'

verify_step=$(awk -v start="$verify_line" '
  NR < start { next }
  NR > start && /^      - / { exit }
  { print }
' "$workflow")
verify_runs=$(grep -Ec '^[[:space:]]*run:' <<<"$verify_step" || true)
[[ "$verify_runs" == 1 ]] || fail 'Verify release archives step must have one run command'
grep -Fqx '        run: bash scripts/verify-release-archives.sh dist' <<<"$verify_step" ||
  fail 'Verify release archives step must run the archive verifier'

build_step=$(sed -n "${build_line},$((verify_line - 1))p" "$workflow")
grep -Eq '^        uses: goreleaser/goreleaser-action@[0-9a-f]{40} # v[0-9]+\.[0-9]+\.[0-9]+$' <<<"$build_step" ||
  fail 'release build must use a pinned GoReleaser release'
grep -Eq '^[[:space:]]*args: .*--skip=publish([[:space:]]|$)' <<<"$build_step" || fail 'release build must skip GoReleaser publishing'

goreleaser_actions=$(grep -Ec '^[[:space:]]*uses: goreleaser/goreleaser-action@' "$workflow" || true)
[[ "$goreleaser_actions" == 1 ]] || fail 'release workflow must contain exactly one GoReleaser build'

after_verification=$(sed -n "$((verify_line + 1)),\$p" "$workflow")
if grep -Eq '(^|[[:space:]])(cargo|goreleaser)([[:space:]]|$)' <<<"$after_verification"; then
  fail 'publication must use the artifacts verified from the single release build'
fi

grep -Fqx '    skip_upload: true' "$config" || fail 'GoReleaser Homebrew upload must remain disabled'
if grep -Eq '^[[:space:]]*skip_upload:[[:space:]]*false([[:space:]]|$)' "$config"; then
  fail 'GoReleaser must not directly upload Homebrew formulas'
fi

for build in daemon unison-fsmonitor; do
  build_count=$(grep -Ec "^  - id: $build$" "$config" || true)
  [[ "$build_count" == 1 ]] || fail "expected one $build build configuration"

  build_config=$(sed -n "/^  - id: $build\$/,/^  - id: /p" "$config")
  grep -Fqx '      - --locked' <<<"$build_config" || fail "$build build must use --locked"
  grep -Fqx '      - --release' <<<"$build_config" || fail "$build build must use --release"
done
