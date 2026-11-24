# Build and check the modern parity oracle

The primary target in [the compatibility profile](../compatibility-profile.json)
is upstream source revision `765774121ba10a0d4bd8c458a8a76ab44af2dfa5`, matching
the modern [contract inventory](../upstream-contract/README.md). Its Git-derived
version is `20261017.093359.0`. Do not substitute a moving branch, Homebrew
Watchman, the downstream Metro release fixture, or the legacy 4.9 package.

Use a disposable Ubuntu 24.04 x86_64 host or native macOS 15 Intel/arm64 host.
Install Python 3.10+, Git, a native C++20 toolchain, CMake, Ninja, Rust, and the
platform development SDK. Keep Python development tools available for upstream's
build. Upstream getdeps prepares its declared dependency graph in a private
scratch directory; this can require substantial time, memory, disk and network
access. The installer does not run sudo or install system packages. A missing
prerequisite or failed dependency build is an unrun oracle gate, not permission
to use a different binary.

Run from this repository root in the isolated host. Define `qualification_dir`
using the relevant [Linux](LINUX.md) or [macOS](macos.md) guide first:

```sh
python3 scripts/modern-watchman-oracle.py build "$qualification_dir/modern-oracle" \
  > "$qualification_dir/modern-oracle-build.log" 2>&1
export WATCHMAN_CPP_BIN="$qualification_dir/modern-oracle/install/bin/watchman"
export WATCHMAN_ORACLE_SOURCE_DIR="$qualification_dir/modern-oracle/source"
export WATCHMAN_ORACLE_RECEIPT="$qualification_dir/modern-oracle/watchman-oracle-receipt.json"
export WATCHMAN_PARITY_TARGET=modern
python3 scripts/modern-watchman-oracle.py check
bash scripts/install-pinned-watchman-consumers.sh
WATCHMAN_PARITY_LOG="$qualification_dir/modern-parity.log" \
  bash scripts/run-compatibility-parity.sh
```

On macOS replace the final `bash` with the GNU Bash 5 path established by that
OS guide. The installer requires a new prefix and leaves failed build output
for diagnosis. It never installs globally or stops an existing daemon.

The exact getdeps invocation is owned by
[`modern-watchman-oracle.py`](../../scripts/modern-watchman-oracle.py). Settings
come from `modern_oracle.cmake_defines` in the profile:

| Setting | Target |
| --- | --- |
| Build type | Release |
| Shared libraries | OFF |
| Prefer system Python | ON |
| Eden support | OFF |
| Compiled state directory | Empty; use upstream runtime fallback |
| Install shared state directory | OFF |
| XDG state-home build mode | OFF |
| Version override | Empty; derive version/build information from pinned Git source |
| Dependency substitution | No `--allow-system-packages` or dependency build cache |

PCRE2 is a required dependency in the pinned upstream manifest. Qualification
must observe inotify on Linux and FSEvents on macOS through the runtime tests;
build settings alone do not prove watcher delivery. Keep the source checkout,
CMake cache, dependency scratch directory, receipt, build logs, toolchain/host
manifest and executable with the evidence bundle. Validation recomputes live
identity rather than trusting receipt fields. The executable hash is checked
before invoking its `--version` command. Receipts assume a trusted local build;
they are provenance checks, not signatures or protection against a malicious
local builder.

The wrapper and direct Rust parity tests both enforce modern source/build
identity. They reject missing receipts, changed source or cache, the wrong
version, unknown targets, and mismatched executable hashes. The existing binary
gate also rejects the Rust executable or a copy of it as the oracle. No new
daemon option, advertised capability, or wire-version change is made by selecting
this target.

## Legacy and version-specific expectations

Keep legacy 4.9 regression evidence separate. Set
`WATCHMAN_PARITY_TARGET=legacy` explicitly and use the original package or macOS
source installer in the OS guides. The original `oracle`, `macos_oracle`,
supported behavior and exclusions remain in the profile; `modern_oracle`
declares the new development target rather than asserting all that behavior is
already equivalent to modern upstream.

The existing required scenarios run unchanged against the selected oracle as
the initial failure-triage input. They may expose legacy-specific assertions.
Record those as baseline/harness differences and add explicit expectations for
each version in their owning tests. Do not remove required cases, weaken
comparisons, or treat a modern pass as a legacy pass. This first target-definition
step does not claim to resolve the recorded 29 parity failures.

Focused checks for the oracle machinery:

```sh
python3 -m unittest discover -s tests/compatibility-consumers -p 'test_*.py'
mise exec -- cargo test --locked -p watchman --test cpp_smoketest compatibility_profile_is_complete -- --exact
mise exec -- cargo test --locked -p watchman --test cpp_smoketest parity_gate_rejects_same_and_mismatched_oracle_binaries -- --exact
```
